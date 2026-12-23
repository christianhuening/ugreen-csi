//! Remembers which generation of a volume was mounted and where, for the time after its disk is gone.
//!
//! As long as a disk exists, its connection tells the volume and the generation. A dead mount shows nothing but the
//! number of a device that no longer exists.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::mounts::MountEntry;
use super::{DeviceNumber, invalid_data, while_doing};
use crate::names::{Generation, VolumeId};

/// The records of all volumes on this node, one file per volume.
#[derive(Clone, Debug)]
pub struct StageRecords {
    pub directory: PathBuf,
    /// Changes with every start of the node. Nothing stays mounted over a restart, so older records are void.
    pub node_boot_id: Uuid,
    /// The disks that this process has written back, with what it knows to be lost. It holds that until the volume
    /// has left the node, because the node's own disk can be too full for the record.
    disks: Arc<Mutex<Disks>>,
}

type Disks = HashMap<VolumeId, StagedVolume>;

#[derive(Debug, Serialize, Deserialize)]
struct StageRecord {
    node_boot_id: Uuid,
    #[serde(flatten)]
    staged: StagedVolume,
}

/// What is about to be mounted, or already is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedVolume {
    pub generation: Generation,
    /// The record is written before mounting. If the mount then fails, the older mount at the staging path must
    /// not pass for the recorded one: its generation would look current, and nobody would repair it.
    pub device: DeviceNumber,
    /// The staging path. Kubernetes uses the same one for as long as the volume is on the node.
    pub staging: PathBuf,
    /// Why something that was written to this disk is lost. The kernel tells it only once, and the volume must not be
    /// given up afterwards as if nothing had happened.
    pub write_error: Option<String>,
}

impl StagedVolume {
    fn is_same_disk(&self, other: &Self) -> bool {
        (self.generation, self.device) == (other.generation, other.device)
    }
}

/// One attempt to write a disk back. It can end long after the call that has begun it.
#[derive(Debug)]
pub struct WriteBack {
    records: StageRecords,
    volume: VolumeId,
    staged: StagedVolume,
}

impl WriteBack {
    /// Remembers that something is lost, unless the disk is gone by now. This holds for the running plugin in any case,
    /// and for later ones if the node's own disk takes the record.
    pub fn note_lost_write(&self, reason: &str) {
        let Self {
            records,
            volume,
            staged,
        } = self;
        tracing::warn!(%volume, "not everything that was written has reached the NAS: {reason}");
        let mut disks = records.disks();
        if let Some(disk) = disks
            .get_mut(volume)
            .filter(|disk| disk.is_same_disk(staged))
        {
            disk.write_error = Some(reason.to_string());
            records.store_lost_write(*volume, disk);
        }
    }
}

impl StageRecords {
    /// The records below the plugin's directory on the node, in `volumes/`.
    pub fn open(plugin_directory: &Path) -> io::Result<Self> {
        let directory = plugin_directory.join("volumes");
        fs::create_dir_all(&directory).map_err(while_doing(format!(
            "cannot create {}",
            directory.display()
        )))?;
        Self::open_existing(plugin_directory)
    }

    /// Like [`Self::open`], but the plugin must have made the directory before.
    pub fn open_existing(plugin_directory: &Path) -> io::Result<Self> {
        const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
        let directory = plugin_directory.join("volumes");
        fs::read_dir(&directory).map_err(while_doing(format!(
            "cannot open the records of the node plugin in {}",
            directory.display()
        )))?;
        let boot_id =
            fs::read_to_string(BOOT_ID).map_err(while_doing(format!("cannot read {BOOT_ID}")))?;
        let node_boot_id = Uuid::try_parse(boot_id.trim())
            .map_err(|error| invalid_data(format!("{BOOT_ID}: {error}")))?;
        Ok(Self {
            directory,
            node_boot_id,
            disks: Arc::default(),
        })
    }

    fn disks(&self) -> MutexGuard<'_, Disks> {
        self.disks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The generation of the volume's disk with this device number. `None` if no usable record tells it: then
    /// the caller tries to connect, and the NAS refuses every generation but the current one.
    pub fn generation_of(&self, volume: VolumeId, device: DeviceNumber) -> Option<Generation> {
        let staged = self.staged_volume(volume)?;
        (staged.device == device).then_some(staged.generation)
    }

    /// What was staged last, or `None` if no usable record tells it.
    pub fn staged_volume(&self, volume: VolumeId) -> Option<StagedVolume> {
        let content = fs::read(self.file_of(volume)).ok()?;
        let record: StageRecord = serde_json::from_slice(&content).ok()?;
        (record.node_boot_id == self.node_boot_id).then_some(record.staged)
    }

    /// To be called before a mounted disk is written back.
    pub fn begin_write_back(
        &self,
        volume: VolumeId,
        generation: Generation,
        mount: &MountEntry,
    ) -> WriteBack {
        let mut staged = StagedVolume {
            generation,
            device: mount.device,
            staging: mount.mount_point.clone(),
            write_error: None,
        };
        // The disk can also be written back through the directory of a pod.
        if let Some(recorded) = self.staged_volume(volume)
            && recorded.is_same_disk(&staged)
        {
            staged.staging = recorded.staging;
        }
        let mut disks = self.disks();
        // What an earlier attempt has found lost stays lost.
        let is_known = disks
            .get(&volume)
            .is_some_and(|disk| disk.is_same_disk(&staged));
        if !is_known {
            disks.insert(volume, staged.clone());
        }
        WriteBack {
            records: self.clone(),
            volume,
            staged,
        }
    }

    /// Why something that was written to the volume's disk with this device number is lost, if anything is.
    pub fn write_error(&self, volume: VolumeId, device: DeviceNumber) -> Option<String> {
        let disks = self.disks();
        let disk = self
            .disk_with_lost_write(&disks, volume)
            .filter(|disk| disk.device == device)?;
        self.store_lost_write(volume, &disk);
        disk.write_error
    }

    fn disk_with_lost_write(&self, disks: &Disks, volume: VolumeId) -> Option<StagedVolume> {
        let has_lost = |disk: &StagedVolume| disk.write_error.is_some();
        let known = disks.get(&volume).cloned().filter(has_lost);
        known.or_else(|| self.staged_volume(volume).filter(has_lost))
    }

    /// Does nothing if the record is already there. If it cannot be stored, the next call tries it again.
    fn store_lost_write(&self, volume: VolumeId, disk: &StagedVolume) {
        if self.staged_volume(volume).as_ref() == Some(disk) {
            return;
        }
        if let Err(error) = self.store(volume, disk) {
            tracing::error!(
                %volume,
                "only this process knows that something written to the volume is lost: {error}"
            );
        }
    }

    /// Tries once more to store what only this process knows. To be called when it ends.
    pub fn store_lost_writes(&self) {
        for (volume, disk) in self.disks().iter() {
            if disk.write_error.is_some() {
                self.store_lost_write(*volume, disk);
            }
        }
    }

    /// Stores what is about to be mounted. If the disk is mounted already, what its file system has lost stays lost.
    /// An older disk is gone, together with what was lost there.
    pub fn store_before_mount(
        &self,
        volume: VolumeId,
        mut staged: StagedVolume,
        is_already_mounted: bool,
    ) -> io::Result<()> {
        let device = staged.device;
        let stays = |disk: &StagedVolume| is_already_mounted && disk.device == device;
        let mut disks = self.disks();
        let mut lost = self.disk_with_lost_write(&disks, volume);
        if let Some(disk) = lost.take_if(|disk| stays(disk)) {
            staged.write_error = disk.write_error;
        }
        self.store(volume, &staged)?;
        disks.retain(|known, disk| *known != volume || stays(disk));
        warn_about_lost_write(volume, lost);
        Ok(())
    }

    /// Returns when the record is on the node's disk.
    pub(super) fn store(&self, volume: VolumeId, staged: &StagedVolume) -> io::Result<()> {
        let content = serde_json::to_vec(&StageRecord {
            node_boot_id: self.node_boot_id,
            staged: staged.clone(),
        })?;
        let file = self.file_of(volume);
        self.replace(&file, &content)
            .map_err(while_doing(format!("cannot write {}", file.display())))
    }

    /// For a volume that is no longer on this node.
    pub fn remove(&self, volume: VolumeId) -> io::Result<()> {
        let file = self.file_of(volume);
        let mut disks = self.disks();
        let lost = self.disk_with_lost_write(&disks, volume);
        match fs::remove_file(&file) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(while_doing(format!("cannot remove {}", file.display()))(
                    error,
                ));
            }
            Ok(()) | Err(_) => {}
        }
        disks.remove(&volume);
        warn_about_lost_write(volume, lost);
        Ok(())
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

/// The disk is gone, so nobody has to give anything up any more. But nobody has confirmed the loss either.
fn warn_about_lost_write(volume: VolumeId, lost: Option<StagedVolume>) {
    if let Some(StagedVolume {
        generation,
        write_error: Some(reason),
        ..
    }) = lost
    {
        tracing::warn!(
            %volume,
            %generation,
            "the disk is gone, and something that was written to it had been lost before: {reason}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::mounts::Propagation;
    use crate::test_log;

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

    fn staged(generation: u64, device: DeviceNumber) -> StagedVolume {
        StagedVolume {
            generation: Generation(generation),
            device,
            staging: PathBuf::from("/kube let/staging"),
            write_error: None,
        }
    }

    #[test]
    fn record_survives_a_restart_of_the_plugin() {
        let plugin_directory = tempfile::tempdir().unwrap();
        // Whoever only reads must not take a wrong directory for one without records.
        StageRecords::open_existing(plugin_directory.path()).unwrap_err();
        let records = StageRecords::open(plugin_directory.path()).unwrap();
        assert_eq!(records.generation_of(VOLUME, DISK), None);
        records.store(VOLUME, &staged(3, DISK)).unwrap();
        records.store(VOLUME, &staged(4, DISK)).unwrap();

        let records = StageRecords::open_existing(plugin_directory.path()).unwrap();
        assert_eq!(records.directory, plugin_directory.path().join("volumes"));
        assert_eq!(records.staged_volume(VOLUME), Some(staged(4, DISK)));
        assert_eq!(records.staged_volume(OTHER_VOLUME), None);
        assert_eq!(records.generation_of(VOLUME, DISK), Some(Generation(4)));
        assert_eq!(records.generation_of(OTHER_VOLUME, DISK), None);

        records.remove(VOLUME).unwrap();
        records.remove(VOLUME).unwrap();
        assert_eq!(records.generation_of(VOLUME, DISK), None);
        assert_eq!(fs::read_dir(&records.directory).unwrap().count(), 0);
    }

    #[test]
    fn lost_write_is_remembered_for_the_disk_that_lost_it() {
        let plugin_directory = tempfile::tempdir().unwrap();
        let records = StageRecords::open(plugin_directory.path()).unwrap();
        records.store(VOLUME, &staged(3, DISK)).unwrap();
        assert_eq!(records.write_error(VOLUME, DISK), None);
        let reason = Some("I/O error".to_string());
        let with_error = StagedVolume {
            write_error: reason.clone(),
            ..staged(3, DISK)
        };
        records.store(VOLUME, &with_error).unwrap();
        let records = StageRecords::open_existing(plugin_directory.path()).unwrap();
        assert_eq!(records.write_error(VOLUME, DISK), reason);
        assert_eq!(records.write_error(VOLUME, OTHER_DISK), None);
        assert_eq!(records.write_error(OTHER_VOLUME, DISK), None);
        // A new disk starts afresh, also with the number of the old one.
        records.store(VOLUME, &staged(4, DISK)).unwrap();
        assert_eq!(records.write_error(VOLUME, DISK), None);
    }

    fn mount_of(disk: DeviceNumber) -> MountEntry {
        MountEntry {
            mount_point: PathBuf::from("/kube let/staging"),
            device: disk,
            options: Vec::new(),
            propagation: Propagation::Shared,
            stopped_after_error: false,
        }
    }

    /// The process that writes back can end long after its call, and meanwhile the NAS can have restarted.
    #[test]
    fn lost_write_of_a_disk_that_is_gone_does_not_count_for_the_next_one() {
        test_log::start();
        let plugin_directory = tempfile::tempdir().unwrap();
        let records = StageRecords::open(plugin_directory.path()).unwrap();
        for is_replaced in [true, false] {
            records.store(VOLUME, &staged(3, DISK)).unwrap();
            let late = records.begin_write_back(VOLUME, Generation(3), &mount_of(DISK));
            if is_replaced {
                records
                    .store_before_mount(VOLUME, staged(4, OTHER_DISK), false)
                    .unwrap();
            } else {
                records.remove(VOLUME).unwrap();
            }
            late.note_lost_write("I/O error");
            for disk in [DISK, OTHER_DISK] {
                assert_eq!(records.write_error(VOLUME, disk), None);
            }
            let expected = is_replaced.then(|| staged(4, OTHER_DISK));
            assert_eq!(records.staged_volume(VOLUME), expected);
        }
    }

    #[test]
    fn lost_write_stays_when_the_same_disk_is_mounted_once_more() {
        test_log::start();
        let plugin_directory = tempfile::tempdir().unwrap();
        let records = StageRecords::open(plugin_directory.path()).unwrap();
        records.store(VOLUME, &staged(3, DISK)).unwrap();
        let first = records.begin_write_back(VOLUME, Generation(3), &mount_of(DISK));
        let second = records.begin_write_back(VOLUME, Generation(3), &mount_of(DISK));
        first.note_lost_write("first");
        let mount_again = || records.store_before_mount(VOLUME, staged(3, DISK), true);
        mount_again().unwrap();
        let stored = || {
            let records = StageRecords::open(plugin_directory.path()).unwrap();
            records.write_error(VOLUME, DISK)
        };
        assert_eq!(stored().as_deref(), Some("first"));
        // It has begun before the mount and ends after it.
        second.note_lost_write("second");
        mount_again().unwrap();
        assert_eq!(stored().as_deref(), Some("second"));
        // Without the older mount, the disk was checked and starts afresh.
        records
            .store_before_mount(VOLUME, staged(3, DISK), false)
            .unwrap();
        assert_eq!(records.write_error(VOLUME, DISK), None);
        assert_eq!(stored(), None);
    }

    /// `node abandon` looks for the mounts of a dead disk at the staging path, wherever the disk was written back.
    #[test]
    fn writing_back_through_another_mount_keeps_the_staging_path() {
        test_log::start();
        let plugin_directory = tempfile::tempdir().unwrap();
        let records = StageRecords::open(plugin_directory.path()).unwrap();
        records.store(VOLUME, &staged(3, DISK)).unwrap();
        let in_pod = MountEntry {
            mount_point: PathBuf::from("/kubelet/pods/one"),
            ..mount_of(DISK)
        };
        let write_back = records.begin_write_back(VOLUME, Generation(3), &in_pod);
        write_back.note_lost_write("I/O error");
        let expected = StagedVolume {
            write_error: Some("I/O error".to_string()),
            ..staged(3, DISK)
        };
        assert_eq!(records.staged_volume(VOLUME), Some(expected));
    }

    #[test]
    fn plugin_stores_a_lost_write_at_the_latest_when_it_ends() {
        test_log::start();
        let plugin_directory = tempfile::tempdir().unwrap();
        let records = StageRecords::open(plugin_directory.path()).unwrap();
        let write_back = records.begin_write_back(VOLUME, Generation(3), &mount_of(DISK));
        fs::remove_dir(&records.directory).unwrap();
        write_back.note_lost_write("I/O error");
        fs::create_dir(&records.directory).unwrap();
        records.store_lost_writes();
        let records = StageRecords::open(plugin_directory.path()).unwrap();
        let reason = records.write_error(VOLUME, DISK);
        assert_eq!(reason.as_deref(), Some("I/O error"));
    }

    /// Nobody has confirmed that the data is lost, so at least the log tells it.
    #[test]
    fn log_tells_what_was_lost_when_the_disk_is_gone() {
        test_log::start();
        let plugin_directory = tempfile::tempdir().unwrap();
        for is_replaced in [true, false] {
            let volume = VolumeId(Uuid::new_v4());
            let lost = StagedVolume {
                write_error: Some("the reason".to_string()),
                ..staged(3, DISK)
            };
            // Also in a plugin that has not found it out itself.
            let records = StageRecords::open(plugin_directory.path()).unwrap();
            records.store(volume, &lost).unwrap();
            for _ in 0..2 {
                if is_replaced {
                    records
                        .store_before_mount(volume, staged(4, OTHER_DISK), false)
                        .unwrap();
                } else {
                    records.remove(volume).unwrap();
                }
            }
            let lines = test_log::lines_with(&volume.to_string());
            assert_eq!(lines.len(), 1, "{lines:?}");
            for part in ["WARN", "generation=3", "the disk is gone", "the reason"] {
                assert!(lines[0].contains(part), "{}", lines[0]);
            }
        }
    }

    /// From before the driver remembered lost writes.
    #[test]
    fn record_of_an_earlier_version_is_still_valid() {
        let plugin_directory = tempfile::tempdir().unwrap();
        let records = StageRecords::open(plugin_directory.path()).unwrap();
        records.store(VOLUME, &staged(3, DISK)).unwrap();
        let file = records.file_of(VOLUME);
        let content = fs::read_to_string(&file).unwrap();
        let earlier = content.replace(",\"write_error\":null", "");
        assert_ne!(earlier, content);
        fs::write(&file, earlier).unwrap();
        assert_eq!(records.staged_volume(VOLUME), Some(staged(3, DISK)));
    }

    #[test]
    fn record_is_void_after_a_restart_of_the_node() {
        let plugin_directory = tempfile::tempdir().unwrap();
        let mut records = StageRecords::open(plugin_directory.path()).unwrap();
        records.store(VOLUME, &staged(3, DISK)).unwrap();
        records.node_boot_id = Uuid::from_u128(7);
        assert_eq!(records.generation_of(VOLUME, DISK), None);
        assert_eq!(records.staged_volume(VOLUME), None);
    }

    #[test]
    fn record_of_a_mount_that_never_happened_does_not_describe_the_older_mount() {
        let plugin_directory = tempfile::tempdir().unwrap();
        let records = StageRecords::open(plugin_directory.path()).unwrap();
        records.store(VOLUME, &staged(3, DISK)).unwrap();
        records.store(VOLUME, &staged(4, OTHER_DISK)).unwrap();
        assert_eq!(records.generation_of(VOLUME, DISK), None);
    }

    #[test]
    fn damaged_record_tells_nothing_and_can_be_replaced() {
        let plugin_directory = tempfile::tempdir().unwrap();
        let records = StageRecords::open(plugin_directory.path()).unwrap();
        records.store(VOLUME, &staged(3, DISK)).unwrap();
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
        records.store(VOLUME, &staged(4, DISK)).unwrap();
        assert_eq!(records.generation_of(VOLUME, DISK), Some(Generation(4)));
    }
}
