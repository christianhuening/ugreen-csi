//! Remembers which generation of a volume was mounted, for the time after its disk is gone.
//!
//! As long as a disk exists, its connection tells the generation. A dead mount shows nothing but the number of
//! a device that no longer exists.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{DeviceNumber, invalid_data, while_doing};
use crate::names::{Generation, VolumeId};

/// The records of all volumes on this node, one file per volume.
#[derive(Clone, Debug)]
pub struct StageRecords {
    pub directory: PathBuf,
    /// Changes with every start of the node. Nothing stays mounted over a restart, so older records are void.
    pub node_boot_id: Uuid,
}

#[derive(Debug, Serialize, Deserialize)]
struct StageRecord {
    generation: Generation,
    node_boot_id: Uuid,
    /// The record is written before mounting. If the mount then fails, the older mount at the staging path must
    /// not pass for the recorded one: its generation would look current, and nobody would repair it.
    device: DeviceNumber,
}

impl StageRecords {
    /// The records below the plugin's directory on the node, in `volumes/`.
    pub fn open(plugin_directory: &Path) -> io::Result<Self> {
        const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
        let directory = plugin_directory.join("volumes");
        fs::create_dir_all(&directory).map_err(while_doing(format!(
            "cannot create {}",
            directory.display()
        )))?;
        let boot_id =
            fs::read_to_string(BOOT_ID).map_err(while_doing(format!("cannot read {BOOT_ID}")))?;
        let node_boot_id = Uuid::try_parse(boot_id.trim())
            .map_err(|error| invalid_data(format!("{BOOT_ID}: {error}")))?;
        Ok(Self {
            directory,
            node_boot_id,
        })
    }

    /// The generation of the volume's disk with this device number. `None` if no usable record tells it: then
    /// the caller tries to connect, and the NAS refuses every generation but the current one.
    pub fn generation_of(&self, volume: VolumeId, device: DeviceNumber) -> Option<Generation> {
        let content = fs::read(self.file_of(volume)).ok()?;
        let record: StageRecord = serde_json::from_slice(&content).ok()?;
        (record.node_boot_id == self.node_boot_id && record.device == device)
            .then_some(record.generation)
    }

    /// Returns when the record is on the node's disk.
    pub fn store(
        &self,
        volume: VolumeId,
        generation: Generation,
        device: DeviceNumber,
    ) -> io::Result<()> {
        let content = serde_json::to_vec(&StageRecord {
            generation,
            node_boot_id: self.node_boot_id,
            device,
        })?;
        let file = self.file_of(volume);
        self.replace(&file, &content)
            .map_err(while_doing(format!("cannot write {}", file.display())))
    }

    /// For a volume that is no longer on this node.
    pub fn remove(&self, volume: VolumeId) -> io::Result<()> {
        let file = self.file_of(volume);
        match fs::remove_file(&file) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(while_doing(format!(
                "cannot remove {}",
                file.display()
            ))(error)),
            Ok(()) | Err(_) => Ok(()),
        }
    }

    fn file_of(&self, volume: VolumeId) -> PathBuf {
        self.directory.join(format!("{volume}.json"))
    }

    /// Whoever reads the file sees the old content or the new one, never a part.
    fn replace(&self, file: &Path, content: &[u8]) -> io::Result<()> {
        let new_file = file.with_extension("json.new");
        let mut handle = File::create(&new_file)?;
        handle.write_all(content)?;
        handle.sync_all()?;
        fs::rename(&new_file, file)?;
        File::open(&self.directory)?.sync_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VOLUME: VolumeId = VolumeId(Uuid::from_u128(1));
    const OTHER_VOLUME: VolumeId = VolumeId(Uuid::from_u128(2));
    const DISK: DeviceNumber = DeviceNumber {
        major: 259,
        minor: 3,
    };
    const OTHER_DISK: DeviceNumber = DeviceNumber {
        major: 259,
        minor: 5,
    };

    #[test]
    fn record_survives_a_restart_of_the_plugin() {
        let plugin_directory = tempfile::tempdir().unwrap();
        let records = StageRecords::open(plugin_directory.path()).unwrap();
        assert_eq!(records.generation_of(VOLUME, DISK), None);
        records.store(VOLUME, Generation(3), DISK).unwrap();
        records.store(VOLUME, Generation(4), DISK).unwrap();

        let records = StageRecords::open(plugin_directory.path()).unwrap();
        assert_eq!(records.directory, plugin_directory.path().join("volumes"));
        assert_eq!(records.generation_of(VOLUME, DISK), Some(Generation(4)));
        assert_eq!(records.generation_of(OTHER_VOLUME, DISK), None);

        records.remove(VOLUME).unwrap();
        records.remove(VOLUME).unwrap();
        assert_eq!(records.generation_of(VOLUME, DISK), None);
        assert_eq!(fs::read_dir(&records.directory).unwrap().count(), 0);
    }

    #[test]
    fn record_is_void_after_a_restart_of_the_node() {
        let plugin_directory = tempfile::tempdir().unwrap();
        let mut records = StageRecords::open(plugin_directory.path()).unwrap();
        records.store(VOLUME, Generation(3), DISK).unwrap();
        records.node_boot_id = Uuid::from_u128(7);
        assert_eq!(records.generation_of(VOLUME, DISK), None);
    }

    #[test]
    fn record_of_a_mount_that_never_happened_does_not_describe_the_older_mount() {
        let plugin_directory = tempfile::tempdir().unwrap();
        let records = StageRecords::open(plugin_directory.path()).unwrap();
        records.store(VOLUME, Generation(3), DISK).unwrap();
        records.store(VOLUME, Generation(4), OTHER_DISK).unwrap();
        assert_eq!(records.generation_of(VOLUME, DISK), None);
    }

    #[test]
    fn damaged_record_tells_nothing_and_can_be_replaced() {
        let plugin_directory = tempfile::tempdir().unwrap();
        let records = StageRecords::open(plugin_directory.path()).unwrap();
        records.store(VOLUME, Generation(3), DISK).unwrap();
        let file = fs::read_dir(&records.directory)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        for content in ["", "{", "{\"generation\":3}"] {
            fs::write(&file, content).unwrap();
            assert_eq!(records.generation_of(VOLUME, DISK), None);
        }
        records.store(VOLUME, Generation(4), DISK).unwrap();
        assert_eq!(records.generation_of(VOLUME, DISK), Some(Generation(4)));
    }
}
