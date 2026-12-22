//! What the agent needs from the kernel's storage target, and a stand-in for it in tests.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use thiserror::Error;

use super::files;
use crate::names::{ExportName, HostIdentity};

#[cfg(any(test, feature = "test-support"))]
pub use fake::{FakeFencer, FakeTarget, Interruption, WriteBackFailure};

/// One volume for one node, for one attachment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportSpec {
    pub name: ExportName,
    pub backing_file: PathBuf,
    /// The only node that may connect.
    pub host: HostIdentity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportStatus {
    Complete,
    /// Half built, half withdrawn, or different from what it should be.
    Incomplete,
    Missing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedExport {
    pub name: ExportName,
    pub status: ExportStatus,
}

#[derive(Debug, Error)]
pub enum TargetError {
    #[error("cannot {action} {}: {source}", .path.display())]
    Kernel {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    #[error("the kernel has {found:?} instead of {expected:?} in {}", .path.display())]
    NotAccepted {
        path: PathBuf,
        expected: String,
        found: String,
    },
    #[error("cannot use the backing file {}: {source}", .path.display())]
    BackingFile { path: PathBuf, source: io::Error },
    /// Only from [`Target::withdraw`], which says what it means.
    #[error("cannot write back {}: {source}", .path.display())]
    NotWrittenBack { path: PathBuf, source: io::Error },
    #[error("the storage port is closed")]
    PortClosed,
    #[error(
        "the storage port is already open with other settings: {found:?} instead of {expected:?} in {}. Perhaps other \
         software on the NAS uses the kernel's NVMe target. Stop it, then restart the NAS",
        .path.display()
    )]
    PortDiffers {
        path: PathBuf,
        expected: String,
        found: String,
    },
    /// Only from [`Target::close_outdated_port`].
    #[error(
        "the storage port is still open at {found} and not at {expected}, and the number of attachments that use \
         it is {users}"
    )]
    OutdatedPortInUse {
        expected: String,
        found: String,
        users: usize,
    },
    #[error("{0:?} belongs to this driver, but this version cannot read the name")]
    UnknownExport(String),
    #[error("{0:?} is left over from the check script. Remove it with: nas-check.sh cleanup")]
    LeftByCheckScript(String),
}

/// The kernel's target as the agent uses it.
///
/// All calls block, so an async caller runs them on a thread of their own. For one volume, only one call may
/// run at a time, and a call runs until it has returned, even if nobody waits for it any more. Different
/// volumes do not wait for each other.
pub trait Target: Send + Sync + 'static {
    /// Closes the storage port if an earlier agent has opened it with other settings, so that `open_port` can open it
    /// with the present ones. Changes nothing if it is closed or right.
    ///
    /// Fails with [`TargetError::OutdatedPortInUse`], and changes nothing, if there is an attachment: its node could
    /// never find the volume again.
    fn close_outdated_port(&self) -> Result<(), TargetError>;

    /// Opens the storage port without exporting anything. Changes nothing if it is open already.
    ///
    /// The caller has put the firewall in place before.
    fn open_port(&self) -> Result<(), TargetError>;

    fn port_is_open(&self) -> Result<bool, TargetError>;

    /// Exports a volume under a name that was never used before.
    ///
    /// Fails without changing anything if the port is closed or the backing file is not a regular file. After
    /// any other error, a part of the export may be left, and only a fence removes it.
    ///
    /// **This can hang without a time limit** while a disk of the NAS hangs, because it opens the backing file,
    /// and at that point there is nothing in the kernel yet. A caller must therefore never give the call up,
    /// and must hold the volume's lock until it has really returned. Otherwise a fence for this name would
    /// find nothing and succeed, and when the disk answers, the forgotten call would build the export after it.
    fn export(&self, spec: &ExportSpec) -> Result<(), TargetError>;

    /// Compares an export with what it should be. `Complete` means that everything matches.
    fn status(&self, spec: &ExportSpec) -> Result<ExportStatus, TargetError>;

    /// All exports of this driver, also those of an agent with another instance ID.
    ///
    /// The status says only whether nodes can reach the export: that is the last thing that `export` sets up
    /// and the first that `withdraw` takes away. Never returns a partial list, and never waits for a fence.
    fn list(&self) -> Result<Vec<ListedExport>, TargetError>;

    /// The fence. After it has returned successfully, no write from the node reaches the file any more, and
    /// the last step that wrote the file back to the disk (`fsync`) reported no error.
    ///
    /// [`TargetError::NotWrittenBack`] means that the node is cut off, but that this step has failed: the last
    /// writes may be lost. **Do not expect to see it twice.** Linux forgets such an error as soon as it has
    /// reported it, so the next call can succeed although the writes are still lost. So this call itself leaves
    /// a note beside the file, which also survives if nobody receives the error, see
    /// [`files::VolumeFiles::write_back_has_failed`]. If it cannot do that either, the error is the same, and the
    /// caller must make sure of the note before it tries again.
    ///
    /// A missing backing file is the same error if this call has cut the node off, because the file was there
    /// until then. If the node was cut off before, a missing file is accepted. Otherwise the export of a file
    /// that is gone for good could never be removed.
    ///
    /// Works from every half-built or half-withdrawn state and can be repeated. **There is no time limit and
    /// no way to interrupt it** while a disk of the NAS hangs. That is why the agent does not call it itself,
    /// but through a [`Fencer`].
    fn withdraw(&self, name: &ExportName, backing_file: &Path) -> Result<(), TargetError>;

    /// Tells the kernel, and through it the node, that the backing file has grown.
    fn announce_new_size(&self, name: &ExportName) -> Result<(), TargetError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FenceOutcome {
    Fenced,
    /// The node may still write. The fence carries on, and the next call waits for it again.
    StillRunning,
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum FenceError {
    #[error("the fence could not run: {0}")]
    NotRun(String),
    /// The node may still write.
    #[error("the fence has failed: {0}")]
    Failed(String),
    /// See [`TargetError::NotWrittenBack`]: the next call can succeed, and then nothing shows this any more.
    #[error("the node is cut off, but its last writes may be lost: {0}")]
    NotWrittenBack(String),
}

/// Runs [`Target::withdraw`] in a way that a hanging disk cannot stop the agent.
pub trait Fencer: Send + Sync + 'static {
    /// Starts the fence, or joins the one that is running for this export, and waits for its end, but not
    /// longer than `wait`. Dropping the future does not stop the fence.
    fn fence(
        &self,
        name: &ExportName,
        backing_file: &Path,
        wait: Duration,
    ) -> impl Future<Output = Result<FenceOutcome, FenceError>> + Send;
}

/// Opens the file that is to be exported, for reading and writing, as the kernel will.
///
/// The agent has compared it with the volume's record before. This is the last look: the kernel would follow
/// a link, and it would export a whole disk if the path led to one.
pub(super) fn open_backing_file(path: &Path) -> Result<File, TargetError> {
    let error = |source| TargetError::BackingFile {
        path: path.to_path_buf(),
        source,
    };
    if !fs::symlink_metadata(path).map_err(error)?.is_file() {
        return Err(error(io::Error::other("not a regular file")));
    }
    let mut access = OpenOptions::new();
    access.read(true).write(true).open(path).map_err(error)
}

/// The step of the fence after the node is cut off: waits until everything in the file is on the disk. The
/// kernel does not do this when it closes the file.
///
/// `cut_off_by_this_call` says whether this call has made the kernel close the file. If so, the file was there
/// a moment ago, and it is an error if nothing is found under its name.
pub(super) fn write_back(file: &Path, cut_off_by_this_call: bool) -> Result<(), TargetError> {
    match File::open(file).and_then(|file| file.sync_all()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound && !cut_off_by_this_call => Ok(()),
        Err(error) => Err(not_written_back(file, error)),
    }
}

/// Leaves the note that the file was not written back, and returns the error that says so.
fn not_written_back(file: &Path, source: io::Error) -> TargetError {
    // If this fails, whoever receives the error tries it once more. The first error is the one that matters.
    files::note_failed_write_back(file).ok();
    TargetError::NotWrittenBack {
        path: file.to_path_buf(),
        source,
    }
}

#[cfg(any(test, feature = "test-support"))]
mod fake {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

    use tokio::sync::watch;

    use super::*;
    use crate::names::VolumeId;

    /// What happens to the agent in the middle of its work.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Interruption {
        /// One step fails. Later calls work again.
        Fail,
        /// The agent stops. Nothing it still tries reaches the kernel, until [`FakeTarget::restart`].
        Stop,
    }

    /// What becomes of the note when the file cannot be written back.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum WriteBackFailure {
        /// The call that has failed leaves it.
        Noted,
        /// That fails too. Only the caller learns of the error.
        NotNoted,
    }

    /// A target in memory. Clones share one kernel, so a test can keep one while an agent owns another.
    ///
    /// Exports are built and withdrawn in the same steps as in the kernel, and an interruption can hit each
    /// step. Like the kernel, it does not notice that a file is exported twice.
    #[derive(Clone, Default)]
    pub struct FakeTarget {
        kernel: Arc<Mutex<FakeKernel>>,
    }

    #[derive(Default)]
    struct FakeKernel {
        port_is_open: bool,
        exports: BTreeMap<String, FakeExport>,
        /// The number of steps that still work, and what happens then.
        planned_interruption: Option<(usize, Interruption)>,
        planned_write_back_failure: Option<WriteBackFailure>,
        agent_is_stopped: bool,
    }

    struct FakeExport {
        spec: ExportSpec,
        namespace_enabled: bool,
        host_allowed: bool,
        linked_to_port: bool,
    }

    impl FakeTarget {
        /// Lets `steps` more steps work and interrupts the one after them.
        pub fn interrupt_after(&self, steps: usize, interruption: Interruption) {
            self.kernel().planned_interruption = Some((steps, interruption));
        }

        /// Whether an interruption has stopped the agent. It then must not do anything else either.
        pub fn agent_is_stopped(&self) -> bool {
            self.kernel().agent_is_stopped
        }

        /// Whether the planned interruption is still to come. If so, the operation had fewer steps.
        pub fn interruption_is_pending(&self) -> bool {
            self.kernel().planned_interruption.is_some()
        }

        /// The next time a file is written back, the disk reports an error, and like Linux only this once. Can be
        /// combined with an interruption.
        pub fn fail_next_write_back(&self, failure: WriteBackFailure) {
            self.kernel().planned_write_back_failure = Some(failure);
        }

        /// Whether nobody has been told about the planned failure yet.
        pub fn write_back_failure_is_pending(&self) -> bool {
            self.kernel().planned_write_back_failure.is_some()
        }

        /// A new agent starts. The kernel keeps everything.
        pub fn restart(&self) {
            let mut kernel = self.kernel();
            kernel.agent_is_stopped = false;
            kernel.planned_interruption = None;
        }

        /// The NAS restarts, and the kernel forgets everything.
        pub fn reboot(&self) {
            *self.kernel() = FakeKernel::default();
        }

        /// Everything that the kernel has, for tests to check. Interruptions do not affect it.
        pub fn exports(&self) -> Vec<(ExportSpec, ExportStatus)> {
            self.kernel()
                .exports
                .values()
                .map(|export| (export.spec.clone(), export.status()))
                .collect()
        }

        fn kernel(&self) -> MutexGuard<'_, FakeKernel> {
            self.kernel.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    impl FakeKernel {
        /// Counts one step of the agent's work. An interrupted step changes nothing.
        fn step(&mut self, action: &'static str, name: &str) -> Result<(), TargetError> {
            let error = |reason: &str| TargetError::Kernel {
                action,
                path: PathBuf::from(name),
                source: io::Error::other(reason),
            };
            if self.agent_is_stopped {
                return Err(error("the agent is stopped"));
            }
            match self.planned_interruption {
                Some((0, interruption)) => {
                    self.planned_interruption = None;
                    self.agent_is_stopped = interruption == Interruption::Stop;
                    Err(error("interrupted by the test"))
                }
                Some((steps, interruption)) => {
                    self.planned_interruption = Some((steps - 1, interruption));
                    Ok(())
                }
                None => Ok(()),
            }
        }

        /// One step that changes an export, if it is there.
        fn change(
            &mut self,
            action: &'static str,
            name: &str,
            change: impl FnOnce(&mut FakeExport),
        ) -> Result<(), TargetError> {
            self.step(action, name)?;
            if let Some(export) = self.exports.get_mut(name) {
                change(export);
            }
            Ok(())
        }
    }

    impl FakeExport {
        fn status(&self) -> ExportStatus {
            if self.namespace_enabled && self.host_allowed && self.linked_to_port {
                ExportStatus::Complete
            } else {
                ExportStatus::Incomplete
            }
        }
    }

    impl Target for FakeTarget {
        /// It is never open with other settings, because it has none.
        fn close_outdated_port(&self) -> Result<(), TargetError> {
            Ok(())
        }

        fn open_port(&self) -> Result<(), TargetError> {
            let mut kernel = self.kernel();
            kernel.step("open", "the port")?;
            kernel.port_is_open = true;
            Ok(())
        }

        fn port_is_open(&self) -> Result<bool, TargetError> {
            let mut kernel = self.kernel();
            kernel.step("read", "the port")?;
            Ok(kernel.port_is_open)
        }

        fn export(&self, spec: &ExportSpec) -> Result<(), TargetError> {
            let mut kernel = self.kernel();
            let name = &spec.name.to_string();
            if !kernel.port_is_open {
                return Err(TargetError::PortClosed);
            }
            open_backing_file(&spec.backing_file)?;

            kernel.step("create", name)?;
            if kernel.exports.contains_key(name) {
                return Err(TargetError::Kernel {
                    action: "create",
                    path: PathBuf::from(name),
                    source: io::ErrorKind::AlreadyExists.into(),
                });
            }
            let export = FakeExport {
                spec: spec.clone(),
                namespace_enabled: false,
                host_allowed: false,
                linked_to_port: false,
            };
            kernel.exports.insert(name.clone(), export);
            kernel.change("enable", name, |export| export.namespace_enabled = true)?;
            kernel.change("allow the host of", name, |export| {
                export.host_allowed = true;
            })?;
            kernel.change("link", name, |export| export.linked_to_port = true)
        }

        fn status(&self, spec: &ExportSpec) -> Result<ExportStatus, TargetError> {
            let mut kernel = self.kernel();
            let name = &spec.name.to_string();
            kernel.step("read", name)?;
            Ok(match kernel.exports.get(name) {
                Some(export) if export.spec == *spec => export.status(),
                Some(_) => ExportStatus::Incomplete,
                None => ExportStatus::Missing,
            })
        }

        fn list(&self) -> Result<Vec<ListedExport>, TargetError> {
            let mut kernel = self.kernel();
            kernel.step("list", "the exports")?;
            Ok(kernel
                .exports
                .values()
                .map(|export| ListedExport {
                    name: export.spec.name,
                    status: if export.linked_to_port {
                        ExportStatus::Complete
                    } else {
                        ExportStatus::Incomplete
                    },
                })
                .collect())
        }

        fn withdraw(&self, name: &ExportName, backing_file: &Path) -> Result<(), TargetError> {
            let mut kernel = self.kernel();
            let name = &name.to_string();
            kernel.change("unlink", name, |export| export.linked_to_port = false)?;
            kernel.change("remove the host of", name, |export| {
                export.host_allowed = false;
            })?;
            let mut cut_off_by_this_call = false;
            kernel.change("remove the namespace of", name, |export| {
                cut_off_by_this_call = export.namespace_enabled;
                export.namespace_enabled = false;
            })?;
            let step = kernel.step("write back the file of", name);
            if kernel.agent_is_stopped {
                // It learns nothing about the disk.
                return step;
            }
            let disk_error = || io::Error::other("the disk fails in the test");
            match (kernel.planned_write_back_failure.take(), step) {
                (None, Ok(())) => write_back(backing_file, cut_off_by_this_call)?,
                (Some(WriteBackFailure::NotNoted), Ok(()) | Err(_)) => {
                    return Err(TargetError::NotWrittenBack {
                        path: backing_file.to_path_buf(),
                        source: disk_error(),
                    });
                }
                (Some(WriteBackFailure::Noted), Ok(()) | Err(_)) | (None, Err(_)) => {
                    return Err(not_written_back(backing_file, disk_error()));
                }
            }
            kernel.step("remove", name)?;
            kernel.exports.remove(name);
            Ok(())
        }

        fn announce_new_size(&self, name: &ExportName) -> Result<(), TargetError> {
            let mut kernel = self.kernel();
            let name = &name.to_string();
            kernel.step("announce the new size of", name)?;
            match kernel.exports.get(name) {
                Some(export) if export.namespace_enabled => Ok(()),
                Some(_) | None => Err(TargetError::Kernel {
                    action: "announce the new size of",
                    path: PathBuf::from(name),
                    source: io::ErrorKind::NotFound.into(),
                }),
            }
        }
    }

    /// A fence on a [`FakeTarget`]. Clones share the disks, which can hang.
    #[derive(Clone)]
    pub struct FakeFencer {
        target: FakeTarget,
        hanging_volumes: Arc<watch::Sender<BTreeSet<VolumeId>>>,
    }

    impl FakeFencer {
        pub fn new(target: FakeTarget) -> Self {
            Self {
                target,
                hanging_volumes: Arc::default(),
            }
        }

        /// From now on, no fence of this volume comes to its end.
        pub fn hang(&self, volume: VolumeId) {
            self.hanging_volumes
                .send_if_modified(|volumes| volumes.insert(volume));
        }

        /// The fences of this volume carry on.
        pub fn resume(&self, volume: VolumeId) {
            self.hanging_volumes
                .send_if_modified(|volumes| volumes.remove(&volume));
        }
    }

    impl Fencer for FakeFencer {
        async fn fence(
            &self,
            name: &ExportName,
            backing_file: &Path,
            wait: Duration,
        ) -> Result<FenceOutcome, FenceError> {
            let mut hanging_volumes = self.hanging_volumes.subscribe();
            let resumed = hanging_volumes.wait_for(|volumes| !volumes.contains(&name.volume));
            if tokio::time::timeout(wait, resumed).await.is_err() {
                return Ok(FenceOutcome::StillRunning);
            }
            match self.target.withdraw(name, backing_file) {
                Ok(()) => Ok(FenceOutcome::Fenced),
                Err(error @ TargetError::NotWrittenBack { .. }) => {
                    Err(FenceError::NotWrittenBack(error.to_string()))
                }
                Err(error) => Err(FenceError::Failed(error.to_string())),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::names::{Generation, InstanceId, host_identity, volume_id};

    const INSTANCE: InstanceId =
        InstanceId(Uuid::from_u128(0x0123_4567_89ab_4def_8123_4567_89ab_cdef));

    /// The export of a file in a directory that exists as long as the returned value.
    fn example_spec() -> (tempfile::TempDir, ExportSpec) {
        let directory = tempfile::tempdir().unwrap();
        let backing_file = directory.path().join("data.img");
        fs::write(&backing_file, "content").unwrap();
        let spec = ExportSpec {
            name: ExportName {
                instance: INSTANCE,
                volume: volume_id(INSTANCE, "pvc-1"),
                generation: Generation::FIRST,
                nonce: 7,
            },
            backing_file,
            host: host_identity(INSTANCE, "node-1"),
        };
        (directory, spec)
    }

    #[test]
    fn only_a_regular_file_can_be_exported() {
        let (directory, spec) = example_spec();
        assert!(open_backing_file(&spec.backing_file).is_ok());

        let link = directory.path().join("link");
        std::os::unix::fs::symlink(&spec.backing_file, &link).unwrap();
        for unusable_file in [
            link,
            directory.path().join("missing"),
            directory.path().to_path_buf(),
            PathBuf::from("/dev/null"),
        ] {
            let error = open_backing_file(&unusable_file).unwrap_err();
            assert!(matches!(error, TargetError::BackingFile { .. }), "{error}");
            assert!(error.to_string().contains(unusable_file.to_str().unwrap()));
        }
    }

    /// Written down here, because the agent and the worker process of another version have to agree on it.
    fn note_beside(backing_file: &Path) -> PathBuf {
        backing_file.with_file_name("write-back-failed")
    }

    #[test]
    fn missing_file_is_accepted_only_if_the_node_was_cut_off_before() {
        let (_directory, spec) = example_spec();
        for cut_off_by_this_call in [true, false] {
            write_back(&spec.backing_file, cut_off_by_this_call).unwrap();
        }
        fs::remove_file(&spec.backing_file).unwrap();
        write_back(&spec.backing_file, false).unwrap();
        assert!(!note_beside(&spec.backing_file).exists());

        let error = write_back(&spec.backing_file, true).unwrap_err();
        assert!(
            matches!(error, TargetError::NotWrittenBack { .. }),
            "{error}"
        );
        assert!(note_beside(&spec.backing_file).exists());
    }

    #[test]
    fn failed_fsync_is_always_an_error_and_leaves_a_note() {
        for cut_off_by_this_call in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            // It can be opened, but it has no fsync.
            let file = directory.path().join("data.img");
            std::os::unix::fs::symlink("/dev/null", &file).unwrap();
            let error = write_back(&file, cut_off_by_this_call).unwrap_err();
            assert!(
                matches!(error, TargetError::NotWrittenBack { .. }),
                "{error}"
            );
            assert!(note_beside(&file).exists());
        }
    }

    /// Without the note, the caller at least has to get the error.
    #[test]
    fn failed_fsync_is_an_error_also_if_the_note_cannot_be_left() {
        let (directory, spec) = example_spec();
        drop(directory);
        let error = write_back(&spec.backing_file, true).unwrap_err();
        assert!(
            matches!(&error, TargetError::NotWrittenBack { source, .. }
                if source.kind() == io::ErrorKind::NotFound),
            "{error}"
        );
    }

    #[test]
    fn fake_reports_a_failed_write_back_once() {
        let (_directory, spec) = example_spec();
        let export = || {
            let target = FakeTarget::default();
            target.open_port().unwrap();
            target.export(&spec).unwrap();
            target
        };
        let check = |target: &FakeTarget| {
            let error = target.withdraw(&spec.name, &spec.backing_file).unwrap_err();
            assert!(
                matches!(error, TargetError::NotWrittenBack { .. }),
                "{error}"
            );
            assert_eq!(target.status(&spec).unwrap(), ExportStatus::Incomplete);
            let note = note_beside(&spec.backing_file);
            assert!(note.exists());
            target.withdraw(&spec.name, &spec.backing_file).unwrap();
            assert_eq!(target.exports(), []);
            fs::remove_file(note).unwrap();
        };

        let stopped_agent = export();
        stopped_agent.interrupt_after(3, Interruption::Stop);
        let error = stopped_agent
            .withdraw(&spec.name, &spec.backing_file)
            .unwrap_err();
        assert!(matches!(error, TargetError::Kernel { .. }), "{error}");
        assert!(!note_beside(&spec.backing_file).exists());

        let failing_disk = export();
        failing_disk.interrupt_after(3, Interruption::Fail);
        check(&failing_disk);

        let failing_disk = export();
        failing_disk.fail_next_write_back(WriteBackFailure::Noted);
        check(&failing_disk);
        assert!(!failing_disk.write_back_failure_is_pending());

        let failing_disk = export();
        failing_disk.fail_next_write_back(WriteBackFailure::NotNoted);
        // If the agent is stopped before, the error is still to come.
        failing_disk.interrupt_after(3, Interruption::Stop);
        let error = failing_disk
            .withdraw(&spec.name, &spec.backing_file)
            .unwrap_err();
        assert!(matches!(error, TargetError::Kernel { .. }), "{error}");
        assert!(failing_disk.write_back_failure_is_pending());
        failing_disk.restart();
        let error = failing_disk
            .withdraw(&spec.name, &spec.backing_file)
            .unwrap_err();
        assert!(
            matches!(error, TargetError::NotWrittenBack { .. }),
            "{error}"
        );
        assert!(!note_beside(&spec.backing_file).exists());

        let missing_file = export();
        fs::remove_file(&spec.backing_file).unwrap();
        check(&missing_file);
    }

    #[test]
    fn fake_exports_only_behind_an_open_port() {
        let (_directory, spec) = example_spec();
        let target = FakeTarget::default();
        assert!(matches!(target.export(&spec), Err(TargetError::PortClosed)));
        assert_eq!(target.exports(), []);

        target.open_port().unwrap();
        target.export(&spec).unwrap();
        assert_eq!(target.status(&spec).unwrap(), ExportStatus::Complete);
        assert_eq!(
            target.list().unwrap(),
            [ListedExport {
                name: spec.name,
                status: ExportStatus::Complete
            }]
        );
        assert!(target.export(&spec).is_err());

        let other_node = ExportSpec {
            host: host_identity(INSTANCE, "node-2"),
            ..spec.clone()
        };
        assert_eq!(
            target.status(&other_node).unwrap(),
            ExportStatus::Incomplete
        );

        target.reboot();
        assert!(!target.port_is_open().unwrap());
        assert_eq!(target.status(&spec).unwrap(), ExportStatus::Missing);
    }

    /// Runs an operation again and again, interrupts it one step later each time, and hands the target over
    /// after each interruption. Returns the number of interruptions, which is the number of steps.
    fn interrupt_at_every_step(
        interruption: Interruption,
        prepare: impl Fn(&FakeTarget),
        operation: impl Fn(&FakeTarget) -> Result<(), TargetError>,
        check: impl Fn(&FakeTarget),
    ) -> usize {
        for steps in 0.. {
            let target = FakeTarget::default();
            prepare(&target);
            target.interrupt_after(steps, interruption);
            let result = operation(&target);
            if target.interruption_is_pending() {
                result.unwrap();
                return steps;
            }
            result.unwrap_err();
            check(&target);
        }
        unreachable!()
    }

    #[test]
    fn fake_fence_works_from_every_half_finished_state() {
        let (_directory, spec) = example_spec();
        let withdraw = |target: &FakeTarget| target.withdraw(&spec.name, &spec.backing_file);
        let check = |target: &FakeTarget| {
            assert_ne!(target.status(&spec).unwrap(), ExportStatus::Complete);
            withdraw(target).unwrap();
            assert_eq!(target.exports(), []);
        };

        let export_steps = interrupt_at_every_step(
            Interruption::Fail,
            |target| target.open_port().unwrap(),
            |target| target.export(&spec),
            check,
        );
        assert_eq!(export_steps, 4);

        let withdraw_steps = interrupt_at_every_step(
            Interruption::Fail,
            |target| {
                target.open_port().unwrap();
                target.export(&spec).unwrap();
            },
            withdraw,
            |target| {
                // The first step has failed, so nothing has happened yet.
                if target.status(&spec).unwrap() != ExportStatus::Complete {
                    check(target);
                }
            },
        );
        assert_eq!(withdraw_steps, 5);
    }

    #[test]
    fn stopped_agent_changes_nothing_until_the_next_one_starts() {
        let (_directory, spec) = example_spec();
        interrupt_at_every_step(
            Interruption::Stop,
            |target| target.open_port().unwrap(),
            |target| target.export(&spec),
            |target| {
                let left_behind = target.exports();
                target.withdraw(&spec.name, &spec.backing_file).unwrap_err();
                target.list().unwrap_err();
                assert_eq!(target.exports(), left_behind);

                target.restart();
                assert!(target.port_is_open().unwrap());
                target.withdraw(&spec.name, &spec.backing_file).unwrap();
                assert_eq!(target.exports(), []);
            },
        );
    }
}
