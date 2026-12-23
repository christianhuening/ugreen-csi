//! Makes sure that only one agent works in a volume directory.
//!
//! Two agents would each work from their own copy of the records, and one would fence what the other is just
//! building.
//!
//! The lock (`flock`) belongs to the open file and not to the file on the disk, so it ends with the process, also
//! after `kill -9`, and the file that stays behind blocks nobody. Rust opens every file so that programs which the
//! agent starts do not get it. So a fence worker that hangs on a dead disk does not hold the lock. **It can keep the
//! next agent from starting all the same:** its container cannot end before it, and Docker does not start another one
//! until then, see `fence.rs`.
//!
//! A thread of the old agent that hangs does hold the lock, because the kernel cannot end that process before. That is
//! right: such a thread may still finish an export.

use std::fs::File;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use rustix::fs::{FlockOperation, OFlags};
use rustix::io::Errno;
use thiserror::Error;

/// Not the marker file, which only says that the right NAS volume is mounted.
pub(super) const LOCK_FILE: &str = "agent.lock";

/// The right to work in a volume directory. Ends when this is dropped.
#[derive(Debug)]
pub struct DirectoryLock {
    _file: File,
}

#[derive(Debug, Error)]
pub enum LockError {
    #[error(
        "another `agent run` or `agent init` is working in {}, and only one may. Stop it first",
        directory.display()
    )]
    Held { directory: PathBuf },
    #[error("cannot lock {}: {source}", file.display())]
    System { file: PathBuf, source: io::Error },
}

impl DirectoryLock {
    /// Takes the lock without waiting for it.
    pub fn take(directory: &Path) -> Result<Self, LockError> {
        let path = directory.join(LOCK_FILE);
        let system_error = |source| LockError::System {
            file: path.clone(),
            source,
        };
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(OFlags::NOFOLLOW.bits().cast_signed())
            .open(&path)
            .map_err(system_error)?;
        match rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Self { _file: file }),
            Err(Errno::WOULDBLOCK) => Err(LockError::Held {
                directory: directory.to_path_buf(),
            }),
            Err(error) => Err(system_error(error.into())),
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::process::Command;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    /// Takes a lock that has been given up. A process that another test is just starting can still have it for a
    /// moment, until it runs its program.
    pub fn take_after_release(directory: &Path) -> Result<DirectoryLock, LockError> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match DirectoryLock::take(directory) {
                Err(LockError::Held { .. }) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                result => return result,
            }
        }
    }

    #[test]
    fn only_one_can_hold_the_lock() {
        let directory = tempfile::tempdir().unwrap();
        let other_directory = tempfile::tempdir().unwrap();
        let lock = DirectoryLock::take(directory.path()).unwrap();
        let error = DirectoryLock::take(directory.path()).unwrap_err();
        assert!(matches!(error, LockError::Held { .. }), "{error}");
        DirectoryLock::take(other_directory.path()).unwrap();

        // The file is still there.
        drop(lock);
        take_after_release(directory.path()).unwrap();
    }

    /// Such as a fence worker that hangs on a dead disk.
    #[test]
    fn program_that_outlives_its_agent_does_not_hold_the_lock() {
        let directory = tempfile::tempdir().unwrap();
        let lock = DirectoryLock::take(directory.path()).unwrap();
        let mut worker = Command::new("sleep").arg("60").spawn().unwrap();
        drop(lock);
        let taken_again = take_after_release(directory.path());
        worker.kill().unwrap();
        worker.wait().unwrap();
        taken_again.unwrap();
    }

    #[test]
    fn lock_file_is_never_a_link_to_somewhere_else() {
        let directory = tempfile::tempdir().unwrap();
        let elsewhere = directory.path().join("elsewhere");
        std::os::unix::fs::symlink(&elsewhere, directory.path().join(LOCK_FILE)).unwrap();
        let error = DirectoryLock::take(directory.path()).unwrap_err();
        assert!(matches!(error, LockError::System { .. }), "{error}");
        assert!(!elsewhere.exists());
    }
}
