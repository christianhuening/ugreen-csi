//! The directory on the NAS that holds the volumes.
//!
//! ```text
//! <root>/agent.lock                              created first by `agent init`, see `lock.rs`
//! <root>/marker.json                             the agent's instance ID, written last by `agent init`
//! <root>/spare                                   space for records on a full NAS volume
//! <root>/volumes/<volume id>/data.img            the disk
//! <root>/volumes/<volume id>/volume.json         its record
//! <root>/volumes/<volume id>/write-back-failed   only after a write error, see below
//! <root>/volumes/.creating-<volume id>/          a volume that is not finished yet
//! <root>/volumes/.deleting-<volume id>/          a volume that is no longer there
//! ```
//!
//! # When the NAS volume is full
//!
//! Every change of a volume's state writes a new record, and so needs a free block. If other data has taken all
//! of them, the agent gives back a part of its spare file, stores the record, and reserves the part again.
//! Otherwise no volume could be attached, detached or deleted until somebody frees space.
//!
//! # When the NAS cannot write to its disk
//!
//! The fence writes a volume's file back to the disk, and so does every growth. If that fails, writes of the node may
//! be lost, and Linux says so only once. So whoever learns it leaves the empty file `write-back-failed` beside the
//! data. The volume is not attached again before the owner has accepted the loss with
//! [`VolumeFiles::accept_write_loss`].
//!
//! # Calling this from async code
//!
//! Everything here blocks, for as long as a slow disk or `mkfs.ext4` takes. Call it inside
//! `tokio::task::spawn_blocking`, never directly in an async task, where [`VolumeFiles::create`] would panic.
//! Such a call also runs to its end when nobody waits for it any more.
//!
//! The caller makes sure that two calls for one volume never overlap. Calls for different volumes may.

use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, DirBuilder, File, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::{Mutex, MutexGuard, PoisonError};

use rustix::fs::{Advice, FallocateFlags, Mode, OFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use super::lock::LOCK_FILE;
use super::record::{self, FormatVersion, RecordError, VolumeRecord};
use super::step_hook::StepHook;
use crate::names::{InstanceId, VolumeId};
use crate::process::{self, Limit, ProcessError};
use crate::volume_size::rounded_size;

const MARKER_FILE: &str = "marker.json";
const MARKER_FORMAT_VERSION: u32 = 1;
const SPARE_FILE: &str = "spare";
const VOLUMES_DIRECTORY: &str = "volumes";
const DATA_FILE: &str = "data.img";
const WRITE_BACK_FAILED_FILE: &str = "write-back-failed";
const CREATING_PREFIX: &str = ".creating-";
const DELETING_PREFIX: &str = ".deleting-";

const MEBIBYTE: u64 = 1 << 20;
const GIBIBYTE: u64 = 1 << 30;
const SPARE_BYTES: u64 = MEBIBYTE;
/// How much of the spare file is given back for one record, which needs a single block. Not all of the spare: a
/// program that keeps writing takes whatever is free. On ext4 beside such a program, the spare lasted for one
/// change when all of it was given back, and for about 15 changes with parts of this size.
const SPARE_PART_BYTES: u64 = SPARE_BYTES / 16;
/// With less than this, the spare file counts as missing. So the owner learns early that other data is using it
/// up, but not because of the few blocks that a full ext4 can cost.
const SPARE_ENOUGH_BYTES: u64 = SPARE_BYTES / 4 * 3;

/// The content of the marker file. Without it, this is not the agent's directory.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    format_version: u32,
    instance_id: InstanceId,
}

#[derive(Debug, Error)]
pub enum FilesError {
    #[error("{} is missing. Is the NAS volume mounted, and has `agent init` run?", .path.display())]
    MarkerMissing { path: PathBuf },
    #[error("{} exists already", .path.display())]
    MarkerExists { path: PathBuf },
    #[error("{} is damaged: {source}", .path.display())]
    MarkerDamaged {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("{} has the unknown format version {found}", .path.display())]
    MarkerUnsupported { path: PathBuf, found: u32 },
    #[error("{} is already in use for something else", .path.display())]
    DirectoryInUse { path: PathBuf },
    #[error(
        "{} belongs to the user with the ID {owner}, who could replace the settings and keys of the agent in it. Give \
         it to the user of the agent: chown {user} {}",
        .path.display(), .path.display()
    )]
    ForeignOwner {
        path: PathBuf,
        owner: u32,
        user: u32,
    },
    #[error(
        "everybody who may write to {} could replace the settings and keys of the agent in it. Allow that to nobody \
         else: chmod 700 {}",
        .path.display(), .path.display()
    )]
    WritableByOthers { path: PathBuf },
    #[error(
        "{} has the name of the agent's spare file, but does not belong to this agent. Move it away",
        .path.display()
    )]
    SpareNameTaken { path: PathBuf },
    #[error("volume {0} exists already")]
    VolumeExists(VolumeId),
    #[error("{0} bytes is not a possible volume size")]
    InvalidSize(u64),
    #[error("the volume has {current_bytes} bytes and cannot shrink to {requested_bytes}")]
    Shrinking {
        current_bytes: u64,
        requested_bytes: u64,
    },
    #[error(
        "cannot reserve {needed_bytes} bytes: the NAS volume has only {available_bytes} bytes left \
         beside the space that has to stay free"
    )]
    NoSpace {
        needed_bytes: u64,
        available_bytes: u64,
    },
    #[error(
        "the file system of {} cannot reserve space (fallocate). Volumes need ext4", .path.display()
    )]
    ReservationUnsupported { path: PathBuf },
    #[error("{} {problem}", .path.display())]
    DataFile {
        path: PathBuf,
        problem: DataFileProblem,
    },
    #[error("mkfs.ext4 failed ({status}): {message}")]
    Format { status: ExitStatus, message: String },
    #[error(
        "cannot store the record in {}: the NAS volume is completely full. Free some space on it", .path.display()
    )]
    NoSpaceForRecord { path: PathBuf },
    /// Nobody knows whether the volume exists. The caller has to load its volumes again.
    #[error("the file system of {} takes no changes any more: {source}", .path.display())]
    StateUnknown { path: PathBuf, source: io::Error },
    /// The NAS could not write a volume to its disk, so writes of the node may be lost. The next try can succeed
    /// although they are, so the call that has failed leaves a note. That may have failed as well, and the caller has
    /// to make sure of the note before it tries again.
    #[error("cannot write {} back to the disk, so its last writes may be lost: {source}", .path.display())]
    NotWrittenBack { path: PathBuf, source: io::Error },
    #[error("cannot remove everything that interrupted calls have left: {}", joined(.0))]
    LeftoversRemain(Vec<FilesError>),
    #[error(transparent)]
    Process(#[from] ProcessError),
    #[error("cannot {action} {}: {source}", .path.display())]
    System {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
}

/// Why a volume's data file must not be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum DataFileProblem {
    #[error("is missing")]
    Missing,
    #[error("is not a regular file")]
    NotRegular,
    #[error("is not in a real directory, but for example behind a link")]
    DirectoryNotReal,
    #[error("has {found_bytes} bytes instead of the recorded {recorded_bytes}")]
    WrongSize {
        recorded_bytes: u64,
        found_bytes: u64,
    },
}

/// How much of the NAS volume has to stay free: the larger of both values.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FreeSpaceMargin {
    pub(crate) percent: u64,
    pub(crate) bytes: u64,
}

impl FreeSpaceMargin {
    pub(crate) const STANDARD: Self = Self {
        percent: 5,
        bytes: 50 * GIBIBYTE,
    };

    fn bytes_of(self, file_system_bytes: u64) -> u64 {
        (file_system_bytes / 100 * self.percent).max(self.bytes)
    }
}

/// For messages about "the NAS volume".
impl fmt::Display for FreeSpaceMargin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { percent, bytes } = self;
        let gibibytes = bytes / GIBIBYTE;
        write!(
            formatter,
            "{percent} percent of it or {gibibytes} GiB, whichever is larger,"
        )
    }
}

/// The space of the NAS volume that holds the volume directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Space {
    pub total_bytes: u64,
    pub free_bytes: u64,
    /// How much of the free space volumes may still take. The rest has to stay free.
    pub available_bytes: u64,
}

/// Reserves a range of a file, given by its offset and its length.
type ReserveSpace = fn(&File, u64, u64) -> rustix::io::Result<()>;

/// The volumes of one agent.
#[derive(Debug)]
pub struct VolumeFiles {
    volumes_directory: PathBuf,
    spare_path: PathBuf,
    /// A field so that tests can lower it.
    pub(crate) margin: FreeSpaceMargin,
    /// Reserves a range of a file without changing its size. A field so that tests can let it fail.
    pub(super) reserve: ReserveSpace,
    /// Gives a directory another name. A field so that tests can let it fail.
    rename: fn(&Path, &Path) -> io::Result<()>,
    /// Puts the names in a directory safely on disk. A field so that tests can let it fail.
    pub(super) sync_directory: fn(&Path) -> io::Result<()>,
    /// Puts the content of a data file safely on disk. A field so that tests can let it fail.
    pub(super) sync_data: fn(&File) -> io::Result<()>,
    /// Replaces the record in a volume's directory. A field so that tests can let it fail.
    pub(super) store_record: fn(&Path, &VolumeRecord) -> io::Result<()>,
    pub(super) steps: StepHook,
    /// Held from the look at the free space until the space is reserved. Otherwise two volumes could count
    /// on the same free space.
    space: Mutex<()>,
    /// Held from giving back a part of the spare file until that is reserved again. May be taken while `space` is
    /// held, never the other way round.
    spare: Mutex<()>,
}

impl VolumeFiles {
    /// Opens the directory of an existing agent. Changes nothing, except that it reserves the spare file. Whether
    /// that worked, [`Self::spare_is_present`] tells.
    pub fn open(root: &Path) -> Result<(Self, InstanceId), FilesError> {
        Self::open_with(root, reserve_space)
    }

    fn open_with(root: &Path, reserve: ReserveSpace) -> Result<(Self, InstanceId), FilesError> {
        let instance = Self::instance(root)?;
        let volumes_directory = root.join(VOLUMES_DIRECTORY);
        // Fails early if it is missing. An agent without it would report that there are no volumes.
        require_readable(&volumes_directory)?;
        let files = Self {
            volumes_directory,
            spare_path: root.join(SPARE_FILE),
            margin: FreeSpaceMargin::STANDARD,
            reserve,
            rename: |old_path, new_path| fs::rename(old_path, new_path),
            sync_directory: |directory| File::open(directory)?.sync_all(),
            sync_data: File::sync_all,
            store_record: record::store,
            steps: StepHook::default(),
            space: Mutex::new(()),
            spare: Mutex::new(()),
        };
        // The volumes work without it, too.
        files.restore_spare().ok();
        Ok((files, instance))
    }

    /// Reads the instance ID of the agent that owns the directory, and changes nothing.
    pub fn instance(root: &Path) -> Result<InstanceId, FilesError> {
        read_marker(&root.join(MARKER_FILE))
    }

    /// The first step of `agent init`: creates the directory if it is missing, and keeps everybody else out of it.
    /// Refuses, and changes nothing, if the directory belongs to an agent or is in use for something else. The lock
    /// file, which `agent init` creates next, tells an interrupted `agent init` from something else.
    pub fn prepare(root: &Path) -> Result<(), FilesError> {
        let marker_path = root.join(MARKER_FILE);
        if exists(&marker_path)? {
            return Err(FilesError::MarkerExists { path: marker_path });
        }
        make_private_directory(root)?;
        if !is_empty(root)? && !exists(&root.join(LOCK_FILE))? {
            return Err(FilesError::DirectoryInUse {
                path: root.to_path_buf(),
            });
        }
        Ok(())
    }

    /// Prepares the directory for a new agent and draws its instance ID. Only for `agent init`.
    ///
    /// `write_other_files` creates what else belongs to an agent. It runs when nothing is in the way any more, and
    /// before the marker is written. So a directory with a marker is always complete, and after an interruption
    /// everything can be repeated.
    pub fn initialise_with(
        root: &Path,
        write_other_files: impl FnOnce() -> Result<(), FilesError>,
    ) -> Result<InstanceId, FilesError> {
        Self::prepare(root)?;
        let marker_path = root.join(MARKER_FILE);
        let volumes_directory = root.join(VOLUMES_DIRECTORY);
        make_private_directory(&volumes_directory)?;
        // Volumes that lost their marker. With a new instance ID nobody would find them any more.
        if !is_empty(&volumes_directory)? {
            return Err(FilesError::DirectoryInUse {
                path: volumes_directory,
            });
        }
        // Not this agent's, which creates its spare file only when it has a marker. Later nobody could tell.
        let spare_path = root.join(SPARE_FILE);
        if exists(&spare_path)? {
            return Err(FilesError::SpareNameTaken { path: spare_path });
        }
        write_other_files()?;
        let marker = Marker {
            format_version: MARKER_FORMAT_VERSION,
            instance_id: InstanceId(Uuid::new_v4()),
        };
        // The last step, because the marker says that everything is there.
        serde_json::to_vec_pretty(&marker)
            .map_err(io::Error::from)
            .map_err(system_error("write", &marker_path))
            .and_then(|content| write_file(root, MARKER_FILE, &content))?;
        Ok(marker.instance_id)
    }

    /// Prepares a directory in which nothing but the volumes matters.
    #[cfg(test)]
    pub(super) fn initialise(root: &Path) -> Result<InstanceId, FilesError> {
        Self::initialise_with(root, || Ok(()))
    }

    /// All volumes, also those whose record cannot be used. Never a part of them: if the directory cannot be
    /// read to its end, that is an error.
    #[expect(
        clippy::type_complexity,
        reason = "one level for the call, one for each volume"
    )]
    pub fn load_all(
        &self,
    ) -> Result<Vec<(VolumeId, Result<VolumeRecord, RecordError>)>, FilesError> {
        let names = entry_names(&self.volumes_directory)?;
        // Whatever has another name is unfinished or was not made by an agent.
        let ids = names.iter().filter_map(|name| name.parse().ok());
        Ok(ids
            .map(|id| (id, record::load(&self.volume_directory(id), id)))
            .collect())
    }

    /// Replaces the record of an existing volume. When this succeeds, the record is safely on disk. Works also
    /// on a full NAS volume, as long as the spare file is there.
    ///
    /// After an error the disk may hold the old record or already the new one. So neither of them may be acted
    /// on before another call has succeeded.
    pub fn store(&self, record: &VolumeRecord) -> Result<(), FilesError> {
        let directory = self.volume_directory(record.id);
        self.with_help_of_spare(|| {
            self.steps.around("store the record", || {
                (self.store_record)(&directory, record)
            })
        })
        .map_err(store_error(&directory))
    }

    /// Makes a change that needs a few blocks at most. If the NAS volume is completely full, it gets them from the
    /// spare file.
    fn with_help_of_spare(&self, change: impl Fn() -> io::Result<()>) -> io::Result<()> {
        let mut changed = change();
        // Until the spare file is complete again. Whoever needs it at the same time waits for that.
        let spare = self.lock_spare();
        if changed.as_ref().is_err_and(is_lack_of_space) {
            self.give_back_part_of_spare(&spare);
            changed = change();
        }
        // The change matters more. The next one tries it again.
        self.fill_spare(&spare).ok();
        changed
    }

    /// Whether the spare file is there with at least three quarters of its space. If not, the owner should be
    /// warned: on a full NAS volume, every change of a volume's state can cost another part of it, and when nothing
    /// is left, such changes fail. The reason comes from [`Self::restore_spare`].
    pub fn spare_is_present(&self) -> bool {
        self.spare_bytes() >= SPARE_ENOUGH_BYTES
    }

    /// Reserves again whatever the spare file has lost, as every successful change does by itself. Costs little if
    /// it lost nothing. The error says what is in the way: no space, something else that has the name of the spare
    /// file, or another failure of the file system.
    pub fn restore_spare(&self) -> Result<(), FilesError> {
        self.fill_spare(&self.lock_spare())
    }

    /// Creates a volume with a file system and all of its space reserved. The recorded size has to come from
    /// [`rounded_size`]. After an error there is no volume, except after [`FilesError::StateUnknown`].
    pub fn create(&self, record: &VolumeRecord) -> Result<(), FilesError> {
        if rounded_size(record.size_bytes) != Some(record.size_bytes) {
            return Err(FilesError::InvalidSize(record.size_bytes));
        }
        let directory = self.volume_directory(record.id);
        if exists(&directory)? {
            return Err(FilesError::VolumeExists(record.id));
        }
        let unfinished = self.unfinished_directory(CREATING_PREFIX, record.id);
        let created = self
            .build_volume(&unfinished, record)
            .and_then(|()| self.rename_durably(&unfinished, &directory));
        if created.is_err() {
            // Gives the space back now. If that fails too, the next attempt or the next start does it, and
            // the first error is the one that explains something.
            remove_directory(&unfinished).ok();
        }
        created
    }

    /// The path of the volume's data file, for exporting it. An error if anything but a regular file with the
    /// recorded size is there. Call [`Self::finish_or_undo_growth`] first.
    pub fn verify(&self, record: &VolumeRecord) -> Result<PathBuf, FilesError> {
        self.open_verified(record)?;
        Ok(self.data_path(record.id))
    }

    /// Makes a volume larger, also while it is in use. The new size is rounded like in [`rounded_size`].
    ///
    /// `record` changes only after the change is stored. If there is not enough space, the volume keeps its old
    /// size. After any other error `record.growing_to` may be left, and the growth is finished or undone by the
    /// next call of this or of [`Self::finish_or_undo_growth`]. Look out for [`FilesError::NotWrittenBack`].
    pub fn grow(&self, record: &mut VolumeRecord, new_size: u64) -> Result<(), FilesError> {
        self.finish_or_undo_growth(record)?;
        // Before the size is set. It would make a damaged file look healthy.
        let data_file = self.open_verified(record)?;
        let data_path = self.data_path(record.id);
        let old_size = record.size_bytes;
        let new_size = rounded_size(new_size).ok_or(FilesError::InvalidSize(new_size))?;
        if new_size < old_size {
            return Err(FilesError::Shrinking {
                current_bytes: old_size,
                requested_bytes: new_size,
            });
        }
        if new_size == old_size {
            return Ok(());
        }

        let added_bytes = new_size - old_size;
        let space = self.lock_space();
        self.require_space(added_bytes)?;
        self.store_size(record, old_size, Some(new_size))?;
        let grown = self
            .steps
            .around("reserve more space", || {
                self.reserve_range(&data_file, &data_path, old_size, added_bytes)
            })
            .and_then(|()| {
                self.steps.around("set the new size", || {
                    set_size(&data_file, &data_path, new_size)
                })
            });
        drop(space);
        // The file has its new size only if all of its space is reserved. So this finishes a growth that
        // worked and undoes one that failed.
        self.finish_or_undo_growth(record)?;
        grown
    }

    /// Ends a growth that was interrupted. Does nothing if there is none. This also writes back what the node has
    /// written, so look out for [`FilesError::NotWrittenBack`].
    pub fn finish_or_undo_growth(&self, record: &mut VolumeRecord) -> Result<(), FilesError> {
        let Some(new_size) = record.growing_to else {
            return Ok(());
        };
        let data_path = self.data_path(record.id);
        let (data_file, found_bytes) = self.open_data_file(record.id)?;
        if found_bytes == record.size_bytes {
            // Frees what is reserved behind the end of the file, although its size stays the same.
            self.steps.around("undo the growth", || {
                set_size(&data_file, &data_path, record.size_bytes)
            })?;
        } else if found_bytes != new_size {
            return Err(wrong_size(data_path, record, found_bytes));
        }
        (self.sync_data)(&data_file).map_err(|source| {
            // If this fails, the caller tries it once more. The first error is the one that matters.
            self.note_failed_write_back(record.id).ok();
            FilesError::NotWrittenBack {
                path: data_path,
                source,
            }
        })?;
        self.store_size(record, found_bytes, None)
    }

    /// Reserves again whatever part of its space the volume's file has lost. Costs little if it lost none.
    pub fn restore_reservation(&self, id: VolumeId) -> Result<(), FilesError> {
        let (data_file, size) = self.open_data_file(id)?;
        self.reserve_range(&data_file, &self.data_path(id), 0, size)
    }

    /// Deletes a volume with its data. The caller has made sure that it may go, and has stored
    /// `VolumeState::Deleting`. After an error it has to be repeated.
    ///
    /// If there is no such volume, this is the same as [`Self::finish_deletion`].
    ///
    /// Refuses a volume whose directory or data file is a link, because its data would stay for ever.
    pub fn delete(&self, id: VolumeId) -> Result<(), FilesError> {
        self.remove_volume(id)?;
        // The volume is gone, whatever becomes of the spare file.
        self.restore_spare().ok();
        Ok(())
    }

    /// For a volume that is no longer there. Succeeds only when that is safely on disk, and nothing is left of it.
    /// After a deletion that has failed half way, the volume could otherwise come back when the NAS restarts.
    pub fn finish_deletion(&self, id: VolumeId) -> Result<(), FilesError> {
        if exists(&self.volume_directory(id))? {
            return Err(FilesError::VolumeExists(id));
        }
        // Also fails while the directory of all volumes is away, for example because somebody moved it. Then this
        // volume may still exist.
        (self.sync_directory)(&self.volumes_directory)
            .map_err(system_error("sync", &self.volumes_directory))?;
        self.remove_renamed(id)
    }

    /// Whether [`Self::delete`] would accept what is in the volume's directory. Ask before storing
    /// `VolumeState::Deleting`, from which there is no way back.
    pub fn check_deletable(&self, id: VolumeId) -> Result<(), FilesError> {
        match self.open_data_file(id) {
            Ok(_)
            | Err(FilesError::DataFile {
                problem: DataFileProblem::Missing,
                ..
            }) => Ok(()),
            // Of a link, only the link would go.
            Err(error) => Err(error),
        }
    }

    /// Whether the NAS has failed to write the volume back to its disk, and nobody has accepted that yet.
    pub fn write_back_has_failed(&self, id: VolumeId) -> Result<bool, FilesError> {
        exists(&self.volume_directory(id).join(WRITE_BACK_FAILED_FILE))
    }

    /// Makes sure that the note about a failed write-back is there. Whoever has learned of the error has tried it
    /// already, but that can fail too.
    pub(super) fn note_failed_write_back(&self, id: VolumeId) -> Result<(), FilesError> {
        let directory = self.volume_directory(id);
        self.steps
            .around("note the write error", || {
                note_failed_write_back(&self.data_path(id))
            })
            .map_err(system_error("note a write error in", &directory))
    }

    /// Takes the volume as it is on the disk, after the NAS has failed to write it back. The volume is not
    /// attached.
    ///
    /// Writes back what is still waiting. If that fails again, the volume stays locked.
    pub fn accept_write_loss(&self, id: VolumeId) -> Result<(), FilesError> {
        let data_path = self.data_path(id);
        let (data_file, _) = self.open_data_file(id)?;
        (self.sync_data)(&data_file).map_err(system_error("sync", &data_path))?;
        // Linux keeps what it could not write in memory, as if it had been written. Without this, everybody would
        // see the lost data until the next restart, and not what is on the disk.
        rustix::fs::fadvise(&data_file, 0, None, Advice::DontNeed)
            .map_err(io::Error::from)
            .map_err(system_error("drop the cached content of", &data_path))?;

        let directory = self.volume_directory(id);
        let note_path = directory.join(WRITE_BACK_FAILED_FILE);
        self.steps
            .around("remove the note", || match fs::remove_file(&note_path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                Ok(()) | Err(_) => (self.sync_directory)(&directory),
            })
            .map_err(system_error("remove", &note_path))
    }

    fn remove_volume(&self, id: VolumeId) -> Result<(), FilesError> {
        let directory = self.volume_directory(id);
        if !exists(&directory)? {
            return self.finish_deletion(id);
        }
        let unfinished = self.unfinished_directory(DELETING_PREFIX, id);
        // What an earlier deletion under the same ID has left.
        remove_directory(&unfinished)?;
        self.check_deletable(id)?;
        // In one step, so that an interruption never leaves half a volume.
        self.rename_durably(&directory, &unfinished)?;
        self.remove_renamed(id)
    }

    /// The last step of a deletion. The rename has to be safely on disk, or a volume without data could come back.
    fn remove_renamed(&self, id: VolumeId) -> Result<(), FilesError> {
        let unfinished = self.unfinished_directory(DELETING_PREFIX, id);
        self.steps
            .around("remove the files", || remove_directory(&unfinished))
    }

    /// How much space the NAS volume has.
    pub fn space(&self) -> Result<Space, FilesError> {
        let file_system = rustix::fs::statvfs(&self.volumes_directory)
            .map_err(io::Error::from)
            .map_err(system_error(
                "read the free space of",
                &self.volumes_directory,
            ))?;
        let total_bytes = file_system.f_blocks * file_system.f_frsize;
        let free_bytes = file_system.f_bavail * file_system.f_frsize;
        Ok(Space {
            total_bytes,
            free_bytes,
            available_bytes: free_bytes.saturating_sub(self.margin.bytes_of(total_bytes)),
        })
    }

    /// Removes what interrupted creations and deletions have left. Only while no other call is running, so at
    /// the agent's start.
    ///
    /// Tries all of them, also after a failure. An error is worth a message but no reason to refuse the start:
    /// what is left takes up space, and the volumes are not affected.
    pub fn remove_unfinished(&self) -> Result<(), FilesError> {
        let mut failures = Vec::new();
        for name in entry_names(&self.volumes_directory)? {
            let id = name
                .strip_prefix(CREATING_PREFIX)
                .or_else(|| name.strip_prefix(DELETING_PREFIX));
            if id.is_some_and(|id| id.parse::<VolumeId>().is_ok()) {
                failures.extend(remove_directory(&self.volumes_directory.join(&name)).err());
            }
        }
        // There may be room for it now, also if something is left.
        self.restore_spare().ok();
        if failures.is_empty() {
            Ok(())
        } else {
            Err(FilesError::LeftoversRemain(failures))
        }
    }

    /// Everything of a new volume, in a directory that does not count as a volume yet.
    fn build_volume(&self, directory: &Path, record: &VolumeRecord) -> Result<(), FilesError> {
        let data_path = directory.join(DATA_FILE);
        let space = self.lock_space();
        // What an interrupted creation has left may take up the space that is needed now.
        remove_directory(directory)?;
        self.require_space(record.size_bytes)?;
        create_private_directory(directory).map_err(system_error("create", directory))?;
        let data_file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&data_path)
            .map_err(system_error("create", &data_path))?;
        set_size(&data_file, &data_path, record.size_bytes)?;
        self.reserve_range(&data_file, &data_path, 0, record.size_bytes)?;
        drop(space);

        self.steps
            .around("format", || format(&data_path, record.id))?;
        // Where a file system cannot write zeros by itself, for example tmpfs, mkfs.ext4 gives space back.
        self.reserve_range(&data_file, &data_path, 0, record.size_bytes)?;
        data_file
            .sync_all()
            .map_err(system_error("sync", &data_path))?;
        // Also syncs the directory, and with it the entry of the data file.
        self.steps
            .around("store the record", || record::store(directory, record))
            .map_err(store_error(directory))
    }

    /// Renames a directory among the volumes. Afterwards the new name is safely on disk. After an error the
    /// directory has its old name, except after [`FilesError::StateUnknown`].
    fn rename_durably(&self, old_path: &Path, new_path: &Path) -> Result<(), FilesError> {
        // The list of names can need another block for the new one, also on a full NAS volume, on which the owner
        // deletes a volume to make room.
        self.with_help_of_spare(|| {
            self.steps
                .around("rename the directory", || (self.rename)(old_path, new_path))
        })
        .map_err(system_error("rename", old_path))?;
        (self.sync_directory)(&self.volumes_directory).map_err(|source| {
            let path = self.volumes_directory.clone();
            match fs::rename(new_path, old_path) {
                Ok(()) => system_error("sync", &path)(source),
                Err(_) => FilesError::StateUnknown { path, source },
            }
        })
    }

    fn volume_directory(&self, id: VolumeId) -> PathBuf {
        self.volumes_directory.join(id.to_string())
    }

    fn unfinished_directory(&self, prefix: &str, id: VolumeId) -> PathBuf {
        self.volumes_directory.join(format!("{prefix}{id}"))
    }

    /// Where the volume's data file belongs, whatever is there. The fence needs no more. For everything else,
    /// [`Self::verify`] returns it.
    pub(super) fn data_path(&self, id: VolumeId) -> PathBuf {
        self.volume_directory(id).join(DATA_FILE)
    }

    /// Opens a volume's data file to change it, and returns it with its size. Never creates one.
    ///
    /// Accepts only a regular file in the volume's own directory, and follows no link on the way. So nothing
    /// else, such as a disk of the NAS or a file on another NAS volume, is ever exported or changed.
    fn open_data_file(&self, id: VolumeId) -> Result<(File, u64), FilesError> {
        let data_path = self.data_path(id);
        let common_flags = OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let opened = rustix::fs::open(
            self.volume_directory(id),
            common_flags | OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .and_then(|directory| {
            // Without NONBLOCK, opening a pipe would wait until somebody reads from it.
            let flags = common_flags | OFlags::WRONLY | OFlags::NONBLOCK;
            rustix::fs::openat(directory, DATA_FILE, flags, Mode::empty())
        });
        let problem = match opened {
            Ok(data_file) => {
                let data_file = File::from(data_file);
                let metadata = data_file
                    .metadata()
                    .map_err(system_error("look at", &data_path))?;
                if metadata.is_file() {
                    return Ok((data_file, metadata.len()));
                }
                DataFileProblem::NotRegular
            }
            Err(Errno::NOENT) => DataFileProblem::Missing,
            Err(Errno::NOTDIR) => DataFileProblem::DirectoryNotReal,
            // A link, a directory, and a pipe or socket.
            Err(Errno::LOOP | Errno::ISDIR | Errno::NXIO) => DataFileProblem::NotRegular,
            Err(error) => return Err(system_error("open", &data_path)(error.into())),
        };
        Err(FilesError::DataFile {
            path: data_path,
            problem,
        })
    }

    /// The volume's data file, if it has the recorded size.
    fn open_verified(&self, record: &VolumeRecord) -> Result<File, FilesError> {
        let (data_file, found_bytes) = self.open_data_file(record.id)?;
        if found_bytes != record.size_bytes {
            return Err(wrong_size(self.data_path(record.id), record, found_bytes));
        }
        Ok(data_file)
    }

    fn lock_space(&self) -> MutexGuard<'_, ()> {
        // It protects no data that a panic could have left half changed.
        self.space.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Everybody who changes the spare file has to hold this, and shows it by passing on the guard.
    fn lock_spare(&self) -> MutexGuard<'_, ()> {
        // It protects no data in memory, and every use looks at the file again.
        self.spare.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How much space is reserved in the spare file. None if something else has its name.
    fn spare_bytes(&self) -> u64 {
        fs::symlink_metadata(&self.spare_path)
            .ok()
            .filter(can_be_spare)
            // The unit of `blocks` is always 512 bytes.
            .map_or(0, |metadata| metadata.blocks() * 512)
    }

    /// Opens the spare file, or creates an empty one. Follows no link, and refuses anything else with this name.
    fn open_spare(&self) -> Result<File, FilesError> {
        let name_taken = || FilesError::SpareNameTaken {
            path: self.spare_path.clone(),
        };
        // Without NONBLOCK, opening a pipe would wait until somebody reads from it.
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = match rustix::fs::open(&self.spare_path, flags, Mode::RUSR | Mode::WUSR) {
            Ok(file) => File::from(file),
            // A link, a directory, and a pipe or socket.
            Err(Errno::LOOP | Errno::ISDIR | Errno::NXIO) => return Err(name_taken()),
            Err(error) => return Err(system_error("open", &self.spare_path)(error.into())),
        };
        let metadata = file
            .metadata()
            .map_err(system_error("look at", &self.spare_path))?;
        if can_be_spare(&metadata) {
            Ok(file)
        } else {
            Err(name_taken())
        }
    }

    /// Reserves what the spare file lacks, or as much of it as there is room for.
    fn fill_spare(&self, _spare: &MutexGuard<'_, ()>) -> Result<(), FilesError> {
        if self.spare_bytes() >= SPARE_BYTES {
            return Ok(());
        }
        let file = self.open_spare()?;
        set_size(&file, &self.spare_path, SPARE_BYTES)?;
        self.reserve_range(&file, &self.spare_path, 0, SPARE_BYTES)
    }

    /// Gives back the last part of the spare file, or all of it if there is not more.
    fn give_back_part_of_spare(&self, _spare: &MutexGuard<'_, ()>) {
        let kept_bytes = self.spare_bytes().saturating_sub(SPARE_PART_BYTES);
        if let Ok(file) = self.open_spare() {
            // If this fails, there is still no space, and storing the record says so.
            file.set_len(kept_bytes).ok();
        }
    }

    fn require_space(&self, needed_bytes: u64) -> Result<(), FilesError> {
        let available_bytes = self.space()?.available_bytes;
        if needed_bytes > available_bytes {
            return Err(FilesError::NoSpace {
                needed_bytes,
                available_bytes,
            });
        }
        Ok(())
    }

    /// Reserves a range of the file without changing its size or its content.
    fn reserve_range(
        &self,
        data_file: &File,
        data_path: &Path,
        offset: u64,
        length: u64,
    ) -> Result<(), FilesError> {
        match rustix::io::retry_on_intr(|| (self.reserve)(data_file, offset, length)) {
            Ok(()) => Ok(()),
            Err(Errno::NOSPC | Errno::DQUOT) => Err(FilesError::NoSpace {
                needed_bytes: length,
                available_bytes: self.space()?.available_bytes,
            }),
            Err(Errno::OPNOTSUPP) => Err(FilesError::ReservationUnsupported {
                path: data_path.to_path_buf(),
            }),
            Err(error) => Err(system_error("reserve space for", data_path)(error.into())),
        }
    }

    /// Stores new sizes. The caller's record changes only when they are safely on disk.
    fn store_size(
        &self,
        record: &mut VolumeRecord,
        size_bytes: u64,
        growing_to: Option<u64>,
    ) -> Result<(), FilesError> {
        let changed = VolumeRecord {
            size_bytes,
            growing_to,
            ..record.clone()
        };
        self.store(&changed)?;
        *record = changed;
        Ok(())
    }
}

/// Leaves the note beside a volume's data file that the NAS could not write it back, safely on disk. Works also in
/// a process that knows nothing but the file, and changes nothing if the note is there.
pub(super) fn note_failed_write_back(data_path: &Path) -> io::Result<()> {
    let note_path = data_path.with_file_name(WRITE_BACK_FAILED_FILE);
    File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&note_path)?
        .sync_all()?;
    match note_path.parent() {
        Some(directory) => File::open(directory)?.sync_all(),
        None => Ok(()),
    }
}

/// Reserves a range of a file without changing its size or its content.
fn reserve_space(file: &File, offset: u64, length: u64) -> rustix::io::Result<()> {
    rustix::fs::fallocate(file, FallocateFlags::KEEP_SIZE, offset, length)
}

/// Whether this can be the agent's spare file. Anything else would lose data when it is cut or filled up.
fn can_be_spare(metadata: &fs::Metadata) -> bool {
    metadata.is_file() && metadata.nlink() == 1 && metadata.len() <= SPARE_BYTES
}

fn joined(errors: &[FilesError]) -> String {
    let messages: Vec<_> = errors.iter().map(ToString::to_string).collect();
    messages.join("; ")
}

fn is_lack_of_space(error: &io::Error) -> bool {
    let kind = error.kind();
    kind == io::ErrorKind::StorageFull || kind == io::ErrorKind::QuotaExceeded
}

/// Says why a record could not be stored in a directory.
pub(super) fn store_error(directory: &Path) -> impl FnOnce(io::Error) -> FilesError {
    let path = directory.to_path_buf();
    move |error| {
        if is_lack_of_space(&error) {
            FilesError::NoSpaceForRecord { path }
        } else {
            system_error("store the record in", &path)(error)
        }
    }
}

/// Adds to an error what was tried, and where.
fn system_error(action: &'static str, path: &Path) -> impl FnOnce(io::Error) -> FilesError {
    let path = path.to_path_buf();
    move |source| FilesError::System {
        action,
        path,
        source,
    }
}

/// Creates a file that only its owner can read, or replaces it. Afterwards it is safely on disk.
pub(super) fn write_file(directory: &Path, name: &str, content: &[u8]) -> Result<(), FilesError> {
    record::replace_file(directory, name, content)
        .map_err(system_error("write", &directory.join(name)))
}

fn read_marker(path: &Path) -> Result<InstanceId, FilesError> {
    let content = fs::read(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            FilesError::MarkerMissing {
                path: path.to_path_buf(),
            }
        } else {
            system_error("read", path)(error)
        }
    })?;
    let damaged = |source| FilesError::MarkerDamaged {
        path: path.to_path_buf(),
        source,
    };
    // The version comes first, because a marker of another version may differ in everything else.
    let FormatVersion { format_version } = serde_json::from_slice(&content).map_err(damaged)?;
    if format_version != MARKER_FORMAT_VERSION {
        return Err(FilesError::MarkerUnsupported {
            path: path.to_path_buf(),
            found: format_version,
        });
    }
    let marker: Marker = serde_json::from_slice(&content).map_err(damaged)?;
    Ok(marker.instance_id)
}

/// Whether there is anything with this name, also a link that leads nowhere.
fn exists(path: &Path) -> Result<bool, FilesError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(system_error("look at", path)(error)),
    }
}

fn require_readable(directory: &Path) -> Result<(), FilesError> {
    fs::read_dir(directory)
        .map(drop)
        .map_err(system_error("read", directory))
}

/// The names in a directory, in a fixed order. Without names that are not text, which no agent writes.
fn entry_names(directory: &Path) -> Result<Vec<String>, FilesError> {
    let entries = fs::read_dir(directory)
        .and_then(Iterator::collect::<io::Result<Vec<_>>>)
        .map_err(system_error("read", directory))?;
    let mut names: Vec<_> = entries
        .into_iter()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    Ok(names)
}

fn is_empty(directory: &Path) -> Result<bool, FilesError> {
    fs::read_dir(directory)
        .map(|mut entries| entries.next().is_none())
        .map_err(system_error("read", directory))
}

fn create_private_directory(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(path)
}

/// Creates a directory that only the user of this process can enter, or takes one that is there. Leaves a directory
/// alone that others may be using, for example a whole NAS volume that was given by mistake.
pub(super) fn make_private_directory(path: &Path) -> Result<(), FilesError> {
    match create_private_directory(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        result => return result.map_err(system_error("create", path)),
    }
    let metadata = fs::metadata(path).map_err(system_error("look at", path))?;
    require_owner(path, &metadata, current_user())?;
    if metadata.mode() & 0o777 == 0o700 {
        return Ok(());
    }
    if !is_empty(path)? {
        return Err(FilesError::DirectoryInUse {
            path: path.to_path_buf(),
        });
    }
    fs::set_permissions(path, Permissions::from_mode(0o700))
        .map_err(system_error("change the mode of", path))
}

/// Makes sure that nobody but the user of this process can replace what is in a directory. Whoever owns a directory
/// or may write to it can rename everything in it, and put something else in its place.
///
/// More than that is not checked here: the files in it are private themselves.
pub(super) fn require_own_directory(path: &Path) -> Result<(), FilesError> {
    let metadata = fs::metadata(path).map_err(system_error("look at", path))?;
    require_owner(path, &metadata, current_user())?;
    if metadata.mode() & 0o022 != 0 {
        return Err(FilesError::WritableByOthers {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn require_owner(path: &Path, metadata: &fs::Metadata, user: u32) -> Result<(), FilesError> {
    let owner = metadata.uid();
    if owner == user {
        return Ok(());
    }
    Err(FilesError::ForeignOwner {
        path: path.to_path_buf(),
        owner,
        user,
    })
}

fn current_user() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Removes a directory with its content, if it exists. Never follows a link out of it.
fn remove_directory(path: &Path) -> Result<(), FilesError> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result.map_err(system_error("remove", path)),
    }
}

fn wrong_size(data_path: PathBuf, record: &VolumeRecord, found_bytes: u64) -> FilesError {
    FilesError::DataFile {
        path: data_path,
        problem: DataFileProblem::WrongSize {
            recorded_bytes: record.size_bytes,
            found_bytes,
        },
    }
}

fn set_size(data_file: &File, data_path: &Path, size_bytes: u64) -> Result<(), FilesError> {
    data_file
        .set_len(size_bytes)
        .map_err(system_error("set the size of", data_path))
}

/// Creates the file system. Its UUID is the volume's ID.
fn format(data_path: &Path, id: VolumeId) -> Result<(), FilesError> {
    let program = system_program("mkfs.ext4");
    let file_system_id = id.to_string();
    let options = [
        "-F",
        "-b",
        "4096",
        "-E",
        "nodiscard,lazy_itable_init=0,lazy_journal_init=0",
        "-U",
        &file_system_id,
    ];
    let mut arguments: Vec<&OsStr> = options.iter().map(OsStr::new).collect();
    arguments.push(data_path.as_os_str());

    // A runtime of its own, so that this works on every thread that may block, and to the end even while the
    // agent's runtime shuts down.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| ProcessError::Start {
            program: program.clone(),
            source,
        })?;
    let output = runtime.block_on(process::run(&program, &arguments, Limit::None))?;
    if !output.status.success() {
        return Err(FilesError::Format {
            status: output.status,
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(())
}

/// Finds a program of e2fsprogs also where `PATH` leaves out the directories for administrators.
fn system_program(name: &str) -> String {
    let search_path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&search_path)
        // A relative entry would run whatever lies in the current directory.
        .filter(|directory| directory.is_absolute())
        .chain(["/usr/sbin", "/sbin"].map(PathBuf::from))
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
        .and_then(|found| found.to_str().map(str::to_string))
        // Starting it then fails with an error that names it.
        .unwrap_or_else(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileExt, symlink};
    use std::process::Command;
    use std::time::Duration;

    use rustix::fs::{CWD, FileType};
    use tempfile::TempDir;

    use super::*;
    use crate::agent::record::{FORMAT_VERSION, VolumeState};
    use crate::names::{Generation, volume_id};

    const NO_MARGIN: FreeSpaceMargin = FreeSpaceMargin {
        percent: 0,
        bytes: 0,
    };

    /// A new agent's directory. It is removed when the test ends.
    struct TestAgent {
        files: VolumeFiles,
        instance: InstanceId,
        directory: TempDir,
    }

    impl TestAgent {
        fn new() -> Self {
            Self::inside(tempfile::tempdir().unwrap())
        }

        fn inside(directory: TempDir) -> Self {
            VolumeFiles::initialise(directory.path()).unwrap();
            let (mut files, instance) = VolumeFiles::open(directory.path()).unwrap();
            files.margin = NO_MARGIN;
            Self {
                files,
                instance,
                directory,
            }
        }

        fn record(&self, csi_name: &str, size_bytes: u64) -> VolumeRecord {
            VolumeRecord {
                format_version: FORMAT_VERSION,
                id: volume_id(self.instance, csi_name),
                csi_name: csi_name.to_string(),
                claim: None,
                size_bytes,
                growing_to: None,
                created_at: "2026-12-22T10:00:00Z".to_string(),
                last_generation: Generation(0),
                state: VolumeState::Detached,
                interrupted: None,
            }
        }

        fn created(&self, csi_name: &str, size_bytes: u64) -> VolumeRecord {
            let record = self.record(csi_name, size_bytes);
            self.files.create(&record).unwrap();
            record
        }

        fn volumes_directory(&self) -> PathBuf {
            self.directory.path().join("volumes")
        }

        fn volume_directory(&self, id: VolumeId) -> PathBuf {
            self.volumes_directory().join(id.to_string())
        }

        fn data_path(&self, id: VolumeId) -> PathBuf {
            self.volume_directory(id).join("data.img")
        }

        fn spare_path(&self) -> PathBuf {
            self.directory.path().join("spare")
        }

        fn assert_complete_spare(&self) {
            assert!(self.files.spare_is_present());
            assert_eq!(length(&self.spare_path()), MEBIBYTE);
            assert!(allocated_bytes(&self.spare_path()) >= MEBIBYTE);
            assert_eq!(mode(&self.spare_path()), 0o600);
        }

        /// What an agent that starts now would find.
        fn stored(&self) -> Vec<VolumeRecord> {
            let (files, _) = VolumeFiles::open(self.directory.path()).unwrap();
            let volumes = files.load_all().unwrap();
            volumes
                .into_iter()
                .map(|(id, record)| {
                    let record = record.unwrap();
                    assert_eq!(record.id, id);
                    record
                })
                .collect()
        }
    }

    fn entries(directory: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn allocated_bytes(path: &Path) -> u64 {
        fs::metadata(path).unwrap().blocks() * 512
    }

    /// The file system may use a few blocks more or less for its own list of the file's blocks.
    fn assert_same_allocation(path: &Path, expected_bytes: u64) {
        let found_bytes = allocated_bytes(path);
        assert!(
            found_bytes.abs_diff(expected_bytes) < MEBIBYTE,
            "{found_bytes} bytes are allocated, not {expected_bytes}"
        );
    }

    fn length(path: &Path) -> u64 {
        fs::metadata(path).unwrap().len()
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn open_writable(path: &Path) -> File {
        File::options().write(true).open(path).unwrap()
    }

    fn reserve_for_test(path: &Path, offset: u64, length: u64) {
        rustix::fs::fallocate(
            open_writable(path),
            FallocateFlags::KEEP_SIZE,
            offset,
            length,
        )
        .unwrap();
    }

    /// Reserves half of the range and then fails, as on a file system that fills up meanwhile.
    fn reserve_half(file: &File, offset: u64, length: u64) -> rustix::io::Result<()> {
        rustix::fs::fallocate(file, FallocateFlags::KEEP_SIZE, offset, length / 2)?;
        Err(Errno::NOSPC)
    }

    /// As on a full file system without any space for a file.
    fn reserve_nothing(_file: &File, _offset: u64, _length: u64) -> rustix::io::Result<()> {
        Err(Errno::NOSPC)
    }

    fn spare_beside(volume_directory: &Path) -> PathBuf {
        volume_directory.ancestors().nth(2).unwrap().join("spare")
    }

    /// Finds no space until a part of the spare file is given back.
    fn store_in_a_part_of_the_spare(directory: &Path, record: &VolumeRecord) -> io::Result<()> {
        if allocated_bytes(&spare_beside(directory)) >= MEBIBYTE {
            return Err(Errno::NOSPC.into());
        }
        record::store(directory, record)
    }

    fn failing_sync(_directory: &Path) -> io::Result<()> {
        Err(Errno::IO.into())
    }

    /// Fails, and also occupies the old name of the renamed directory, so that nothing can get it back.
    fn failing_sync_without_return(directory: &Path) -> io::Result<()> {
        for name in entries(directory) {
            let id = name.trim_start_matches(DELETING_PREFIX);
            for old_name in [format!("{CREATING_PREFIX}{id}"), id.to_string()] {
                if !directory.join(&old_name).exists() {
                    fs::create_dir_all(directory.join(old_name).join("obstacle"))?;
                }
            }
        }
        failing_sync(directory)
    }

    /// The environment variable with the path of an empty file system that a test may fill up. It needs at least
    /// 48 MiB, and with more than a few GiB the test takes long.
    const SMALL_FILE_SYSTEM: &str = "UGREEN_CSI_TEST_SMALL_FILE_SYSTEM";

    fn repeat_on_a_small_tmpfs(test_name: &str) {
        let mount_point = tempfile::tempdir().unwrap();
        let output = Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount", "sh", "-c"])
            .arg(r#"mount -t tmpfs -o size=48m tmpfs "$0" && exec "$@""#)
            .arg(mount_point.path())
            .arg(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", test_name])
            .env(SMALL_FILE_SYSTEM, mount_point.path())
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        // Without a test of this name, the program would succeed as well.
        assert!(
            output.status.success() && printed.contains("1 passed"),
            "{printed}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Takes every free block of a file system, as other data on the NAS volume can. Can be repeated.
    fn fill_up(other_data: &Path) {
        fs::create_dir_all(other_data).unwrap();
        let mut large_file = File::options()
            .append(true)
            .create(true)
            .open(other_data.join("large"))
            .unwrap();
        // ext4 frees some blocks only a moment after the call that did not need them any more. And the last block is
        // of no use to the large file when that would also need one for the list of its blocks.
        loop {
            while large_file.write_all(&[7; 4096]).is_ok() {}
            large_file.sync_all().unwrap();
            let small_file = other_data.join(entries(other_data).len().to_string());
            let one_more_block =
                fs::write(&small_file, "x").and_then(|()| File::open(&small_file)?.sync_all());
            if let Err(error) = one_more_block {
                assert_eq!(error.kind(), io::ErrorKind::StorageFull);
                fs::remove_file(&small_file).unwrap();
                break;
            }
        }
    }

    /// The record on disk of the volume whose data file this is.
    fn record_beside(data_file: &File) -> VolumeRecord {
        let link = format!("/proc/self/fd/{}", data_file.as_raw_fd());
        let data_path = fs::read_link(link).unwrap();
        let directory = data_path.parent().unwrap();
        let id = directory.file_name().unwrap().to_str().unwrap();
        record::load(directory, id.parse().unwrap()).unwrap()
    }

    /// One of the fields that `dumpe2fs` prints about a file system.
    fn file_system_field(data_path: &Path, name: &str) -> String {
        let output = Command::new(system_program("dumpe2fs"))
            .arg("-h")
            .arg(data_path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
            .unwrap_or_else(|| panic!("dumpe2fs does not print {name:?}"))
            .trim()
            .to_string()
    }

    #[test]
    fn margin_is_the_larger_of_5_percent_and_50_gibibytes() {
        let margin = FreeSpaceMargin::STANDARD;
        assert_eq!(margin.bytes_of(100 * GIBIBYTE), 50 * GIBIBYTE);
        assert_eq!(margin.bytes_of(1000 * GIBIBYTE), 50 * GIBIBYTE);
        assert_eq!(margin.bytes_of(4000 * GIBIBYTE), 200 * GIBIBYTE);
    }

    #[test]
    fn open_uses_the_standard_margin() {
        let directory = tempfile::tempdir().unwrap();
        VolumeFiles::initialise(directory.path()).unwrap();
        let (files, _) = VolumeFiles::open(directory.path()).unwrap();
        assert_eq!(files.margin.percent, 5);
        assert_eq!(files.margin.bytes, 50 * GIBIBYTE);
    }

    #[test]
    fn open_without_marker_fails() {
        let directory = tempfile::tempdir().unwrap();
        for root in [
            directory.path().to_path_buf(),
            directory.path().join("missing"),
        ] {
            let error = VolumeFiles::open(&root).unwrap_err();
            assert!(matches!(error, FilesError::MarkerMissing { .. }), "{error}");
        }
        assert_eq!(entries(directory.path()), Vec::<String>::new());
    }

    #[test]
    fn open_refuses_an_unusable_marker() {
        let directory = tempfile::tempdir().unwrap();
        VolumeFiles::initialise(directory.path()).unwrap();
        let marker_path = directory.path().join("marker.json");
        for damaged in ["", "{}", r#"{"format_version": 1, "instance_id": "x"}"#] {
            fs::write(&marker_path, damaged).unwrap();
            let error = VolumeFiles::open(directory.path()).unwrap_err();
            assert!(matches!(error, FilesError::MarkerDamaged { .. }), "{error}");
        }
        fs::write(&marker_path, r#"{"format_version": 2}"#).unwrap();
        assert!(matches!(
            VolumeFiles::open(directory.path()),
            Err(FilesError::MarkerUnsupported { found: 2, .. })
        ));
    }

    #[test]
    fn open_without_volumes_directory_fails() {
        let directory = tempfile::tempdir().unwrap();
        VolumeFiles::initialise(directory.path()).unwrap();
        fs::remove_dir(directory.path().join("volumes")).unwrap();
        VolumeFiles::open(directory.path()).unwrap_err();
    }

    #[test]
    fn initialise_creates_a_private_directory() {
        let parent = tempfile::tempdir().unwrap();
        let missing = parent.path().join("missing");
        // Docker creates a missing directory like this.
        let empty = parent.path().join("empty");
        fs::create_dir(&empty).unwrap();
        fs::set_permissions(&empty, Permissions::from_mode(0o755)).unwrap();

        for root in [missing, empty] {
            let instance = VolumeFiles::initialise(&root).unwrap();
            assert_eq!(entries(&root), ["marker.json", "volumes"]);
            assert_eq!(mode(&root), 0o700);
            assert_eq!(mode(&root.join("volumes")), 0o700);
            assert_eq!(mode(&root.join("marker.json")), 0o600);
            assert_eq!(VolumeFiles::open(&root).unwrap().1, instance);
        }
    }

    #[test]
    fn initialise_refuses_existing_marker() {
        let directory = tempfile::tempdir().unwrap();
        let instance = VolumeFiles::initialise(directory.path()).unwrap();
        let error = VolumeFiles::initialise(directory.path()).unwrap_err();
        assert!(matches!(error, FilesError::MarkerExists { .. }), "{error}");
        assert_eq!(VolumeFiles::open(directory.path()).unwrap().1, instance);

        // Also one that nobody can read: the volumes still belong to it.
        fs::write(directory.path().join("marker.json"), "").unwrap();
        let error = VolumeFiles::initialise(directory.path()).unwrap_err();
        assert!(matches!(error, FilesError::MarkerExists { .. }), "{error}");
    }

    #[test]
    fn initialise_refuses_a_directory_that_others_use() {
        let shared = tempfile::tempdir().unwrap();
        fs::set_permissions(shared.path(), Permissions::from_mode(0o755)).unwrap();
        fs::write(shared.path().join("somebody's file"), "").unwrap();
        let error = VolumeFiles::initialise(shared.path()).unwrap_err();
        assert!(
            matches!(error, FilesError::DirectoryInUse { .. }),
            "{error}"
        );
        assert_eq!(entries(shared.path()), ["somebody's file"]);
        assert_eq!(mode(shared.path()), 0o755);
    }

    #[test]
    fn directory_that_somebody_else_can_change_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        for (mode, is_accepted) in [
            (0o700, true),
            (0o755, true),
            (0o770, false),
            (0o702, false),
            (0o1777, false),
        ] {
            fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
            assert_eq!(require_own_directory(path).is_ok(), is_accepted, "{mode:o}");
        }
        let metadata = fs::metadata(path).unwrap();
        let owner = metadata.uid();
        require_owner(path, &metadata, owner).unwrap();
        let error = require_owner(path, &metadata, owner + 1).unwrap_err();
        let remedy = format!("chown {} {}", owner + 1, path.display());
        assert!(error.to_string().ends_with(&remedy), "{error}");
    }

    /// Even a small one: later nobody could tell that it is not the agent's.
    #[test]
    fn initialise_refuses_a_file_with_the_name_of_the_spare() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), Permissions::from_mode(0o700)).unwrap();
        fs::write(directory.path().join("agent.lock"), "").unwrap();
        let spare_path = directory.path().join("spare");
        fs::write(&spare_path, "somebody's data").unwrap();

        let error = VolumeFiles::initialise(directory.path()).unwrap_err();
        assert!(
            matches!(&error, FilesError::SpareNameTaken { path } if *path == spare_path),
            "{error}"
        );
        assert_eq!(
            entries(directory.path()),
            ["agent.lock", "spare", "volumes"]
        );
        assert_eq!(fs::read(&spare_path).unwrap(), b"somebody's data");

        fs::remove_file(&spare_path).unwrap();
        VolumeFiles::initialise(directory.path()).unwrap();
    }

    #[test]
    fn initialise_refuses_volumes_that_lost_their_marker() {
        let agent = TestAgent::new();
        agent.created("pvc-1", 16 * MEBIBYTE);
        let root = agent.directory.path();
        fs::remove_file(root.join("marker.json")).unwrap();
        fs::write(root.join("agent.lock"), "").unwrap();
        let error = VolumeFiles::initialise(root).unwrap_err();
        assert!(
            matches!(&error, FilesError::DirectoryInUse { path } if *path == root.join("volumes")),
            "{error}"
        );
    }

    #[test]
    fn initialise_can_be_repeated_after_an_interruption() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), Permissions::from_mode(0o700)).unwrap();
        fs::write(directory.path().join("agent.lock"), "").unwrap();
        fs::create_dir(directory.path().join("volumes")).unwrap();
        fs::write(directory.path().join("marker.json.new"), "{").unwrap();
        VolumeFiles::initialise(directory.path()).unwrap();
        VolumeFiles::open(directory.path()).unwrap();
    }

    /// Otherwise the agent would take an unfinished directory for its own.
    #[test]
    fn marker_is_written_after_everything_else() {
        let root = tempfile::tempdir().unwrap();
        let marker_path = root.path().join("marker.json");
        let error = VolumeFiles::initialise_with(root.path(), || {
            assert!(!marker_path.exists());
            write_file(&root.path().join("missing"), "file", b"")
        })
        .unwrap_err();
        assert!(matches!(error, FilesError::System { .. }), "{error}");
        assert!(!marker_path.exists());

        // `agent init` holds the lock all the time.
        fs::write(root.path().join("agent.lock"), "").unwrap();
        VolumeFiles::initialise_with(root.path(), || write_file(root.path(), "file", b"content"))
            .unwrap();
        assert_eq!(fs::read(root.path().join("file")).unwrap(), b"content");
        VolumeFiles::open(root.path()).unwrap();
    }

    #[test]
    fn created_volume_is_ext4_with_4096_byte_blocks() {
        let agent = TestAgent::new();
        for size in [16 * MEBIBYTE, 100 * MEBIBYTE, GIBIBYTE] {
            let record = agent.created(&format!("pvc-{size}"), size);
            let data_path = agent.files.verify(&record).unwrap();
            assert_eq!(data_path, agent.data_path(record.id));
            for (name, expected) in [
                ("Block size", "4096".to_string()),
                ("Block count", (size / 4096).to_string()),
                ("Filesystem UUID", record.id.to_string()),
                ("Filesystem state", "clean".to_string()),
            ] {
                assert_eq!(file_system_field(&data_path, name), expected, "{size}");
            }
            let features = file_system_field(&data_path, "Filesystem features");
            for feature in ["has_journal", "extent"] {
                assert!(features.contains(feature), "{features}");
            }
        }
        assert_eq!(agent.stored().len(), 3);
    }

    #[test]
    fn created_volume_is_private_and_recorded() {
        let agent = TestAgent::new();
        let record = agent.created("pvc-1", 16 * MEBIBYTE);
        let volume_directory = agent.volume_directory(record.id);
        assert_eq!(mode(&volume_directory), 0o700);
        assert_eq!(entries(&volume_directory), ["data.img", "volume.json"]);
        for name in ["data.img", "volume.json"] {
            assert_eq!(mode(&volume_directory.join(name)), 0o600, "{name}");
        }
        assert_eq!(entries(&agent.volumes_directory()), [record.id.to_string()]);
        assert_eq!(agent.stored(), [record]);
    }

    /// On ext4, formatting keeps the reservation. On tmpfs, `mkfs.ext4` gives a part of it back.
    #[test]
    fn created_volume_keeps_full_reservation() {
        let shared_memory = tempfile::tempdir_in("/dev/shm").unwrap();
        for agent in [TestAgent::new(), TestAgent::inside(shared_memory)] {
            for size in [16 * MEBIBYTE, 100 * MEBIBYTE] {
                let record = agent.created(&format!("pvc-{size}"), size);
                let data_path = agent.data_path(record.id);
                assert_eq!(length(&data_path), size);
                let allocated = allocated_bytes(&data_path);
                assert!(allocated >= size, "{allocated} of {size} bytes");
            }
        }
    }

    #[tokio::test]
    async fn create_works_on_a_blocking_thread() {
        let agent = TestAgent::new();
        let (agent, record) = tokio::task::spawn_blocking(move || {
            let record = agent.created("pvc-1", 16 * MEBIBYTE);
            (agent, record)
        })
        .await
        .unwrap();
        assert_eq!(agent.stored(), [record]);
    }

    #[test]
    fn create_refuses_an_existing_volume() {
        let agent = TestAgent::new();
        let record = agent.created("pvc-1", 16 * MEBIBYTE);
        fs::write(agent.data_path(record.id), "data").unwrap();
        // Even a volume whose record is lost.
        fs::remove_file(agent.volume_directory(record.id).join("volume.json")).unwrap();
        let error = agent.files.create(&record).unwrap_err();
        assert!(matches!(error, FilesError::VolumeExists(id) if id == record.id));
        assert_eq!(fs::read(agent.data_path(record.id)).unwrap(), b"data");
    }

    #[test]
    fn create_refuses_a_size_that_is_not_rounded() {
        let agent = TestAgent::new();
        for size in [0, 8 * MEBIBYTE, 16 * MEBIBYTE + 4096, u64::MAX] {
            let error = agent
                .files
                .create(&agent.record("pvc-1", size))
                .unwrap_err();
            assert!(matches!(error, FilesError::InvalidSize(found) if found == size));
        }
        assert_eq!(entries(&agent.volumes_directory()), Vec::<String>::new());
    }

    /// Every state on disk in which `create` can be interrupted, built by hand in the order of its steps.
    #[test]
    fn interrupted_creation_leaves_no_volume() {
        let agent = TestAgent::new();
        let record = agent.record("pvc-1", 16 * MEBIBYTE);
        let temporary = agent
            .volumes_directory()
            .join(format!(".creating-{}", record.id));
        let data_path = temporary.join("data.img");
        let nothing = || {};
        let create_file = || {
            File::create(&data_path).unwrap();
        };
        let reserve = || {
            create_file();
            reserve_for_test(&data_path, 0, 8 * MEBIBYTE);
        };
        let finish_file = || {
            create_file();
            open_writable(&data_path).set_len(16 * MEBIBYTE).unwrap();
            format(&data_path, record.id).unwrap();
        };
        let begin_record = || {
            finish_file();
            fs::write(temporary.join("volume.json.new"), "{").unwrap();
        };
        let finish_record = || {
            finish_file();
            record::store(&temporary, &record).unwrap();
        };
        let interruptions: [&dyn Fn(); 6] = [
            &nothing,
            &create_file,
            &reserve,
            &finish_file,
            &begin_record,
            &finish_record,
        ];
        for (step, interrupt) in interruptions.iter().enumerate() {
            // The agent starts again.
            fs::create_dir(&temporary).unwrap();
            interrupt();
            assert_eq!(agent.stored(), [], "step {step}");
            agent.files.remove_unfinished().unwrap();
            assert_eq!(entries(&agent.volumes_directory()), Vec::<String>::new());

            // The agent carries on, and Kubernetes repeats the request.
            fs::create_dir(&temporary).unwrap();
            interrupt();
            agent.files.create(&record).unwrap();
            assert_eq!(
                entries(&agent.volumes_directory()),
                [record.id.to_string()],
                "step {step}"
            );
            agent.files.verify(&record).unwrap();
            agent.files.delete(record.id).unwrap();
        }
    }

    #[test]
    fn create_refuses_when_margin_would_be_violated() {
        let mut agent = TestAgent::new();
        agent.files.margin.bytes = u64::MAX;
        let error = agent
            .files
            .create(&agent.record("pvc-1", 16 * MEBIBYTE))
            .unwrap_err();
        assert!(
            matches!(
                error,
                FilesError::NoSpace {
                    needed_bytes: 16_777_216,
                    available_bytes: 0
                }
            ),
            "{error}"
        );
        assert_eq!(entries(&agent.volumes_directory()), Vec::<String>::new());
    }

    #[test]
    fn margin_is_taken_from_the_free_space() {
        let mut agent = TestAgent::new();
        let free = agent.files.space().unwrap().available_bytes;
        assert!(free > 0);
        agent.files.margin.percent = 100;
        assert_eq!(agent.files.space().unwrap().available_bytes, 0);
    }

    /// Otherwise two volumes that are created at the same time could both take the last free space.
    #[test]
    fn space_is_checked_and_reserved_by_one_call_at_a_time() {
        let agent = TestAgent::new();
        let mut growing = agent.created("pvc-1", 16 * MEBIBYTE);
        let created = agent.record("pvc-2", 16 * MEBIBYTE);
        let before = agent.stored();
        let entries_before = entries(&agent.volumes_directory());

        let space = agent.files.lock_space();
        std::thread::scope(|scope| {
            let creation = scope.spawn(|| agent.files.create(&created));
            let growth = scope.spawn(|| agent.files.grow(&mut growing, 32 * MEBIBYTE));
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(agent.stored(), before);
            assert_eq!(entries(&agent.volumes_directory()), entries_before);

            drop(space);
            creation.join().unwrap().unwrap();
            growth.join().unwrap().unwrap();
        });
        assert_eq!(agent.stored().len(), 2);
    }

    /// The failures are injected: neither a full file system nor one without `fallocate` is at hand without
    /// root.
    #[test]
    fn failed_creation_leaves_nothing_behind() {
        let mut agent = TestAgent::new();
        let record = agent.record("pvc-1", 16 * MEBIBYTE);

        agent.files.reserve = reserve_half;
        let error = agent.files.create(&record).unwrap_err();
        assert!(matches!(error, FilesError::NoSpace { .. }), "{error}");
        assert_eq!(entries(&agent.volumes_directory()), Vec::<String>::new());

        agent.files.reserve = |_, _, _| Err(Errno::OPNOTSUPP);
        let error = agent.files.create(&record).unwrap_err();
        assert!(
            matches!(error, FilesError::ReservationUnsupported { .. }),
            "{error}"
        );
        assert_eq!(entries(&agent.volumes_directory()), Vec::<String>::new());
    }

    /// The sync that fails is the last step, when the volume already has its final name.
    #[test]
    fn creation_that_cannot_be_synced_leaves_no_volume() {
        let mut agent = TestAgent::new();
        let record = agent.record("pvc-1", 16 * MEBIBYTE);
        let working_sync = agent.files.sync_directory;

        agent.files.sync_directory = failing_sync;
        let error = agent.files.create(&record).unwrap_err();
        assert!(matches!(error, FilesError::System { .. }), "{error}");
        assert_eq!(agent.stored(), []);
        assert_eq!(entries(&agent.volumes_directory()), Vec::<String>::new());

        agent.files.sync_directory = working_sync;
        agent.files.create(&record).unwrap();
        assert_eq!(agent.stored(), [record]);
    }

    /// On ext4, a failed sync usually means that no change is possible any more, not even back.
    #[test]
    fn change_that_can_neither_be_synced_nor_undone_has_its_own_error() {
        let mut agent = TestAgent::new();
        let record = agent.record("pvc-1", 16 * MEBIBYTE);
        let id = record.id;
        let working_sync = agent.files.sync_directory;

        agent.files.sync_directory = failing_sync_without_return;
        let error = agent.files.create(&record).unwrap_err();
        assert!(matches!(error, FilesError::StateUnknown { .. }), "{error}");
        assert_eq!(agent.stored(), [record]);

        let error = agent.files.delete(id).unwrap_err();
        assert!(matches!(error, FilesError::StateUnknown { .. }), "{error}");

        agent.files.sync_directory = working_sync;
        agent.files.delete(id).unwrap();
        assert_eq!(agent.stored(), []);
    }

    /// The error is injected: no full file system is at hand without root.
    #[test]
    fn full_nas_volume_has_its_own_error_for_records() {
        let directory = Path::new("/volume1/example");
        for full in [Errno::NOSPC, Errno::DQUOT] {
            let error = store_error(directory)(full.into());
            assert!(
                matches!(&error, FilesError::NoSpaceForRecord { path } if path == directory),
                "{error}"
            );
        }
        let error = store_error(directory)(Errno::IO.into());
        assert!(matches!(error, FilesError::System { .. }), "{error}");
    }

    /// The lack of space is injected, see [`store_in_a_part_of_the_spare`].
    #[test]
    fn store_uses_the_spare_when_the_volume_is_full() {
        let mut agent = TestAgent::new();
        let mut record = agent.created("pvc-1", 16 * MEBIBYTE);
        agent.assert_complete_spare();

        agent.files.store_record = store_in_a_part_of_the_spare;
        // Each change needs the spare again.
        for generation in 1..=3 {
            record.last_generation = Generation(generation);
            agent.files.store(&record).unwrap();
            agent.assert_complete_spare();
            assert_eq!(agent.stored(), [record.clone()]);
        }
    }

    /// The new name can need another block in the directory of all volumes. nix/tests/failures-full-disk.nix shows it
    /// on ext4.
    #[test]
    fn delete_uses_the_spare_when_the_volume_is_full() {
        let mut agent = TestAgent::new();
        let record = agent.created("pvc-1", 16 * MEBIBYTE);
        agent.files.rename = |old_path, new_path| {
            if allocated_bytes(&spare_beside(old_path)) >= MEBIBYTE {
                return Err(Errno::NOSPC.into());
            }
            fs::rename(old_path, new_path)
        };
        agent.files.delete(record.id).unwrap();
        assert_eq!(agent.stored(), []);
        assert_eq!(entries(&agent.files.volumes_directory), [""; 0]);
        agent.assert_complete_spare();
    }

    /// All space that is given back is lost at once, as if another program kept writing.
    #[test]
    fn spare_lasts_for_several_changes_when_other_data_takes_its_space() {
        const CHANGES: u64 = 16;
        let mut agent = TestAgent::new();
        let mut record = agent.created("pvc-1", 16 * MEBIBYTE);
        agent.files.reserve = reserve_nothing;
        // The generations count the changes. Each one finds only the space that is given back for it.
        agent.files.store_record = |directory, record| {
            let taken_before = (record.last_generation.0 - 1) * MEBIBYTE / CHANGES;
            if allocated_bytes(&spare_beside(directory)) + taken_before >= MEBIBYTE {
                return Err(Errno::NOSPC.into());
            }
            record::store(directory, record)
        };
        for generation in 1..=CHANGES {
            record.last_generation = Generation(generation);
            agent.files.store(&record).unwrap();
            // The owner is warned while there is still time to free space.
            let changes_left = CHANGES - generation;
            assert_eq!(
                agent.files.spare_is_present(),
                changes_left >= 12,
                "{changes_left}"
            );
        }

        let changed = VolumeRecord {
            last_generation: Generation(CHANGES + 1),
            ..record.clone()
        };
        let error = agent.files.store(&changed).unwrap_err();
        assert!(
            matches!(error, FilesError::NoSpaceForRecord { .. }),
            "{error}"
        );
        assert_eq!(agent.stored(), [record]);
    }

    /// Otherwise one of them could fill up the spare again before another one has used the space.
    #[test]
    fn volumes_that_need_the_spare_at_once_wait_for_each_other() {
        let mut agent = TestAgent::new();
        let records =
            ["pvc-1", "pvc-2", "pvc-3"].map(|csi_name| agent.created(csi_name, 16 * MEBIBYTE));
        agent.files.store_record = store_in_a_part_of_the_spare;
        std::thread::scope(|scope| {
            for record in &records {
                scope.spawn(|| {
                    for _ in 0..50 {
                        agent.files.store(record).unwrap();
                    }
                });
            }
        });
        agent.assert_complete_spare();
    }

    #[test]
    fn spare_is_created_again_when_there_is_room() {
        let mut agent = TestAgent::new();
        let mut record = agent.created("pvc-1", 16 * MEBIBYTE);
        let spare_path = agent.spare_path();
        let leftover = agent
            .volumes_directory()
            .join(format!(".creating-{}", record.id));
        let remove = || fs::remove_file(&spare_path).unwrap();
        let shorten = |bytes| open_writable(&spare_path).set_len(bytes).unwrap();
        let halve = || shorten(MEBIBYTE / 2);
        // As on ext4, where a full file system can cost a few blocks.
        let trim = || shorten(MEBIBYTE - 3 * 4096);
        // It has the right size, but nothing is reserved.
        let empty = || {
            shorten(0);
            shorten(MEBIBYTE);
        };
        let losses: [(&dyn Fn(), bool); 4] = [
            (&remove, false),
            (&halve, false),
            (&trim, true),
            (&empty, false),
        ];

        for (lose, still_present) in losses {
            lose();
            assert_eq!(agent.files.spare_is_present(), still_present);
            VolumeFiles::open(agent.directory.path()).unwrap();
            agent.assert_complete_spare();

            lose();
            agent.files.store(&record).unwrap();
            agent.assert_complete_spare();

            lose();
            record.growing_to = Some(32 * MEBIBYTE);
            agent.files.finish_or_undo_growth(&mut record).unwrap();
            assert_eq!(record.size_bytes, 16 * MEBIBYTE);
            agent.assert_complete_spare();

            lose();
            agent.files.delete(record.id).unwrap();
            agent.assert_complete_spare();
            agent.files.create(&record).unwrap();

            lose();
            fs::create_dir(&leftover).unwrap();
            agent.files.remove_unfinished().unwrap();
            agent.assert_complete_spare();

            // Also when something is left that cannot be removed like a directory.
            lose();
            fs::write(&leftover, "").unwrap();
            agent.files.remove_unfinished().unwrap_err();
            agent.assert_complete_spare();
            fs::remove_file(&leftover).unwrap();

            lose();
            agent.files.restore_spare().unwrap();
            agent.assert_complete_spare();
        }

        // Without room, the operations succeed all the same.
        remove();
        agent.files.reserve = reserve_nothing;
        agent.files.store(&record).unwrap();
        agent.files.delete(record.id).unwrap();
        assert!(!agent.files.spare_is_present());
    }

    /// The lack of space is injected, both for the record and for the spare.
    #[test]
    fn store_without_spare_and_space_reports_it_and_keeps_the_old_record() {
        let mut agent = TestAgent::new();
        let old_record = agent.created("pvc-1", 16 * MEBIBYTE);
        let new_record = VolumeRecord {
            state: VolumeState::Deleting,
            ..old_record.clone()
        };
        let volume_directory = agent.volume_directory(old_record.id);
        let working_reserve = agent.files.reserve;
        let working_store = agent.files.store_record;

        fs::remove_file(agent.spare_path()).unwrap();
        agent.files.reserve = reserve_nothing;
        agent.files.store_record = |_, _| Err(Errno::NOSPC.into());
        // Also when it is repeated.
        for _ in 0..2 {
            let error = agent.files.store(&new_record).unwrap_err();
            assert!(
                matches!(&error, FilesError::NoSpaceForRecord { path } if *path == volume_directory),
                "{error}"
            );
            assert!(!agent.files.spare_is_present());
            assert_eq!(
                record::load(&volume_directory, old_record.id).unwrap(),
                old_record
            );
        }

        agent.files.reserve = working_reserve;
        agent.files.store_record = working_store;
        agent.files.store(&new_record).unwrap();
        agent.assert_complete_spare();
        assert_eq!(agent.stored(), [new_record]);
    }

    /// Giving the spare back helps against nothing else.
    #[test]
    fn store_keeps_the_spare_when_something_else_fails() {
        let mut agent = TestAgent::new();
        let record = agent.created("pvc-1", 16 * MEBIBYTE);
        agent.files.store_record = |directory, _| {
            assert!(allocated_bytes(&spare_beside(directory)) >= MEBIBYTE);
            Err(Errno::IO.into())
        };
        let error = agent.files.store(&record).unwrap_err();
        assert!(matches!(error, FilesError::System { .. }), "{error}");
        agent.assert_complete_spare();
    }

    /// The lack of space is injected. In the second case, half of the spare is really reserved before.
    #[test]
    fn open_works_without_room_for_the_spare() {
        for (reserve, reserved_bytes) in [
            (reserve_nothing as ReserveSpace, 0),
            // Less than planned is better than nothing. ext4 leaves such a part, too.
            (reserve_half, MEBIBYTE / 2),
        ] {
            let mut agent = TestAgent::new();
            let record = agent.created("pvc-1", 16 * MEBIBYTE);
            fs::remove_file(agent.spare_path()).unwrap();

            let (files, instance) =
                VolumeFiles::open_with(agent.directory.path(), reserve).unwrap();

            assert_eq!(instance, agent.instance);
            assert!(!files.spare_is_present());
            assert!(allocated_bytes(&agent.spare_path()) >= reserved_bytes);
            files.verify(&record).unwrap();
            assert_eq!(files.load_all().unwrap().len(), 1);

            // Later there is room.
            agent.files = files;
            agent.files.reserve = reserve_space;
            agent.files.store(&record).unwrap();
            agent.assert_complete_spare();
        }
    }

    /// The agent works, leaves alone what has the name of its spare file, and says so.
    fn assert_left_alone(obstruct: fn(&Path)) {
        let mut agent = TestAgent::new();
        let record = agent.created("pvc-1", 16 * MEBIBYTE);
        let root = agent.directory.path().to_path_buf();
        let spare_path = agent.spare_path();
        let working_store = agent.files.store_record;
        fs::remove_file(&spare_path).unwrap();
        obstruct(&spare_path);
        let obstacle = fs::symlink_metadata(&spare_path).unwrap();
        // Of all files, also of one behind a link.
        let contents = || -> Vec<_> {
            entries(&root)
                .into_iter()
                .map(|name| root.join(name))
                .map(|path| (path.is_file().then(|| fs::read(&path).unwrap()), path))
                .collect()
        };
        let contents_before = contents();

        let (files, _) = VolumeFiles::open(&root).unwrap();
        assert!(!files.spare_is_present());
        assert_eq!(files.load_all().unwrap().len(), 1);
        files.store(&record).unwrap();
        assert!(!files.spare_is_present());
        let error = files.restore_spare().unwrap_err();
        assert!(
            matches!(&error, FilesError::SpareNameTaken { path } if *path == spare_path),
            "{error}"
        );
        agent.files.store_record = |_, _| Err(Errno::NOSPC.into());
        let error = agent.files.store(&record).unwrap_err();
        assert!(
            matches!(error, FilesError::NoSpaceForRecord { .. }),
            "{error}"
        );

        let found = fs::symlink_metadata(&spare_path).unwrap();
        assert_eq!(found.ino(), obstacle.ino());
        assert_eq!(found.len(), obstacle.len());
        assert_eq!(found.blocks(), obstacle.blocks());
        // Without printing them.
        assert!(contents() == contents_before);

        // The owner moves it away.
        fs::rename(&spare_path, root.join("moved")).unwrap();
        agent.files.store_record = working_store;
        agent.files.store(&record).unwrap();
        agent.assert_complete_spare();
    }

    #[test]
    fn spare_that_is_a_link_is_not_followed() {
        // The file behind it would do.
        assert_left_alone(|spare_path| {
            let elsewhere = spare_path.with_file_name("elsewhere");
            fs::write(&elsewhere, vec![7; 1 << 20]).unwrap();
            symlink(&elsewhere, spare_path).unwrap();
        });
        assert_left_alone(|spare_path| {
            symlink(spare_path.with_file_name("missing"), spare_path).unwrap();
        });
    }

    /// Somebody else's data would be padded, or cut off when the NAS volume is full.
    #[test]
    fn spare_that_is_not_the_agents_file_is_left_alone() {
        assert_left_alone(|spare_path| {
            fs::write(spare_path, vec![7; (1 << 20) + 1]).unwrap();
        });
        // Under its other name, the file is still in use.
        assert_left_alone(|spare_path| {
            let other_name = spare_path.with_file_name("other name");
            fs::write(&other_name, vec![7; 1 << 20]).unwrap();
            fs::hard_link(&other_name, spare_path).unwrap();
        });
        assert_left_alone(|spare_path| fs::create_dir(spare_path).unwrap());
        assert_left_alone(|spare_path| {
            rustix::fs::mknodat(CWD, spare_path, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0)
                .unwrap();
        });
    }

    /// The failures are injected.
    #[test]
    fn restore_spare_names_the_reason() {
        let mut agent = TestAgent::new();
        let spare_path = agent.spare_path();
        fs::remove_file(&spare_path).unwrap();

        agent.files.reserve = reserve_nothing;
        let error = agent.files.restore_spare().unwrap_err();
        assert!(matches!(error, FilesError::NoSpace { .. }), "{error}");

        agent.files.reserve = |_, _, _| Err(Errno::OPNOTSUPP);
        let error = agent.files.restore_spare().unwrap_err();
        assert!(
            matches!(&error, FilesError::ReservationUnsupported { path } if *path == spare_path),
            "{error}"
        );

        agent.files.reserve = |_, _, _| Err(Errno::IO);
        let error = agent.files.restore_spare().unwrap_err();
        assert!(
            matches!(&error, FilesError::System { path, .. } if *path == spare_path),
            "{error}"
        );

        assert!(!agent.files.spare_is_present());
        agent.files.reserve = reserve_space;
        agent.files.restore_spare().unwrap();
        agent.assert_complete_spare();
    }

    /// Nothing is injected here. Without [`SMALL_FILE_SYSTEM`], this test starts itself again with a small tmpfs
    /// in a user namespace of its own, which needs no root. To try it on ext4, mount one in a virtual machine.
    #[test]
    #[ignore = "needs unprivileged user namespaces, which not every system allows"]
    fn changes_of_state_survive_a_really_full_file_system() {
        let Some(file_system) = std::env::var_os(SMALL_FILE_SYSTEM) else {
            return repeat_on_a_small_tmpfs(
                "agent::files::tests::changes_of_state_survive_a_really_full_file_system",
            );
        };
        let agent = TestAgent::inside(tempfile::tempdir_in(&file_system).unwrap());
        let other_data = Path::new(&file_system).join("other data");
        let mut records = ["pvc-1", "pvc-2"].map(|csi_name| agent.created(csi_name, 16 * MEBIBYTE));
        agent.assert_complete_spare();
        fill_up(&other_data);

        for generation in 1..=100 {
            for record in &mut records {
                record.last_generation = Generation(generation);
                agent.files.store(record).unwrap();
                assert!(agent.files.spare_is_present(), "generation {generation}");
                // Other data takes whatever is left.
                fill_up(&other_data);
            }
        }
        for record in &records {
            let directory = agent.volume_directory(record.id);
            assert_eq!(record::load(&directory, record.id).unwrap(), *record);
        }

        // Somebody has taken the space of the spare file as well.
        fs::remove_file(agent.spare_path()).unwrap();
        fill_up(&other_data);
        let (files, _) = VolumeFiles::open(agent.directory.path()).unwrap();
        assert!(!files.spare_is_present());
        assert_eq!(files.load_all().unwrap().len(), 2);
        let changed = VolumeRecord {
            state: VolumeState::Deleting,
            ..records[0].clone()
        };
        let error = files.store(&changed).unwrap_err();
        assert!(
            matches!(error, FilesError::NoSpaceForRecord { .. }),
            "{error}"
        );
        let directory = agent.volume_directory(changed.id);
        assert_eq!(record::load(&directory, changed.id).unwrap(), records[0]);

        // Deleting a volume makes room.
        files.delete(changed.id).unwrap();
        agent.assert_complete_spare();
        fs::remove_dir_all(&other_data).unwrap();
    }

    #[test]
    fn failed_format_is_reported() {
        let directory = tempfile::tempdir().unwrap();
        let too_small = directory.path().join("data.img");
        fs::write(&too_small, "x").unwrap();
        let error = format(&too_small, VolumeId(Uuid::nil())).unwrap_err();
        let FilesError::Format { message, .. } = error else {
            panic!("expected a failed format, got {error}");
        };
        assert!(!message.is_empty());
    }

    #[test]
    fn damaged_volume_does_not_hide_the_others() {
        let agent = TestAgent::new();
        let healthy = agent.created("pvc-1", 16 * MEBIBYTE);
        let damaged = agent.created("pvc-2", 16 * MEBIBYTE);
        fs::write(agent.volume_directory(damaged.id).join("volume.json"), "").unwrap();
        // Not a volume: nothing that this agent has written.
        fs::create_dir(agent.volumes_directory().join("lost+found")).unwrap();

        let mut volumes = agent.files.load_all().unwrap();
        assert_eq!(volumes.len(), 2);
        volumes.sort_by_key(|(id, _)| *id != healthy.id);
        assert_eq!(volumes[0].1.as_ref().unwrap(), &healthy);
        assert_eq!(volumes[1].0, damaged.id);
        assert!(matches!(volumes[1].1, Err(RecordError::Damaged(_))));
    }

    #[test]
    fn verify_refuses_missing_short_and_symlinked_file() {
        let agent = TestAgent::new();
        let record = agent.created("pvc-1", 16 * MEBIBYTE);
        let data_path = agent.data_path(record.id);
        let problem = || {
            let error = agent.files.verify(&record).unwrap_err();
            let FilesError::DataFile { path, problem } = error else {
                panic!("expected a problem with the data file, got {error}");
            };
            assert_eq!(path, data_path);
            problem
        };

        for found_bytes in [16 * MEBIBYTE - 1, 0, 17 * MEBIBYTE] {
            open_writable(&data_path).set_len(found_bytes).unwrap();
            assert_eq!(
                problem(),
                DataFileProblem::WrongSize {
                    recorded_bytes: 16 * MEBIBYTE,
                    found_bytes
                }
            );
        }

        // The file behind the link would be right.
        let elsewhere = agent.directory.path().join("elsewhere.img");
        open_writable(&data_path)
            .set_len(record.size_bytes)
            .unwrap();
        fs::rename(&data_path, &elsewhere).unwrap();
        assert_eq!(problem(), DataFileProblem::Missing);
        assert!(!data_path.exists());
        symlink(&elsewhere, &data_path).unwrap();
        assert_eq!(problem(), DataFileProblem::NotRegular);

        fs::remove_file(&data_path).unwrap();
        fs::create_dir(&data_path).unwrap();
        assert_eq!(problem(), DataFileProblem::NotRegular);

        // Opening it must not wait until somebody reads from it.
        fs::remove_dir(&data_path).unwrap();
        let owner_only = Mode::RUSR | Mode::WUSR;
        rustix::fs::mknodat(CWD, &data_path, FileType::Fifo, owner_only, 0).unwrap();
        assert_eq!(problem(), DataFileProblem::NotRegular);
    }

    /// The owner has moved a volume to another place and left a link.
    #[test]
    fn volume_behind_a_link_is_refused_and_kept() {
        let agent = TestAgent::new();
        let mut record = agent.created("pvc-1", 16 * MEBIBYTE);
        let unchanged = record.clone();
        let volume_directory = agent.volume_directory(record.id);
        let elsewhere = agent.directory.path().join("elsewhere");
        fs::rename(&volume_directory, &elsewhere).unwrap();
        symlink(&elsewhere, &volume_directory).unwrap();

        let mut half_grown = VolumeRecord {
            growing_to: Some(32 * MEBIBYTE),
            ..record.clone()
        };
        for (call, result) in [
            ("verify", agent.files.verify(&record).map(drop)),
            ("grow", agent.files.grow(&mut record, 32 * MEBIBYTE)),
            (
                "finish_or_undo_growth",
                agent.files.finish_or_undo_growth(&mut half_grown),
            ),
            (
                "restore_reservation",
                agent.files.restore_reservation(record.id),
            ),
            ("check_deletable", agent.files.check_deletable(record.id)),
            ("delete", agent.files.delete(record.id)),
            (
                "accept_write_loss",
                agent.files.accept_write_loss(record.id),
            ),
        ] {
            assert!(
                matches!(
                    result,
                    Err(FilesError::DataFile {
                        problem: DataFileProblem::DirectoryNotReal,
                        ..
                    })
                ),
                "{call}: {result:?}"
            );
        }
        assert_eq!(length(&elsewhere.join("data.img")), 16 * MEBIBYTE);

        // The owner moves it back.
        fs::remove_file(&volume_directory).unwrap();
        fs::rename(&elsewhere, &volume_directory).unwrap();
        agent.files.verify(&record).unwrap();
        assert_eq!(agent.stored(), [unchanged]);
    }

    #[test]
    fn growth_reserves_the_added_space_and_keeps_the_data() {
        let agent = TestAgent::new();
        let mut record = agent.created("pvc-1", 16 * MEBIBYTE);
        let data_path = agent.data_path(record.id);
        let old_content = fs::read(&data_path).unwrap();

        agent.files.grow(&mut record, 40 * MEBIBYTE - 5).unwrap();

        assert_eq!(record.size_bytes, 40 * MEBIBYTE);
        assert_eq!(record.growing_to, None);
        assert_eq!(agent.stored(), [record.clone()]);
        agent.files.verify(&record).unwrap();
        assert!(allocated_bytes(&data_path) >= 40 * MEBIBYTE);
        let new_content = fs::read(&data_path).unwrap();
        let (kept, added) = new_content.split_at(old_content.len());
        assert!(kept == old_content);
        assert!(added.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn growth_refuses_to_shrink() {
        let agent = TestAgent::new();
        let mut record = agent.created("pvc-1", 32 * MEBIBYTE);
        let unchanged = record.clone();
        let error = agent.files.grow(&mut record, 31 * MEBIBYTE).unwrap_err();
        assert!(matches!(error, FilesError::Shrinking { .. }), "{error}");
        agent.files.grow(&mut record, 32 * MEBIBYTE).unwrap();
        assert_eq!(record, unchanged);
        assert_eq!(agent.stored(), [unchanged]);
    }

    /// Setting the size would turn a damaged volume into one that looks healthy.
    #[test]
    fn growth_refuses_a_file_that_does_not_match_its_record() {
        let agent = TestAgent::new();
        let mut record = agent.created("pvc-1", 16 * MEBIBYTE);
        let unchanged = record.clone();
        let data_path = agent.data_path(record.id);
        open_writable(&data_path).set_len(4 * MEBIBYTE).unwrap();
        let error = agent.files.grow(&mut record, 32 * MEBIBYTE).unwrap_err();
        assert!(matches!(error, FilesError::DataFile { .. }), "{error}");
        assert_eq!(length(&data_path), 4 * MEBIBYTE);
        assert_eq!(agent.stored(), [unchanged]);
    }

    #[test]
    fn growth_refuses_when_margin_would_be_violated() {
        let mut agent = TestAgent::new();
        let mut record = agent.created("pvc-1", 16 * MEBIBYTE);
        let unchanged = record.clone();
        agent.files.margin.bytes = u64::MAX;
        let error = agent.files.grow(&mut record, 32 * MEBIBYTE).unwrap_err();
        assert!(matches!(error, FilesError::NoSpace { .. }), "{error}");
        assert_eq!(record, unchanged);
        assert_eq!(agent.stored(), [unchanged]);
    }

    /// The failure is injected: half of the added space is really reserved, then there is "no space".
    #[test]
    fn growth_without_space_restores_old_size_and_blocks() {
        let shared_memory = tempfile::tempdir_in("/dev/shm").unwrap();
        for mut agent in [TestAgent::new(), TestAgent::inside(shared_memory)] {
            let mut record = agent.created("pvc-1", 16 * MEBIBYTE);
            let unchanged = record.clone();
            let data_path = agent.data_path(record.id);
            let old_content = fs::read(&data_path).unwrap();
            let old_allocation = allocated_bytes(&data_path);

            agent.files.reserve = |file, offset, length| {
                // After a crash in this moment, the record has to tell what was going on.
                assert_eq!(record_beside(file).growing_to, Some(64 * MEBIBYTE));
                let result = reserve_half(file, offset, length);
                assert!(file.metadata().unwrap().blocks() * 512 >= offset + length / 2);
                result
            };
            let error = agent.files.grow(&mut record, 64 * MEBIBYTE).unwrap_err();

            assert!(matches!(error, FilesError::NoSpace { .. }), "{error}");
            assert_eq!(record, unchanged);
            assert_eq!(agent.stored(), [unchanged]);
            assert_eq!(length(&data_path), 16 * MEBIBYTE);
            assert_same_allocation(&data_path, old_allocation);
            assert!(fs::read(&data_path).unwrap() == old_content);
            agent.files.verify(&record).unwrap();
        }
    }

    /// Every state on disk in which `grow` can be interrupted, built by hand in the order of its steps.
    #[test]
    fn interrupted_growth_is_finished_or_undone() {
        let old_size = 16 * MEBIBYTE;
        let new_size = 32 * MEBIBYTE;
        // How much of the added space is reserved, the file's size, and the size that the volume then gets.
        for (reserved, file_size, resulting_size) in [
            (0, old_size, old_size),
            (8 * MEBIBYTE, old_size, old_size),
            (16 * MEBIBYTE, old_size, old_size),
            (16 * MEBIBYTE, new_size, new_size),
        ] {
            let agent = TestAgent::new();
            let mut record = agent.created("pvc-1", old_size);
            let data_path = agent.data_path(record.id);
            let old_content = fs::read(&data_path).unwrap();
            let old_allocation = allocated_bytes(&data_path);
            record.growing_to = Some(new_size);
            agent.files.store(&record).unwrap();
            if reserved > 0 {
                reserve_for_test(&data_path, old_size, reserved);
                assert!(allocated_bytes(&data_path) >= old_size + reserved);
            }
            if file_size == new_size {
                open_writable(&data_path).set_len(new_size).unwrap();
            }

            let mut found = agent.stored().remove(0);
            assert_eq!(found, record);
            agent.files.finish_or_undo_growth(&mut found).unwrap();

            assert_eq!(found.size_bytes, resulting_size);
            assert_eq!(found.growing_to, None);
            assert_eq!(agent.stored(), [found.clone()]);
            agent.files.verify(&found).unwrap();
            if resulting_size == old_size {
                assert_same_allocation(&data_path, old_allocation);
            } else {
                assert!(allocated_bytes(&data_path) >= new_size);
            }
            assert!(fs::read(&data_path).unwrap()[..old_content.len()] == old_content);

            // The repeated request then grows the volume.
            agent.files.grow(&mut found, new_size).unwrap();
            assert_eq!(found.size_bytes, new_size);
        }
    }

    #[test]
    fn growth_with_an_unexplained_file_size_is_left_alone() {
        let agent = TestAgent::new();
        let mut record = agent.created("pvc-1", 16 * MEBIBYTE);
        record.growing_to = Some(32 * MEBIBYTE);
        agent.files.store(&record).unwrap();
        let unchanged = record.clone();
        let data_path = agent.data_path(record.id);
        open_writable(&data_path).set_len(20 * MEBIBYTE).unwrap();
        let error = agent.files.finish_or_undo_growth(&mut record).unwrap_err();
        assert!(matches!(error, FilesError::DataFile { .. }), "{error}");
        assert_eq!(record, unchanged);
        assert_eq!(agent.stored(), [unchanged]);
        assert_eq!(length(&data_path), 20 * MEBIBYTE);
    }

    #[test]
    fn lost_reservation_is_restored() {
        let agent = TestAgent::new();
        let record = agent.created("pvc-1", 16 * MEBIBYTE);
        let data_path = agent.data_path(record.id);
        let data_file = open_writable(&data_path);
        data_file.write_all_at(b"kept", 12 * MEBIBYTE).unwrap();
        rustix::fs::fallocate(
            &data_file,
            FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE,
            4 * MEBIBYTE,
            4 * MEBIBYTE,
        )
        .unwrap();
        assert!(allocated_bytes(&data_path) < record.size_bytes);
        let content = fs::read(&data_path).unwrap();

        agent.files.restore_reservation(record.id).unwrap();

        assert!(allocated_bytes(&data_path) >= record.size_bytes);
        assert!(fs::read(&data_path).unwrap() == content);
        agent.files.verify(&record).unwrap();
    }

    #[test]
    fn restoring_the_reservation_never_creates_a_file() {
        let agent = TestAgent::new();
        let record = agent.created("pvc-1", 16 * MEBIBYTE);
        fs::remove_file(agent.data_path(record.id)).unwrap();
        let error = agent.files.restore_reservation(record.id).unwrap_err();
        assert!(matches!(error, FilesError::DataFile { .. }), "{error}");
        assert!(!agent.data_path(record.id).exists());
    }

    #[test]
    fn delete_removes_only_the_volume_directory() {
        let agent = TestAgent::new();
        let deleted = agent.created("pvc-1", 16 * MEBIBYTE);
        let kept = agent.created("pvc-2", 16 * MEBIBYTE);
        let outside = agent.directory.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("file"), "").unwrap();
        symlink(&outside, agent.volume_directory(deleted.id).join("link")).unwrap();

        // The second time there is nothing left to delete.
        for _ in 0..2 {
            agent.files.delete(deleted.id).unwrap();
            assert_eq!(entries(&agent.volumes_directory()), [kept.id.to_string()]);
        }

        agent.files.verify(&kept).unwrap();
        assert_eq!(agent.stored(), [kept]);
        assert_eq!(entries(&outside), ["file"]);
        assert_eq!(
            entries(agent.directory.path()),
            ["marker.json", "outside", "spare", "volumes"]
        );
    }

    /// The owner has moved only the data file to another place and left a link.
    #[test]
    fn delete_refuses_a_volume_whose_data_file_is_a_link() {
        let agent = TestAgent::new();
        let record = agent.created("pvc-1", 16 * MEBIBYTE);
        let data_path = agent.data_path(record.id);
        let elsewhere = agent.directory.path().join("elsewhere.img");
        let away = agent.directory.path().join("away.img");
        fs::rename(&data_path, &elsewhere).unwrap();
        symlink(&elsewhere, &data_path).unwrap();
        let volume_entries = entries(&agent.volume_directory(record.id));
        let stored = agent.stored();

        let assert_refused = || {
            for error in [
                agent.files.check_deletable(record.id).unwrap_err(),
                agent.files.delete(record.id).unwrap_err(),
            ] {
                assert!(
                    matches!(
                        &error,
                        FilesError::DataFile { path, problem: DataFileProblem::NotRegular }
                            if *path == data_path
                    ),
                    "{error}"
                );
            }
            assert_eq!(fs::read_link(&data_path).unwrap(), elsewhere);
            assert_eq!(entries(&agent.volume_directory(record.id)), volume_entries);
            assert_eq!(agent.stored(), stored);
        };
        assert_refused();
        // The other place is away for the moment.
        fs::rename(&elsewhere, &away).unwrap();
        assert_refused();
        fs::rename(&away, &elsewhere).unwrap();
        assert_eq!(length(&elsewhere), 16 * MEBIBYTE);

        // The owner moves it back.
        fs::remove_file(&data_path).unwrap();
        fs::rename(&elsewhere, &data_path).unwrap();
        agent.files.delete(record.id).unwrap();
        assert_eq!(agent.stored(), []);
    }

    #[test]
    fn delete_removes_a_volume_without_its_data_file() {
        let agent = TestAgent::new();
        let record = agent.created("pvc-1", 16 * MEBIBYTE);
        fs::remove_file(agent.data_path(record.id)).unwrap();
        agent.files.check_deletable(record.id).unwrap();
        agent.files.delete(record.id).unwrap();
        assert_eq!(entries(&agent.volumes_directory()), Vec::<String>::new());
    }

    #[test]
    fn note_about_a_write_error_stays_until_the_file_is_written_back() {
        let mut agent = TestAgent::new();
        let record = agent.created("pvc-1", 16 * MEBIBYTE);
        let note_path = agent.volume_directory(record.id).join("write-back-failed");
        assert!(!agent.files.write_back_has_failed(record.id).unwrap());
        for _ in 0..2 {
            agent.files.note_failed_write_back(record.id).unwrap();
            assert!(agent.files.write_back_has_failed(record.id).unwrap());
            assert_eq!(mode(&note_path), 0o600);
        }

        let working_sync = agent.files.sync_data;
        agent.files.sync_data = |_| Err(Errno::IO.into());
        agent.files.accept_write_loss(record.id).unwrap_err();
        assert!(note_path.exists());
        agent.files.sync_data = working_sync;

        for _ in 0..2 {
            agent.files.accept_write_loss(record.id).unwrap();
            assert!(!agent.files.write_back_has_failed(record.id).unwrap());
        }
        agent.files.verify(&record).unwrap();

        // Nobody has to accept anything before deleting.
        agent.files.note_failed_write_back(record.id).unwrap();
        agent.files.delete(record.id).unwrap();
        assert_eq!(entries(&agent.volumes_directory()), Vec::<String>::new());
    }

    /// The error is injected. Linux reports it once, and here only the growth learns of it.
    #[test]
    fn failed_sync_of_a_growth_leaves_the_note() {
        let mut agent = TestAgent::new();
        let mut record = agent.created("pvc-1", 16 * MEBIBYTE);
        let working_sync = agent.files.sync_data;
        agent.files.sync_data = |_| Err(Errno::IO.into());
        let error = agent.files.grow(&mut record, 20 * MEBIBYTE).unwrap_err();
        assert!(
            matches!(error, FilesError::NotWrittenBack { .. }),
            "{error}"
        );
        assert!(agent.files.write_back_has_failed(record.id).unwrap());

        // The note outlives the growth, which can be finished.
        agent.files.sync_data = working_sync;
        agent.files.finish_or_undo_growth(&mut record).unwrap();
        assert_eq!(
            (record.size_bytes, record.growing_to),
            (20 * MEBIBYTE, None)
        );
        assert!(agent.files.write_back_has_failed(record.id).unwrap());
    }

    /// Otherwise a volume that still exists would be forgotten.
    #[test]
    fn delete_fails_while_all_volumes_are_away() {
        let agent = TestAgent::new();
        let record = agent.created("pvc-1", 16 * MEBIBYTE);
        let elsewhere = agent.directory.path().join("elsewhere");
        fs::rename(agent.volumes_directory(), &elsewhere).unwrap();
        let error = agent.files.delete(record.id).unwrap_err();
        assert!(matches!(error, FilesError::System { .. }), "{error}");

        fs::rename(&elsewhere, agent.volumes_directory()).unwrap();
        agent.files.verify(&record).unwrap();
        agent.files.delete(record.id).unwrap();
        assert_eq!(agent.stored(), []);
    }

    #[test]
    fn deletion_that_cannot_be_synced_keeps_the_volume() {
        let mut agent = TestAgent::new();
        let record = agent.created("pvc-1", 16 * MEBIBYTE);
        let id = record.id;
        let working_sync = agent.files.sync_directory;

        agent.files.sync_directory = failing_sync;
        agent.files.delete(id).unwrap_err();
        agent.files.verify(&record).unwrap();
        assert_eq!(agent.stored(), [record]);

        agent.files.sync_directory = working_sync;
        agent.files.delete(id).unwrap();
        assert_eq!(entries(&agent.volumes_directory()), Vec::<String>::new());
    }

    /// The old name may still be on the disk, so the data must not be removed before that is certain.
    #[test]
    fn deletion_that_was_never_synced_is_synced_before_it_counts() {
        let mut agent = TestAgent::new();
        let id = agent.created("pvc-1", 16 * MEBIBYTE).id;
        let working_sync = agent.files.sync_directory;
        let leftover = agent.volumes_directory().join(format!(".deleting-{id}"));
        fs::rename(agent.volume_directory(id), &leftover).unwrap();

        agent.files.sync_directory = failing_sync;
        let error = agent.files.delete(id).unwrap_err();
        assert!(matches!(error, FilesError::System { .. }), "{error}");
        assert!(leftover.join("data.img").exists());

        agent.files.sync_directory = working_sync;
        agent.files.delete(id).unwrap();
        assert_eq!(entries(&agent.volumes_directory()), Vec::<String>::new());
    }

    #[test]
    fn interrupted_deletion_is_finished() {
        let agent = TestAgent::new();
        let record = agent.created("pvc-1", 16 * MEBIBYTE);
        let volume_directory = agent.volume_directory(record.id);
        let leftover = agent
            .volumes_directory()
            .join(format!(".deleting-{}", record.id));

        fs::rename(&volume_directory, &leftover).unwrap();
        assert_eq!(agent.stored(), []);
        agent.files.remove_unfinished().unwrap();
        assert_eq!(entries(&agent.volumes_directory()), Vec::<String>::new());

        // The volume was created again before the rest of the old one was removed.
        agent.created("pvc-1", 16 * MEBIBYTE);
        fs::create_dir(&leftover).unwrap();
        fs::write(leftover.join("volume.json"), "").unwrap();
        agent.files.delete(record.id).unwrap();
        assert_eq!(entries(&agent.volumes_directory()), Vec::<String>::new());
    }

    #[test]
    fn remove_unfinished_keeps_everything_else() {
        let agent = TestAgent::new();
        let record = agent.created("pvc-1", 16 * MEBIBYTE);
        let damaged = volume_id(agent.instance, "pvc-2").to_string();
        for name in [damaged.as_str(), ".creating-something", "lost+found"] {
            fs::create_dir(agent.volumes_directory().join(name)).unwrap();
        }
        let before = entries(&agent.volumes_directory());
        agent.files.remove_unfinished().unwrap();
        assert_eq!(entries(&agent.volumes_directory()), before);
        agent.files.verify(&record).unwrap();
    }

    #[test]
    fn remove_unfinished_continues_after_a_failure() {
        let agent = TestAgent::new();
        let [first, second, third] =
            ["pvc-1", "pvc-2", "pvc-3"].map(|csi_name| volume_id(agent.instance, csi_name));
        let mut names = [first, second, third].map(|id| format!(".creating-{id}"));
        names.sort();
        // Files cannot be removed like a directory. A directory follows after each of them.
        let [broken, removable, also_broken] = names;
        let also_removable = format!(".deleting-{first}");
        for name in [&broken, &also_broken] {
            fs::write(agent.volumes_directory().join(name), "").unwrap();
        }
        for name in [&removable, &also_removable] {
            fs::create_dir(agent.volumes_directory().join(name)).unwrap();
        }

        let error = agent.files.remove_unfinished().unwrap_err();

        assert_eq!(
            entries(&agent.volumes_directory()),
            [broken.clone(), also_broken.clone()]
        );
        let message = error.to_string();
        assert!(message.contains(&broken), "{message}");
        assert!(message.contains(&also_broken), "{message}");
    }

    #[test]
    fn store_never_creates_a_volume() {
        let agent = TestAgent::new();
        agent
            .files
            .store(&agent.record("pvc-1", 16 * MEBIBYTE))
            .unwrap_err();
        assert_eq!(entries(&agent.volumes_directory()), Vec::<String>::new());
    }

    #[test]
    fn programs_are_found_without_the_help_of_path() {
        assert!(Path::new(&system_program("mkfs.ext4")).is_absolute());
        assert_eq!(system_program("no-such-program"), "no-such-program");
    }
}
