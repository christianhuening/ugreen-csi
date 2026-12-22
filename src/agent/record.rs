//! What the agent knows about a volume, stored as `volume.json` beside the volume's data.
//!
//! A record that cannot be read is an error of that volume. It never means that the volume does not exist.

use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::names::{Generation, VolumeId};

/// The version of the record's form. Goes up with every change, also with an added field, because an older
/// agent would drop that field when it stores the record again.
pub const FORMAT_VERSION: u32 = 1;

const RECORD_FILE: &str = "volume.json";

/// The PersistentVolumeClaim for which a volume was created. Only shown to the owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimReference {
    pub namespace: String,
    pub name: String,
}

/// One export of a volume: for one node, one generation and one boot of the NAS.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attachment {
    pub node: String,
    pub generation: Generation,
    /// The random part of the export's name.
    pub nonce: u64,
    /// The boot of the NAS in which the attachment was made. No attachment outlives it.
    pub boot_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum VolumeState {
    Detached,
    Attaching(Attachment),
    Attached {
        attachment: Attachment,
        /// How often `Attach` was answered for this generation.
        answers: u8,
    },
    Detaching(Attachment),
    Deleting,
}

impl VolumeState {
    /// The attachment, as long as its node may still reach the volume.
    pub fn attachment(&self) -> Option<&Attachment> {
        match self {
            Self::Attaching(attachment)
            | Self::Attached { attachment, .. }
            | Self::Detaching(attachment) => Some(attachment),
            Self::Detached | Self::Deleting => None,
        }
    }
}

/// Why the agent itself detached a volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentDetachReason {
    NasRestart,
    IncompleteExport,
}

/// The note that the agent detached the volume without being asked, so that nobody takes it for unused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Interrupted {
    /// The node that held the volume.
    pub node: String,
    pub reason: AgentDetachReason,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeRecord {
    /// Always [`FORMAT_VERSION`].
    pub format_version: u32,
    pub id: VolumeId,
    /// The name in the `CreateVolume` request.
    pub csi_name: String,
    pub claim: Option<ClaimReference>,
    pub size_bytes: u64,
    /// The new size, while the volume grows.
    pub growing_to: Option<u64>,
    /// Only shown to the owner. Nothing is ordered by time.
    pub created_at: String,
    /// The generation of the newest attachment. `Generation(0)` before the first one.
    pub last_generation: Generation,
    pub state: VolumeState,
    pub interrupted: Option<Interrupted>,
}

/// Why the record of an existing volume cannot be used.
#[derive(Debug, Error)]
pub enum RecordError {
    #[error("{RECORD_FILE} is missing")]
    Missing,
    #[error("{RECORD_FILE} cannot be read: {0}")]
    Unreadable(#[source] io::Error),
    #[error("{RECORD_FILE} is damaged: {0}")]
    Damaged(#[source] serde_json::Error),
    #[error(
        "{RECORD_FILE} has format version {found}, but this agent only knows version {FORMAT_VERSION}"
    )]
    UnsupportedFormat { found: u32 },
    #[error("{RECORD_FILE} belongs to volume {found}")]
    OtherVolume { found: VolumeId },
}

/// The one field that every version of a stored file has.
#[derive(Deserialize)]
pub(super) struct FormatVersion {
    pub(super) format_version: u32,
}

/// Reads the record in a volume's directory.
pub(super) fn load(directory: &Path, id: VolumeId) -> Result<VolumeRecord, RecordError> {
    let content = fs::read(directory.join(RECORD_FILE)).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            RecordError::Missing
        } else {
            RecordError::Unreadable(error)
        }
    })?;
    // The version comes first, because a record of another version may differ in everything else.
    let FormatVersion { format_version } =
        serde_json::from_slice(&content).map_err(RecordError::Damaged)?;
    if format_version != FORMAT_VERSION {
        return Err(RecordError::UnsupportedFormat {
            found: format_version,
        });
    }
    let record: VolumeRecord = serde_json::from_slice(&content).map_err(RecordError::Damaged)?;
    if record.id != id {
        return Err(RecordError::OtherVolume { found: record.id });
    }
    Ok(record)
}

/// Replaces the record in a volume's directory. Afterwards it is safely on disk, together with all other
/// entries of the directory.
pub(super) fn store(directory: &Path, record: &VolumeRecord) -> io::Result<()> {
    replace_file(directory, RECORD_FILE, &serde_json::to_vec_pretty(record)?)
}

/// Gives a file new content. After a crash at any point, and after an error, it has either the old content or
/// the new one. Also puts all other entries of the directory safely on disk.
pub(super) fn replace_file(directory: &Path, name: &str, content: &[u8]) -> io::Result<()> {
    let new_path = directory.join(format!("{name}.new"));
    // An interrupted call may have left its file. A file of our own has the right mode for certain.
    match fs::remove_file(&new_path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        Ok(()) | Err(_) => {}
    }
    let mut new_file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&new_path)?;
    new_file.write_all(content)?;
    new_file.sync_all()?;
    fs::rename(&new_path, directory.join(name))?;
    File::open(directory)?.sync_all()
}

#[cfg(test)]
mod tests {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const VOLUME: VolumeId = VolumeId(Uuid::from_u128(0xc49f_7492_b056_5a64_bf87_0008_eb67_4168));
    const OTHER_VOLUME: VolumeId =
        VolumeId(Uuid::from_u128(0x5b1c_0c5e_93a4_5d0e_8a51_6f0f_2f1b_7c11));

    fn example_attachment() -> Attachment {
        Attachment {
            node: "node-1.example.org".to_string(),
            generation: Generation(7),
            // More than a JSON reader that uses floating-point numbers can represent.
            nonce: u64::MAX - 1,
            boot_id: Uuid::from_u128(0x1111_2222_3333_4444_8555_6666_7777_8888),
        }
    }

    fn example_record(state: VolumeState) -> VolumeRecord {
        VolumeRecord {
            format_version: FORMAT_VERSION,
            id: VOLUME,
            csi_name: "pvc-1".to_string(),
            claim: Some(ClaimReference {
                namespace: "default".to_string(),
                name: "data".to_string(),
            }),
            size_bytes: 16 << 20,
            growing_to: None,
            created_at: "2026-12-22T10:00:00Z".to_string(),
            last_generation: Generation(7),
            state,
            interrupted: None,
        }
    }

    #[test]
    fn state_round_trips_for_every_variant() {
        let directory = tempfile::tempdir().unwrap();
        for state in [
            VolumeState::Detached,
            VolumeState::Attaching(example_attachment()),
            VolumeState::Attached {
                attachment: example_attachment(),
                answers: 2,
            },
            VolumeState::Detaching(example_attachment()),
            VolumeState::Deleting,
        ] {
            let record = example_record(state);
            store(directory.path(), &record).unwrap();
            assert_eq!(load(directory.path(), VOLUME).unwrap(), record);
        }
    }

    #[test]
    fn optional_parts_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        for reason in [
            AgentDetachReason::NasRestart,
            AgentDetachReason::IncompleteExport,
        ] {
            let record = VolumeRecord {
                claim: None,
                growing_to: Some(32 << 20),
                interrupted: Some(Interrupted {
                    node: "node-1".to_string(),
                    reason,
                }),
                ..example_record(VolumeState::Detached)
            };
            store(directory.path(), &record).unwrap();
            assert_eq!(load(directory.path(), VOLUME).unwrap(), record);
        }
    }

    /// Written down here because every later version has to read the records that this one stored.
    #[test]
    fn stored_form_stays_readable() {
        let directory = tempfile::tempdir().unwrap();
        let stored = r#"{
            "format_version": 1,
            "id": "c49f7492-b056-5a64-bf87-0008eb674168",
            "csi_name": "pvc-1",
            "claim": { "namespace": "default", "name": "data" },
            "size_bytes": 16777216,
            "growing_to": 33554432,
            "created_at": "2026-12-22T10:00:00Z",
            "last_generation": 7,
            "state": {
                "attached": {
                    "attachment": {
                        "node": "node-1.example.org",
                        "generation": 7,
                        "nonce": 18446744073709551614,
                        "boot_id": "11112222-3333-4444-8555-666677778888"
                    },
                    "answers": 2
                }
            },
            "interrupted": { "node": "node-2", "reason": "nas_restart" }
        }"#;
        fs::write(directory.path().join(RECORD_FILE), stored).unwrap();
        assert_eq!(
            load(directory.path(), VOLUME).unwrap(),
            VolumeRecord {
                growing_to: Some(32 << 20),
                interrupted: Some(Interrupted {
                    node: "node-2".to_string(),
                    reason: AgentDetachReason::NasRestart,
                }),
                ..example_record(VolumeState::Attached {
                    attachment: example_attachment(),
                    answers: 2,
                })
            }
        );
    }

    #[test]
    fn damaged_record_is_an_error_not_absent() {
        let directory = tempfile::tempdir().unwrap();
        let record_path = directory.path().join(RECORD_FILE);
        assert!(matches!(
            load(directory.path(), VOLUME),
            Err(RecordError::Missing)
        ));

        store(directory.path(), &example_record(VolumeState::Detached)).unwrap();
        let complete = fs::read_to_string(&record_path).unwrap();
        for damaged in [
            String::new(),
            complete[..complete.len() / 2].to_string(),
            "\0".repeat(complete.len()),
            "{}".to_string(),
            r#"{"format_version": 1}"#.to_string(),
            complete.replace("detached", "lost"),
            complete.replace("size_bytes", "size"),
        ] {
            fs::write(&record_path, &damaged).unwrap();
            let error = load(directory.path(), VOLUME).unwrap_err();
            assert!(
                matches!(error, RecordError::Damaged(_)),
                "{damaged:?}: {error}"
            );
            assert_eq!(fs::read_to_string(&record_path).unwrap(), damaged);
        }

        fs::remove_file(&record_path).unwrap();
        fs::create_dir(&record_path).unwrap();
        assert!(matches!(
            load(directory.path(), VOLUME),
            Err(RecordError::Unreadable(_))
        ));
    }

    #[test]
    fn record_of_another_volume_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        store(directory.path(), &example_record(VolumeState::Detached)).unwrap();
        assert!(matches!(
            load(directory.path(), OTHER_VOLUME),
            Err(RecordError::OtherVolume { found: VOLUME })
        ));
    }

    #[test]
    fn newer_format_version_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        // A newer version may look different in every other way.
        fs::write(
            directory.path().join(RECORD_FILE),
            r#"{"format_version": 2, "id": 5, "snapshots": []}"#,
        )
        .unwrap();
        assert!(matches!(
            load(directory.path(), VOLUME),
            Err(RecordError::UnsupportedFormat { found: 2 })
        ));
    }

    #[test]
    fn store_survives_leftover_temporary_file() {
        let directory = tempfile::tempdir().unwrap();
        let old_record = example_record(VolumeState::Detached);
        store(directory.path(), &old_record).unwrap();
        let leftover = directory.path().join("volume.json.new");
        fs::write(&leftover, "x".repeat(100_000)).unwrap();
        fs::set_permissions(&leftover, Permissions::from_mode(0o644)).unwrap();
        assert_eq!(load(directory.path(), VOLUME).unwrap(), old_record);

        let new_record = example_record(VolumeState::Attaching(example_attachment()));
        store(directory.path(), &new_record).unwrap();

        assert_eq!(load(directory.path(), VOLUME).unwrap(), new_record);
        let entries: Vec<_> = fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, [RECORD_FILE]);
        let mode = fs::metadata(directory.path().join(RECORD_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn store_never_creates_the_volume_directory() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing");
        store(&missing, &example_record(VolumeState::Detached)).unwrap_err();
        assert!(!missing.exists());
    }
}
