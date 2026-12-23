//! The sequences of steps that bring a volume to a pod and take it away again.
//!
//! Every function here can be repeated, and it can be interrupted at any step. Run it in a spawned task that owns
//! the volume's lock, see [`super`].

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::fs::StatVfs;
use thiserror::Error;

use super::check::{self, StageAction, StagedDisk};
use super::filesystem::{CheckError, CheckResult, CheckedDisk, GrowError};
use super::helper::HelperError;
use super::machine::Machine;
use super::mounts::{MountEntry, MountOptions};
use super::nvme::{ConnectError, ConnectRequest, DeleteError, Disk, DiskUse, FindDiskError};
use super::step::{self, Step};
use crate::names::{Generation, VolumeId};
use crate::publish_context::PublishContext;

/// Which disk a call wants to see at the staging path.
#[derive(Clone, Debug)]
pub struct StageCall {
    pub attachment: PublishContext,
    pub staging: PathBuf,
    pub options: MountOptions,
}

impl StageCall {
    pub fn volume(&self) -> VolumeId {
        self.attachment.export.volume
    }

    fn generation(&self) -> Generation {
        self.attachment.export.generation
    }
}

#[derive(Clone, Debug)]
pub struct PublishCall {
    /// Kubernetes can leave the stage call out when it believes that the disk is still mounted. So this call has
    /// to be able to do the same work.
    pub stage: StageCall,
    /// The pod's directory.
    pub target: PathBuf,
    pub read_only: bool,
    /// The `fsGroup` of the pod.
    pub group: Option<u32>,
    /// Only one pod may use the volume.
    pub single_target: bool,
}

#[derive(Debug, Error)]
pub enum VolumeError {
    #[error("this node cannot take volumes at the moment: {0}")]
    NodeNotReady(String),
    #[error(
        "only one pod may use this volume, and it is already mounted at {}",
        other_target.display()
    )]
    SecondTarget { other_target: PathBuf },
    #[error("this call comes late: the node already has a newer attachment of the volume than {0}")]
    LateCall(Generation),
    #[error(
        "the disk is gone, most likely because the NAS has restarted. Kubernetes attaches the volume again by \
         itself, which usually takes one to three minutes"
    )]
    DiskGone,
    #[error("the disk that is mounted at {} does not belong to this volume", .0.display())]
    ForeignDisk(PathBuf),
    #[error("the volume is not mounted at {}", .0.display())]
    NotMounted(PathBuf),
    #[error(
        "the disk has no ext4 file system. The NAS formats every volume when it creates it, so its content is \
         damaged or was replaced. This driver never formats a disk again"
    )]
    NoFileSystem,
    #[error("the file system is damaged and has to be repaired by hand: {0}")]
    Damaged(String),
    #[error(
        "the file system has stopped after an error. It can still be read, but nothing reaches the NAS any more, also \
         not what was written shortly before. `ugreen-csi node abandon {0}` in the node plugin's container releases \
         the volume, and the next mount checks and repairs it"
    )]
    FileSystemStopped(VolumeId),
    #[error("the volume is mounted read-only, so its file system cannot grow")]
    ReadOnly,
    #[error(
        "not everything has reached the NAS yet: {source}. If waiting does not help, for example because the NAS never \
         comes back, `ugreen-csi node abandon {volume}` in the node plugin's container gives the unwritten data up"
    )]
    NotWrittenBack {
        volume: VolumeId,
        source: HelperError,
    },
    #[error(
        "something that was written to this volume could not be stored and is lost: {reason}. Waiting does not bring it \
         back. `ugreen-csi node abandon {volume}` in the node plugin's container accepts that and releases the volume"
    )]
    WriteLost { volume: VolumeId, reason: String },
    /// An unmount that waits for the NAS looks the same: its mount has already disappeared from the table.
    #[error(
        "something on this node still has the volume mounted, for example a monitoring pod, or an earlier unmount is \
         still waiting for the NAS. The connection of {disk} stays until that ends. If the NAS never comes back, \
         `ugreen-csi node abandon {volume}` in the node plugin's container gives the unwritten data up"
    )]
    StillInUse { volume: VolumeId, disk: String },
    #[error(transparent)]
    Connect(#[from] ConnectError),
    #[error(transparent)]
    FindDisk(#[from] FindDiskError),
    #[error(transparent)]
    Delete(#[from] DeleteError),
    #[error(transparent)]
    Check(#[from] CheckError),
    #[error(transparent)]
    Grow(#[from] GrowError),
    #[error(transparent)]
    Helper(#[from] HelperError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Makes the staging path show the living disk of the call's attachment.
pub async fn stage(machine: &impl Machine, call: &StageCall) -> Result<(), VolumeError> {
    ensure_staged(machine, call).await?;
    step::before(Step::Answer);
    Ok(())
}

/// Makes the pod's directory show the living disk of the call's attachment. Kubernetes calls this again and again
/// while the pod runs. This is how a pod gets its new disk after the NAS has restarted.
///
/// The pod's directory never loses its mount. Until the new one takes its place in the last step, a dead one stays:
/// in an empty directory, a restarting database would start from nothing.
pub async fn publish(machine: &impl Machine, call: &PublishCall) -> Result<(), VolumeError> {
    let PublishCall {
        stage,
        target,
        read_only,
        group,
        single_target,
    } = call;
    if *single_target && machine.top_mount(target)?.is_none() {
        let other_targets = machine.mounted_elsewhere(stage.volume(), &stage.staging)?;
        if let Some(other_target) = other_targets.into_iter().next() {
            return Err(VolumeError::SecondTarget { other_target });
        }
    }

    let staged = ensure_staged(machine, stage).await?;
    // As long as a disk is mounted anywhere, no other disk gets its number.
    let is_shown = machine
        .top_mount(target)?
        .is_some_and(|mount| mount.device == staged.device);
    if !is_shown {
        ensure_ready(machine)?;
        // Pods that have the volume can go on reading. A new one would only fail at its first write.
        if staged.stopped_after_error {
            return Err(VolumeError::FileSystemStopped(stage.volume()));
        }
        // As in Kubernetes, a pod that may only read changes nothing in the volume.
        if let Some(group) = group
            && !read_only
            && !staged.is_read_only()
        {
            step::before(Step::ApplyGroup);
            machine.apply_group(&staged.mount_point, *group).await?;
        }
        step::before(Step::ShowInPod);
        machine.show_in_pod(&staged, target, *read_only)?;
        tracing::info!(
            volume = %stage.volume(),
            generation = %stage.generation(),
            target = %target.display(),
            "the pod's directory shows the volume"
        );
    }
    step::before(Step::Answer);
    Ok(())
}

/// Returns the staging mount once it shows the living disk of the call's attachment.
async fn ensure_staged(
    machine: &impl Machine,
    call: &StageCall,
) -> Result<MountEntry, VolumeError> {
    let mount = machine.top_mount(&call.staging)?;
    let found = machine.staged_disk(call.volume(), mount.as_ref())?;
    match check::decide(&found, call.generation()) {
        StageAction::Keep => mount.ok_or_else(|| VolumeError::NotMounted(call.staging.clone())),
        StageAction::RejectLateCall => Err(VolumeError::LateCall(call.generation())),
        StageAction::WaitForNewAttachment => Err(match found {
            StagedDisk::Mounted { alive: true, .. } => {
                VolumeError::ForeignDisk(call.staging.clone())
            }
            StagedDisk::Mounted { alive: false, .. } | StagedDisk::NotMounted => {
                VolumeError::DiskGone
            }
        }),
        StageAction::ConnectAndMount => connect_and_mount(machine, call).await,
    }
}

async fn connect_and_mount(
    machine: &impl Machine,
    call: &StageCall,
) -> Result<MountEntry, VolumeError> {
    ensure_ready(machine)?;
    let PublishContext {
        export,
        address,
        port,
        host,
    } = &call.attachment;

    let connections = machine.connections_of(call.volume())?;
    // An interrupted call can have connected a disk without mounting it.
    if connections
        .iter()
        .any(|connection| connection.export.generation > export.generation)
    {
        return Err(VolumeError::LateCall(export.generation));
    }
    for connection in &connections {
        // Only older ones: the NAS has cut them off before it made the call's attachment. So nothing gets lost,
        // even if the connection still tries to come back and its disk is mounted.
        if connection.export.generation < export.generation {
            step::before(Step::DeleteOldConnection);
            machine.delete_connection(connection).await?;
        }
    }

    // By a call that was interrupted, or by unstaging the volume while something else still used it.
    let is_left_over = connections
        .iter()
        .any(|connection| connection.export == *export);

    step::before(Step::Connect);
    machine
        .connect(&ConnectRequest {
            export: *export,
            address: *address,
            port: *port,
            host: host.clone(),
        })
        .await?;
    step::before(Step::FindDisk);
    let disk = machine.find_disk(export).await?;
    step::before(Step::Tune);
    let tuned = machine.tune(&disk).await?;
    step::before(Step::Check);
    let is_still_mounted = is_left_over
        && match disk_use(machine, &disk).await? {
            DiskUse::Busy => true,
            DiskUse::Free | DiskUse::Gone => false,
        };
    let checked = if is_still_mounted {
        CheckedDisk::already_mounted(tuned)
    } else {
        match machine.check(tuned).await? {
            CheckResult::Checked(checked) => checked,
            CheckResult::NoFileSystem => return Err(VolumeError::NoFileSystem),
            CheckResult::Damaged(report) => return Err(VolumeError::Damaged(report)),
        }
    };
    step::before(Step::Record);
    let mount = machine.mount(checked, &call.staging, &call.options).await?;
    tracing::info!(
        volume = %call.volume(),
        generation = %export.generation,
        disk = disk.name,
        "the disk is mounted at the staging path"
    );
    // If this does not succeed, the next call finds a living disk and leaves it alone. The volume then works with
    // its old size, until Kubernetes asks for the new one with `NodeExpandVolume`.
    if !mount.is_read_only() {
        step::before(Step::Grow);
        machine.grow(&disk, None).await?;
    }
    Ok(mount)
}

/// Only in front of changes: what already works on a node goes on, whatever has broken there since.
fn ensure_ready(machine: &impl Machine) -> Result<(), VolumeError> {
    match machine.problem() {
        None => Ok(()),
        Some(problem) => Err(VolumeError::NodeNotReady(problem)),
    }
}

/// Takes the volume out of a pod's directory and removes the directory.
pub async fn unpublish(machine: &impl Machine, target: &Path) -> Result<(), VolumeError> {
    step::before(Step::Unpublish);
    machine.unmount_all(target).await?;
    Ok(machine.remove_directory(target)?)
}

/// Takes the volume off this node. Success means that everything has reached the NAS, or that the disk was gone.
pub async fn unstage(
    machine: &impl Machine,
    volume: VolumeId,
    staging: &Path,
) -> Result<(), VolumeError> {
    write_back(machine, volume, staging).await?;
    // The NAS can also go away after that.
    let explain = |source: HelperError| {
        if matches!(source, HelperError::TimedOut { .. }) {
            VolumeError::NotWrittenBack { volume, source }
        } else {
            VolumeError::Helper(source)
        }
    };
    step::before(Step::Unmount);
    // Also if nothing is mounted there any more: an earlier unmount can still be writing.
    machine.unmount_all(staging).await.map_err(explain)?;
    for disk in machine.disks_of(volume)? {
        step::before(Step::AskForUse);
        match disk_use(machine, &disk).await.map_err(explain)? {
            DiskUse::Busy => {
                return Err(VolumeError::StillInUse {
                    volume,
                    disk: disk.name,
                });
            }
            DiskUse::Free | DiskUse::Gone => {}
        }
    }
    for connection in machine.connections_of(volume)? {
        step::before(Step::DeleteConnection);
        machine.delete_connection(&connection).await?;
    }
    step::before(Step::Forget);
    Ok(machine.forget(volume)?)
}

async fn write_back(
    machine: &impl Machine,
    volume: VolumeId,
    staging: &Path,
) -> Result<(), VolumeError> {
    let living_mount = || -> io::Result<Option<(MountEntry, Option<Generation>)>> {
        let mount = machine.top_mount(staging)?;
        Ok(match machine.staged_disk(volume, mount.as_ref())? {
            StagedDisk::Mounted {
                generation,
                alive: true,
            } => mount.map(|mount| (mount, generation)),
            StagedDisk::Mounted { alive: false, .. } | StagedDisk::NotMounted => None,
        })
    };
    let Some((mount, generation)) = living_mount()? else {
        return Ok(());
    };
    step::before(Step::WriteBack);
    // If something is lost, this notes it before it returns, so nothing below can make the plugin forget it.
    let Err(source) = machine.sync(volume, generation, &mount).await else {
        // This says nothing about what was already found lost.
        return match machine.write_error(volume, &mount) {
            None => Ok(()),
            Some(reason) => Err(VolumeError::WriteLost { volume, reason }),
        };
    };
    tokio::time::sleep(TIME_TO_DISAPPEAR).await;
    let Some((mount, generation)) = living_mount()? else {
        tracing::warn!(%volume, "the disk has disappeared while it was written back: {source}");
        return Ok(());
    };
    if mount.stopped_after_error {
        return Err(VolumeError::FileSystemStopped(volume));
    }
    match (source, generation) {
        (HelperError::WriteLost(reason), Some(_)) => Err(VolumeError::WriteLost { volume, reason }),
        // Nothing is known to be lost, so the next call tries it again.
        (source, _) => Err(VolumeError::NotWrittenBack { volume, source }),
    }
}

/// When a disk disappears, work on it fails a moment before the kernel stops showing it.
const TIME_TO_DISAPPEAR: Duration = Duration::from_secs(1);

async fn disk_use(machine: &impl Machine, disk: &Disk) -> Result<DiskUse, HelperError> {
    let answer = machine.disk_use(disk).await;
    if answer.is_ok() {
        return answer;
    }
    tokio::time::sleep(TIME_TO_DISAPPEAR).await;
    machine.disk_use(disk).await
}

/// Grows the file system to the size of its disk and returns that size.
///
/// Success with `required_bytes` means that the file system has the new size. Kubernetes does not ask again
/// afterwards. `path` is any path at which the volume is mounted.
pub async fn expand(
    machine: &impl Machine,
    volume: VolumeId,
    path: &Path,
    required_bytes: Option<u64>,
) -> Result<u64, VolumeError> {
    let (mount, disk) = living_disk_at(machine, volume, path)?;
    if mount.is_read_only() {
        return Err(VolumeError::ReadOnly);
    }
    for connection in machine.connections_of(volume)? {
        if connection.export == disk.export {
            machine.rescan(&connection)?;
        }
    }
    Ok(machine.grow(&disk, required_bytes).await?)
}

/// How much space the volume has. Changes nothing and needs no lock.
pub async fn statistics(
    machine: &impl Machine,
    volume: VolumeId,
    path: &Path,
) -> Result<StatVfs, VolumeError> {
    living_disk_at(machine, volume, path)?;
    Ok(machine.statistics(path).await?)
}

fn living_disk_at(
    machine: &impl Machine,
    volume: VolumeId,
    path: &Path,
) -> Result<(MountEntry, Disk), VolumeError> {
    let not_mounted = || VolumeError::NotMounted(path.to_path_buf());
    let mount = machine.top_mount(path)?.ok_or_else(not_mounted)?;
    match machine.staged_disk(volume, Some(&mount))? {
        StagedDisk::Mounted {
            generation: Some(_),
            alive: true,
        } => {}
        StagedDisk::Mounted { alive: false, .. } => return Err(VolumeError::DiskGone),
        // Not the same as "not mounted": after that answer, Kubernetes would never ask for the new size again.
        StagedDisk::Mounted {
            generation: None,
            alive: true,
        } => return Err(VolumeError::ForeignDisk(path.to_path_buf())),
        StagedDisk::NotMounted => return Err(not_mounted()),
    }
    let disks = machine.disks_of(volume)?;
    disks
        .into_iter()
        .find(|disk| disk.device == mount.device)
        .map(|disk| (mount, disk))
        .ok_or(VolumeError::DiskGone)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::fake_machine::{FakeMachine, GIBIBYTE, STAGING, UNKNOWN, VOLUME, attachment};
    use crate::node::nvme::ControllerState;

    const POD: &str = "/kubelet/pods/one";
    const OTHER_POD: &str = "/kubelet/pods/two";

    fn stage_call(generation: u64) -> StageCall {
        StageCall {
            attachment: attachment(generation),
            staging: PathBuf::from(STAGING),
            options: MountOptions::parse(&[""; 0]).unwrap(),
        }
    }

    fn publish_call(generation: u64, target: &str) -> PublishCall {
        PublishCall {
            stage: stage_call(generation),
            target: PathBuf::from(target),
            read_only: false,
            group: Some(2000),
            single_target: false,
        }
    }

    /// A volume whose disk has disappeared while a pod used it.
    fn with_dead_disk(generation: u64, pods: &[&str]) -> FakeMachine {
        let machine = FakeMachine::with_volume(generation, pods);
        machine.state().connections.clear();
        machine
    }

    const STAGE_STEPS: [&str; 6] = ["connect 1", "find-disk", "tune", "check", "mount 1", "grow"];

    #[tokio::test]
    async fn the_group_is_applied_before_the_pod_sees_the_volume() {
        let machine = FakeMachine::default();
        publish(&machine, &publish_call(1, POD)).await.unwrap();
        let last_steps = [
            "group 2000 at /kubelet/staging",
            "show at /kubelet/pods/one",
        ];
        assert_eq!(machine.done(), [&STAGE_STEPS[..], &last_steps].concat());
        assert_eq!(machine.shown_at(POD), Some((1, true)));
    }

    #[tokio::test]
    async fn a_staged_volume_is_only_shown() {
        let machine = FakeMachine::default();
        stage(&machine, &stage_call(1)).await.unwrap();
        assert_eq!(machine.done(), STAGE_STEPS);
        publish(&machine, &publish_call(1, POD)).await.unwrap();
        assert_eq!(
            machine.done(),
            [
                "group 2000 at /kubelet/staging",
                "show at /kubelet/pods/one"
            ]
        );
    }

    /// Kubernetes repeats this call all the time while a pod runs.
    #[tokio::test]
    async fn repeated_calls_leave_a_living_disk_alone() {
        let machine = FakeMachine::with_volume(1, &[POD]);
        stage(&machine, &stage_call(1)).await.unwrap();
        publish(&machine, &publish_call(1, POD)).await.unwrap();
        // The NAS is away, and the kernel tries to reach it again.
        machine.state().connections[0].1 = ControllerState::Connecting;
        publish(&machine, &publish_call(1, POD)).await.unwrap();
        // Something else on the node has broken since.
        machine.state().problem = Some("no firewall".to_string());
        stage(&machine, &stage_call(1)).await.unwrap();
        publish(&machine, &publish_call(1, POD)).await.unwrap();
        assert_eq!(machine.done(), [""; 0]);
    }

    #[tokio::test]
    async fn a_dead_disk_is_replaced_when_there_is_a_new_attachment() {
        let machine = with_dead_disk(1, &[POD]);
        let error = publish(&machine, &publish_call(1, POD)).await.unwrap_err();
        assert!(matches!(error, VolumeError::DiskGone), "{error}");
        assert_eq!(machine.done(), [""; 0]);

        publish(&machine, &publish_call(2, POD)).await.unwrap();
        let done = machine.done();
        assert_eq!(done.first().unwrap(), "connect 2");
        assert_eq!(done.last().unwrap(), "show at /kubelet/pods/one");
        assert_eq!(machine.shown_at(STAGING), Some((2, true)));
        assert_eq!(machine.shown_at(POD), Some((2, true)));
    }

    /// The NAS has already cut this connection off, but the node has not noticed.
    #[tokio::test]
    async fn an_older_connection_is_deleted_before_the_new_one_is_made() {
        for state in [ControllerState::Live, ControllerState::Connecting] {
            let machine = FakeMachine::with_volume(1, &[POD]);
            machine.state().connections[0].1 = state;
            publish(&machine, &publish_call(2, POD)).await.unwrap();
            assert_eq!(machine.done()[..2], ["delete 1", "connect 2"]);
            assert_eq!(machine.shown_at(POD), Some((2, true)));
        }
    }

    #[tokio::test]
    async fn a_connection_that_cannot_be_deleted_stops_the_repair() {
        let machine = FakeMachine::with_volume(1, &[POD]);
        machine.state().fails_at = Some("delete 1");
        publish(&machine, &publish_call(2, POD)).await.unwrap_err();
        assert_eq!(machine.done(), ["delete 1"]);
    }

    #[tokio::test]
    async fn a_late_call_changes_nothing() {
        let mounted = FakeMachine::with_volume(2, &[POD]);
        let dead = with_dead_disk(2, &[POD]);
        // A newer call was interrupted before it mounted its disk.
        let only_connected = FakeMachine::with_volume(2, &[]);
        only_connected.state().mounts.clear();
        for machine in [mounted, dead, only_connected] {
            for error in [
                stage(&machine, &stage_call(1)).await.unwrap_err(),
                publish(&machine, &publish_call(1, POD)).await.unwrap_err(),
            ] {
                assert!(matches!(error, VolumeError::LateCall(_)), "{error}");
            }
            assert_eq!(machine.done(), [""; 0]);
        }
    }

    /// In an empty directory, a restarting database would start from nothing.
    #[tokio::test]
    async fn after_a_failed_step_the_dead_mount_is_still_there() {
        let steps = [
            "connect",
            "find-disk",
            "tune",
            "check",
            "mount",
            "grow",
            "group",
            "show",
        ];
        for step in steps {
            let machine = with_dead_disk(1, &[POD]);
            machine.state().fails_at = Some(step);
            publish(&machine, &publish_call(2, POD)).await.unwrap_err();
            assert!(machine.done().last().unwrap().starts_with(step), "{step}");
            assert_eq!(machine.shown_at(POD), Some((1, false)), "{step}");

            // The next call completes the work.
            machine.state().fails_at = None;
            publish(&machine, &publish_call(2, POD)).await.unwrap();
            assert_eq!(machine.shown_at(POD), Some((2, true)), "{step}");
            assert_eq!(machine.done().last().unwrap(), "show at /kubelet/pods/one");
        }
    }

    /// Connected by a call that was interrupted before it mounted the disk.
    #[tokio::test]
    async fn a_disk_that_was_only_connected_is_checked() {
        let machine = FakeMachine::with_volume(1, &[]);
        machine.state().mounts.clear();
        stage(&machine, &stage_call(1)).await.unwrap();
        assert_eq!(
            machine.done(),
            [
                "connect 1",
                "find-disk",
                "tune",
                "ask-for-use 1",
                "check",
                "mount 1",
                "grow"
            ]
        );
    }

    /// `e2fsck` refuses a disk that is mounted anywhere.
    #[tokio::test]
    async fn a_disk_that_is_still_mounted_elsewhere_is_mounted_again_without_a_check() {
        // A monitoring pod keeps the volume mounted after it was unstaged.
        let used_by_others = FakeMachine::with_volume(1, &[]);
        used_by_others.state().used_by_others = true;
        let error = unstage_volume(&used_by_others).await.unwrap_err();
        assert!(matches!(error, VolumeError::StillInUse { .. }), "{error}");
        // Only the staging mount is gone.
        let used_by_pod = FakeMachine::with_volume(1, &[OTHER_POD]);
        used_by_pod.state().mounts.remove(0);

        for machine in [used_by_others, used_by_pod] {
            assert_eq!(machine.shown_at(STAGING), None);
            machine.done();
            stage(&machine, &stage_call(1)).await.unwrap();
            assert_eq!(
                machine.done(),
                [
                    "connect 1",
                    "find-disk",
                    "tune",
                    "ask-for-use 1",
                    "mount 1",
                    "grow"
                ]
            );
            publish(&machine, &publish_call(1, POD)).await.unwrap();
            assert_eq!(machine.shown_at(POD), Some((1, true)));
        }
    }

    fn with_unknown_disk(is_alive: bool) -> FakeMachine {
        let machine = FakeMachine::default();
        {
            let mut state = machine.state();
            state.unknown_disk_is_alive = is_alive;
            for path in [STAGING, POD] {
                state.mounts.push((PathBuf::from(path), UNKNOWN));
            }
        }
        machine
    }

    #[tokio::test]
    async fn the_living_disk_of_somebody_else_stays_where_it_is() {
        let machine = with_unknown_disk(true);
        let call = publish_call(1, POD);
        for error in [
            stage(&machine, &call.stage).await.unwrap_err(),
            publish(&machine, &call).await.unwrap_err(),
            expand(&machine, VOLUME, Path::new(STAGING), None)
                .await
                .unwrap_err(),
            statistics(&machine, VOLUME, Path::new(POD))
                .await
                .map(drop)
                .unwrap_err(),
        ] {
            assert!(matches!(error, VolumeError::ForeignDisk(_)), "{error}");
        }
        assert_eq!(machine.done(), [""; 0]);

        // Unstaging takes away whatever is at the staging path. Nothing of it gets lost.
        unstage_volume(&machine).await.unwrap();
        assert_eq!(
            machine.done(),
            [
                "sync /kubelet/staging",
                "unmount /kubelet/staging",
                "forget"
            ]
        );
    }

    #[tokio::test]
    async fn a_dead_disk_without_a_record_is_replaced() {
        let machine = with_unknown_disk(false);
        publish(&machine, &publish_call(1, POD)).await.unwrap();
        assert_eq!(machine.done()[..6], STAGE_STEPS);
        for path in [STAGING, POD] {
            assert_eq!(machine.shown_at(path), Some((1, true)));
        }

        let machine = with_unknown_disk(false);
        unstage_volume(&machine).await.unwrap();
        assert_eq!(machine.done(), ["unmount /kubelet/staging", "forget"]);
    }

    #[tokio::test]
    async fn a_disk_without_a_healthy_file_system_is_not_mounted() {
        for (result, expected) in [
            (CheckResult::NoFileSystem, "has no ext4 file system"),
            (
                CheckResult::Damaged("RUN fsck MANUALLY".to_string()),
                "repaired by hand: RUN fsck MANUALLY",
            ),
        ] {
            let machine = FakeMachine::default();
            machine.state().check_result = Some(result);
            let error = stage(&machine, &stage_call(1)).await.unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert_eq!(machine.done().last().unwrap(), "check");
            assert_eq!(machine.shown_at(STAGING), None);
        }
    }

    #[tokio::test]
    async fn a_node_with_a_problem_takes_no_volume() {
        let staged = FakeMachine::with_volume(1, &[]);
        for machine in [FakeMachine::default(), staged] {
            machine.state().problem = Some("no firewall".to_string());
            let error = publish(&machine, &publish_call(1, POD)).await.unwrap_err();
            assert!(error.to_string().contains("no firewall"), "{error}");
            assert_eq!(machine.done(), [""; 0]);
        }
    }

    #[tokio::test]
    async fn a_read_only_mount_is_neither_grown_nor_given_to_a_group() {
        let machine = FakeMachine::default();
        machine.state().mounted_read_only = true;
        publish(&machine, &publish_call(1, POD)).await.unwrap();
        assert_eq!(
            machine.done(),
            [&STAGE_STEPS[..5], &["show at /kubelet/pods/one"]].concat()
        );
        let error = expand(&machine, VOLUME, Path::new(STAGING), Some(GIBIBYTE))
            .await
            .unwrap_err();
        assert!(matches!(error, VolumeError::ReadOnly), "{error}");
    }

    #[tokio::test]
    async fn a_pod_that_only_reads_changes_nothing_in_the_volume() {
        let machine = FakeMachine::with_volume(1, &[]);
        let call = PublishCall {
            read_only: true,
            ..publish_call(1, POD)
        };
        publish(&machine, &call).await.unwrap();
        assert_eq!(machine.done(), ["show at /kubelet/pods/one read-only"]);
    }

    #[tokio::test]
    async fn a_second_pod_is_refused_only_where_one_is_allowed() {
        let single = |generation, target| PublishCall {
            single_target: true,
            ..publish_call(generation, target)
        };
        let machine = FakeMachine::with_volume(1, &[POD]);
        // The refusal comes first, also when the call has a new attachment.
        for generation in [1, 2] {
            let error = publish(&machine, &single(generation, OTHER_POD))
                .await
                .unwrap_err();
            assert!(
                matches!(&error, VolumeError::SecondTarget { other_target } if other_target == Path::new(POD)),
                "{error}"
            );
        }
        assert_eq!(machine.done(), [""; 0]);

        // The pod that has the volume keeps getting it.
        publish(&machine, &single(1, POD)).await.unwrap();
        publish(&machine, &single(2, POD)).await.unwrap();
        assert_eq!(machine.shown_at(POD), Some((2, true)));
        // Another access mode allows two.
        publish(&machine, &publish_call(2, OTHER_POD))
            .await
            .unwrap();
        assert_eq!(machine.shown_at(OTHER_POD), Some((2, true)));
    }

    #[tokio::test]
    async fn unpublishing_leaves_the_staging_mount_alone() {
        let machine = FakeMachine::with_volume(1, &[POD]);
        unpublish(&machine, Path::new(POD)).await.unwrap();
        assert_eq!(
            machine.done(),
            ["unmount /kubelet/pods/one", "remove /kubelet/pods/one"]
        );
        assert_eq!(machine.shown_at(STAGING), Some((1, true)));
    }

    async fn unstage_volume(machine: &FakeMachine) -> Result<(), VolumeError> {
        unstage(machine, VOLUME, Path::new(STAGING)).await
    }

    #[tokio::test]
    async fn unstaging_writes_back_before_it_deletes_the_connection() {
        let machine = FakeMachine::with_volume(1, &[]);
        unstage_volume(&machine).await.unwrap();
        assert_eq!(
            machine.done(),
            [
                "sync /kubelet/staging",
                "unmount /kubelet/staging",
                "ask-for-use 1",
                "delete 1",
                "forget"
            ]
        );
        // Again, with nothing left to do. The unmount of an earlier call could still be running.
        unstage_volume(&machine).await.unwrap();
        assert_eq!(machine.done(), ["unmount /kubelet/staging", "forget"]);
    }

    #[tokio::test]
    async fn unstaging_skips_a_missing_disk() {
        let machine = with_dead_disk(1, &[]);
        unstage_volume(&machine).await.unwrap();
        assert_eq!(machine.done(), ["unmount /kubelet/staging", "forget"]);
    }

    #[tokio::test]
    async fn a_disk_that_disappears_while_unstaging_counts_as_gone() {
        for step in ["sync", "ask-for-use"] {
            let machine = FakeMachine::with_volume(1, &[]);
            machine.state().disk_vanishes_at = Some(step);
            unstage_volume(&machine).await.unwrap();
            let done = machine.done();
            assert!(done.iter().any(|step_done| step_done.starts_with(step)));
            assert_eq!(done.last().unwrap(), "forget");
            assert_eq!(machine.shown_at(STAGING), None);
        }
    }

    #[tokio::test]
    async fn unstaging_stops_at_a_busy_disk() {
        let machine = FakeMachine::with_volume(1, &[]);
        machine.state().used_by_others = true;
        let error = unstage_volume(&machine).await.unwrap_err();
        assert!(matches!(error, VolumeError::StillInUse { .. }), "{error}");
        // Without any mount, it can also be an unmount of an earlier plugin that waits for the NAS.
        assert_eq!(machine.shown_at(STAGING), None);
        assert!(names_abandon(&error), "{error}");
        assert_eq!(machine.done().last().unwrap(), "ask-for-use 1");

        machine.state().used_by_others = false;
        unstage_volume(&machine).await.unwrap();
        assert_eq!(machine.done()[1..], ["ask-for-use 1", "delete 1", "forget"]);
    }

    #[tokio::test]
    async fn unstaging_never_gives_unwritten_data_up() {
        for step in ["sync", "unmount", "ask-for-use"] {
            let machine = FakeMachine::with_volume(1, &[]);
            machine.state().fails_at = Some(step);
            unstage_volume(&machine).await.unwrap_err();
            let done = machine.done();
            assert!(done.last().unwrap().starts_with(step), "{done:?}");
            assert_eq!(machine.state().connections.len(), 1);
        }
    }

    const LOST: &str = "cannot write back: Input/output error";

    /// The volume stays, and the message says why and what a person can do.
    async fn expect_write_lost(machine: &FakeMachine) {
        let error = unstage_volume(machine).await.unwrap_err();
        assert!(
            matches!(&error, VolumeError::WriteLost { reason, .. } if reason == LOST),
            "{error}"
        );
        assert!(names_abandon(&error), "{error}");
        assert_eq!(machine.state().connections.len(), 1);
        assert_eq!(machine.shown_at(STAGING), Some((1, true)));
    }

    fn names_abandon(error: &VolumeError) -> bool {
        error
            .to_string()
            .contains(&format!("node abandon {VOLUME}"))
    }

    /// The kernel tells only once that something is lost.
    #[tokio::test]
    async fn a_lost_write_is_not_forgotten() {
        let mut machine = FakeMachine::with_volume(1, &[]);
        machine.state().lost_write = Some(LOST);
        expect_write_lost(&machine).await;
        expect_write_lost(&machine).await;
        // Another pod has the volume in between.
        publish(&machine, &publish_call(1, POD)).await.unwrap();
        unpublish(&machine, Path::new(POD)).await.unwrap();
        machine.restart_plugin();
        machine.done();
        expect_write_lost(&machine).await;
        // What was written since then is not lost as well.
        assert_eq!(machine.done(), ["sync /kubelet/staging"]);

        // Once the disk is gone, or replaced, there is nothing left to give up.
        publish(&machine, &publish_call(2, POD)).await.unwrap();
        unpublish(&machine, Path::new(POD)).await.unwrap();
        unstage_volume(&machine).await.unwrap();
    }

    /// The node's own disk can be full or read-only.
    #[tokio::test]
    async fn a_lost_write_that_cannot_be_stored_is_not_forgotten() {
        let mut machine = FakeMachine::with_volume(1, &[]);
        let records = machine.plugin_directory.path().join("volumes");
        std::fs::remove_dir(&records).unwrap();
        machine.state().lost_write = Some(LOST);
        for _ in 0..3 {
            expect_write_lost(&machine).await;
        }
        // Every call tries again to store it.
        std::fs::create_dir(&records).unwrap();
        expect_write_lost(&machine).await;
        machine.restart_plugin();
        expect_write_lost(&machine).await;
    }

    #[tokio::test]
    async fn a_lost_write_is_not_forgotten_if_the_call_has_already_given_up() {
        let mut machine = FakeMachine::with_volume(1, &[]);
        machine.state().hangs_at = Some("sync");
        let error = unstage_volume(&machine).await.unwrap_err();
        assert!(
            matches!(error, VolumeError::NotWrittenBack { .. }),
            "{error}"
        );
        let write_back = machine.state().unfinished_sync.take().unwrap();
        write_back.note_lost_write(LOST);
        // No call has asked for it before the plugin ends.
        machine.restart_plugin();
        machine.state().hangs_at = None;
        expect_write_lost(&machine).await;
    }

    #[tokio::test]
    async fn a_lost_write_is_not_forgotten_if_the_plugin_ends_during_the_call() {
        let mut machine = FakeMachine::with_volume(1, &[]);
        machine.state().lost_write = Some(LOST);
        let call = unstage_volume(&machine);
        tokio::time::timeout(TIME_TO_DISAPPEAR / 5, call)
            .await
            .unwrap_err();
        machine.restart_plugin();
        expect_write_lost(&machine).await;
    }

    /// Somebody has killed the process that writes back, or it could not even begin. Nothing is lost.
    #[tokio::test]
    async fn a_write_back_that_did_not_work_is_repeated() {
        let machine = FakeMachine::with_volume(1, &[]);
        machine.state().fails_at = Some("sync");
        for _ in 0..2 {
            let error = unstage_volume(&machine).await.unwrap_err();
            assert!(
                matches!(error, VolumeError::NotWrittenBack { .. }),
                "{error}"
            );
            assert!(names_abandon(&error), "{error}");
            assert_eq!(machine.state().connections.len(), 1);
        }
        machine.state().fails_at = None;
        unstage_volume(&machine).await.unwrap();
    }

    #[tokio::test]
    async fn unstaging_waits_for_the_nas_and_says_what_to_do_without_it() {
        for step in ["sync", "unmount"] {
            let machine = FakeMachine::with_volume(1, &[]);
            machine.state().hangs_at = Some(step);
            for _ in 0..3 {
                let error = unstage_volume(&machine).await.unwrap_err();
                assert!(
                    matches!(error, VolumeError::NotWrittenBack { .. }),
                    "{error}"
                );
                assert!(names_abandon(&error), "{error}");
                assert!(machine.done().last().unwrap().starts_with(step));
            }
            // Nothing is lost, so nobody has to give anything up.
            machine.state().hangs_at = None;
            unstage_volume(&machine).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_file_system_that_has_stopped_is_not_unstaged() {
        let machine = FakeMachine::with_volume(1, &[]);
        machine.state().stopped_after_error = true;
        machine.state().fails_at = Some("sync");
        let error = unstage_volume(&machine).await.unwrap_err();
        assert!(
            matches!(error, VolumeError::FileSystemStopped(VOLUME)),
            "{error}"
        );
        assert_eq!(machine.done(), ["sync /kubelet/staging"]);
        // Once its disk is gone, there is nothing left to wait for.
        let machine = with_dead_disk(1, &[]);
        machine.state().stopped_after_error = true;
        unstage_volume(&machine).await.unwrap();
    }

    #[tokio::test]
    async fn a_file_system_that_has_stopped_is_shown_to_no_further_pod() {
        let machine = FakeMachine::with_volume(1, &[POD]);
        machine.state().stopped_after_error = true;
        let error = publish(&machine, &publish_call(1, OTHER_POD))
            .await
            .unwrap_err();
        assert!(
            matches!(error, VolumeError::FileSystemStopped(VOLUME)),
            "{error}"
        );
        publish(&machine, &publish_call(1, POD)).await.unwrap();
        assert_eq!(machine.done(), [""; 0]);
    }

    #[tokio::test]
    async fn growing_succeeds_only_with_the_new_size() {
        let machine = FakeMachine::with_volume(1, &[POD]);
        let grow_to = |bytes| expand(&machine, VOLUME, Path::new(STAGING), Some(bytes));
        // The NAS has not told the node yet.
        let error = grow_to(2 * GIBIBYTE).await.unwrap_err();
        assert!(matches!(error, VolumeError::Grow(_)), "{error}");
        assert_eq!(machine.done(), ["rescan 1", "grow"]);
        assert_eq!(machine.state().file_system_bytes, GIBIBYTE);

        machine.state().disk_bytes = 3 * GIBIBYTE;
        machine.state().fails_at = Some("grow");
        grow_to(2 * GIBIBYTE).await.unwrap_err();
        machine.state().fails_at = Some("rescan");
        grow_to(2 * GIBIBYTE).await.unwrap_err();
        machine.state().fails_at = None;
        assert_eq!(grow_to(2 * GIBIBYTE).await.unwrap(), 3 * GIBIBYTE);
        assert_eq!(machine.state().file_system_bytes, 3 * GIBIBYTE);
    }

    #[tokio::test]
    async fn only_a_mounted_living_disk_can_be_asked_or_grown() {
        let dead = with_dead_disk(1, &[]);
        let not_mounted = FakeMachine::default();
        for (machine, is_expected) in [
            (
                dead,
                (|error| matches!(error, VolumeError::DiskGone)) as fn(&VolumeError) -> bool,
            ),
            (not_mounted, |error| {
                matches!(error, VolumeError::NotMounted(_))
            }),
        ] {
            let staging = Path::new(STAGING);
            let growing = expand(&machine, VOLUME, staging, None).await.unwrap_err();
            let asking = statistics(&machine, VOLUME, staging)
                .await
                .map(drop)
                .unwrap_err();
            assert!(is_expected(&growing), "{growing}");
            assert!(is_expected(&asking), "{asking}");
            assert_eq!(machine.done(), [""; 0]);
        }
    }
}
