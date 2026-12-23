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
use super::nvme::{
    ConnectError, ConnectRequest, ControllerState, DeleteError, Disk, DiskUse, FindDiskError,
};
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
        "not everything has reached the NAS yet: {reason}. If waiting does not help, for example because the NAS never \
         comes back, `ugreen-csi node abandon {volume}` in the node plugin's container gives the unwritten data up"
    )]
    NotWrittenBack { volume: VolumeId, reason: String },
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
        StageAction::Keep => {
            let export = &call.attachment.export;
            machine.restore_request_timeout(export).await?;
            mount.ok_or_else(|| VolumeError::NotMounted(call.staging.clone()))
        }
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

/// Takes the volume out of a pod's directory and removes the directory. Success means that everything has reached the
/// NAS, or that the disk was gone.
///
/// It cannot leave the writing to [`unstage`]: after a restart, the kubelet knows only the volumes that it finds in the
/// directories of pods. It would never ask for [`unstage`] again, and Kubernetes would detach the volume.
pub async fn unpublish(
    machine: &impl Machine,
    volume: VolumeId,
    target: &Path,
) -> Result<(), VolumeError> {
    let path = path_to_write_back(machine, volume, target)?;
    write_back(machine, volume, &path).await?;
    step::before(Step::Unpublish);
    let unmounting = machine.unmount_all(target).await;
    unmounting.map_err(|source| explain_waiting(volume, source))?;
    Ok(machine.remove_directory(target)?)
}

/// Where the disk of a pod can be reached: at the staging path, so that this call and [`unstage`] wait for the same
/// process, or else in the pod's own directory, for example because the staging path already shows a newer disk.
fn path_to_write_back(
    machine: &impl Machine,
    volume: VolumeId,
    target: &Path,
) -> Result<PathBuf, VolumeError> {
    let own_directory = target.to_path_buf();
    let layers = machine.disks_at(target)?;
    let disks = machine.disks_of(volume)?;
    let Some(disk) = disks.iter().find(|disk| layers.contains(&disk.device)) else {
        // It is gone, or was never there.
        return Ok(own_directory);
    };
    let candidates = machine.staging_path(volume).into_iter();
    for path in candidates.chain([own_directory]) {
        let top = machine.top_mount(&path)?;
        if top.is_some_and(|mount| mount.device == disk.device) {
            return Ok(path);
        }
    }
    // Somebody has mounted something else over it, and unmounting would take both away.
    Err(VolumeError::ForeignDisk(target.to_path_buf()))
}

/// The NAS can also go away when everything has been written back. What waits for it then, a person can end.
fn explain_waiting(volume: VolumeId, source: HelperError) -> VolumeError {
    if matches!(source, HelperError::TimedOut { .. }) {
        let reason = source.to_string();
        VolumeError::NotWrittenBack { volume, reason }
    } else {
        VolumeError::Helper(source)
    }
}

/// Takes the volume off this node. Success means that everything has reached the NAS, or that the disk was gone.
pub async fn unstage(
    machine: &impl Machine,
    volume: VolumeId,
    staging: &Path,
) -> Result<(), VolumeError> {
    write_back(machine, volume, staging).await?;
    let explain = |source| explain_waiting(volume, source);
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

/// Writes back the disk that is mounted at `path`. If it is dead, or none is mounted, there is nothing to do.
async fn write_back(
    machine: &impl Machine,
    volume: VolumeId,
    path: &Path,
) -> Result<(), VolumeError> {
    restore_request_timeouts(machine, volume).await;
    let living_mount = || -> io::Result<Option<(MountEntry, Option<Generation>)>> {
        let mount = machine.top_mount(path)?;
        Ok(match machine.staged_disk(volume, mount.as_ref())? {
            StagedDisk::Mounted {
                generation,
                alive: true,
            } => mount.map(|mount| (mount, generation)),
            StagedDisk::Mounted { alive: false, .. } | StagedDisk::NotMounted => None,
        })
    };
    let Some((mount, generation)) = living_mount()? else {
        if machine.top_mount(path)?.is_some() {
            // Perhaps there was nothing, but nobody has asked the kernel in time.
            tracing::warn!(%volume, "the disk is gone. Whatever had not reached the NAS before that is lost");
        }
        return Ok(());
    };
    // The kernel writes everything back by itself as soon as the connection is there again. Asking before that would
    // only leave a process behind that nobody can end. This comes before a write that is known to be lost: the message
    // for that names the command that would also give up what can still arrive.
    if is_connection_down(machine, volume, generation)? {
        let reason = "the connection to the NAS is down".to_string();
        return Err(VolumeError::NotWrittenBack { volume, reason });
    }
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
        (source, _) => Err(VolumeError::NotWrittenBack {
            volume,
            reason: source.to_string(),
        }),
    }
}

/// Whether the kernel is trying to restore the connection of the disk with this generation. A connection that is missing
/// is not down: then the disk is just disappearing.
fn is_connection_down(
    machine: &impl Machine,
    volume: VolumeId,
    generation: Option<Generation>,
) -> io::Result<bool> {
    let connections = machine.connections_of(volume)?;
    Ok(connections.iter().any(|connection| {
        Some(connection.export.generation) == generation
            && connection.state != ControllerState::Live
    }))
}

/// When a disk disappears, work on it fails a moment before the kernel stops showing it.
const TIME_TO_DISAPPEAR: Duration = Duration::from_secs(1);

/// Before the volume is written back, which can take long. This never fails: if there is something to write back, the
/// attempt says better what is wrong, and otherwise nothing is.
async fn restore_request_timeouts(machine: &impl Machine, volume: VolumeId) {
    let connections = machine.connections_of(volume).unwrap_or_else(|error| {
        tracing::warn!(%volume, "{error}");
        Vec::new()
    });
    for connection in connections {
        if connection.state.is_alive()
            && let Err(error) = machine.restore_request_timeout(&connection.export).await
        {
            tracing::warn!(%volume, "{error}");
        }
    }
}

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
        // Not the same as "not mounted": the message names the place where a person has to remove the other mount.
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
    use crate::node::fake_machine::{
        FakeMachine, GIBIBYTE, STAGING, State, UNKNOWN, VOLUME, attachment,
    };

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

    /// Somebody has interrupted `node abandon`, and the volume stays in use.
    #[tokio::test]
    async fn requests_get_their_time_back_when_the_connection_stays() {
        const RESTORED: &str = "restore-request-timeout 1";
        let shortened = |pods, fails_at| {
            let machine = FakeMachine::with_volume(1, pods);
            machine.state().request_timeout_is_short = true;
            machine.state().fails_at = fails_at;
            machine
        };
        let machine = shortened(&[], None);
        stage(&machine, &stage_call(1)).await.unwrap();
        assert_eq!(machine.done(), [RESTORED]);

        let machine = shortened(&[POD], Some(RESTORED));
        publish(&machine, &publish_call(1, POD)).await.unwrap_err();
        machine.state().fails_at = None;
        publish(&machine, &publish_call(1, POD)).await.unwrap();
        publish(&machine, &publish_call(1, POD)).await.unwrap();
        assert_eq!(machine.done(), [RESTORED; 2]);

        // Writing back can take long as well.
        let machine = shortened(&[], Some("sync"));
        unstage_volume(&machine).await.unwrap_err();
        assert_eq!(machine.done(), [RESTORED, "sync /kubelet/staging"]);
        let machine = shortened(&[POD], Some("sync"));
        unpublish_volume(&machine).await.unwrap_err();
        assert_eq!(machine.done(), [RESTORED, "sync /kubelet/staging"]);
        // Without the time limit, the volume can still leave the node.
        let machine = shortened(&[], Some(RESTORED));
        unstage_volume(&machine).await.unwrap();
        assert_eq!(machine.done().last().unwrap(), "forget");
    }

    /// After a restart of a node whose kernel has not loaded `nvme_tcp`.
    #[tokio::test]
    async fn an_empty_directory_can_go_although_the_connections_cannot_be_listed() {
        let machine = FakeMachine::default();
        machine.state().hides_connections = true;
        unpublish_volume(&machine).await.unwrap();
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

    async fn unpublish_volume(machine: &FakeMachine) -> Result<(), VolumeError> {
        unpublish(machine, VOLUME, Path::new(POD)).await
    }

    const UNPUBLISH_STEPS: [&str; 3] = [
        "sync /kubelet/staging",
        "unmount /kubelet/pods/one",
        "remove /kubelet/pods/one",
    ];

    /// A kubelet that restarts afterwards has forgotten the volume, and Kubernetes detaches it. So nothing may be left
    /// to write.
    #[tokio::test]
    async fn unpublishing_writes_back_first_and_leaves_the_staging_mount_alone() {
        let machine = FakeMachine::with_volume(1, &[POD, OTHER_POD]);
        unpublish_volume(&machine).await.unwrap();
        assert_eq!(machine.done(), UNPUBLISH_STEPS);
        assert_eq!(machine.shown_at(STAGING), Some((1, true)));
        assert_eq!(machine.shown_at(OTHER_POD), Some((1, true)));
        // Again, with nothing left to do.
        unpublish_volume(&machine).await.unwrap();
        assert_eq!(machine.done(), UNPUBLISH_STEPS[1..]);
    }

    /// What keeps a volume from being written back, and the error for it.
    type Obstacle = (fn(&mut State), fn(&VolumeError) -> bool);

    #[tokio::test]
    async fn a_pod_keeps_its_directory_until_everything_has_reached_the_nas() {
        let not_written_back =
            |error: &VolumeError| matches!(error, VolumeError::NotWrittenBack { .. });
        let obstacles: [Obstacle; 5] = [
            (|state| state.hangs_at = Some("sync"), not_written_back),
            (|state| state.fails_at = Some("sync"), not_written_back),
            (
                |state| state.connections[0].1 = ControllerState::Connecting,
                not_written_back,
            ),
            (
                |state| state.lost_write = Some(LOST),
                |error| matches!(error, VolumeError::WriteLost { .. }),
            ),
            (
                |state| {
                    state.stopped_after_error = true;
                    state.fails_at = Some("sync");
                },
                |error| matches!(error, VolumeError::FileSystemStopped(_)),
            ),
        ];
        for (put_in_the_way, is_expected) in obstacles {
            let machine = FakeMachine::with_volume(1, &[POD]);
            put_in_the_way(&mut machine.state());
            for _ in 0..2 {
                let error = unpublish_volume(&machine).await.unwrap_err();
                assert!(is_expected(&error), "{error}");
                assert!(names_abandon(&error), "{error}");
            }
            assert_eq!(machine.shown_at(POD), Some((1, true)));
            assert!(
                !machine.done().iter().any(|step| step.contains(POD)),
                "the pod's directory was touched"
            );
            // `node abandon` deletes the connection, and a restart of the NAS has the same effect.
            machine.state().connections.clear();
            unpublish_volume(&machine).await.unwrap();
            assert_eq!(machine.shown_at(POD), None);
        }
    }

    #[tokio::test]
    async fn a_pod_whose_disk_is_gone_can_go() {
        let machine = with_dead_disk(1, &[POD]);
        unpublish_volume(&machine).await.unwrap();
        assert_eq!(machine.done(), UNPUBLISH_STEPS[1..]);

        let machine = FakeMachine::with_volume(1, &[POD]);
        machine.state().disk_vanishes_at = Some("sync");
        unpublish_volume(&machine).await.unwrap();
        assert_eq!(machine.done(), UNPUBLISH_STEPS);
        assert_eq!(machine.shown_at(POD), None);
    }

    /// Another pod has already got the new disk, which has nothing to do with what this one has written.
    #[tokio::test]
    async fn a_pod_with_an_old_disk_does_not_wait_for_the_new_one() {
        let machine = with_dead_disk(1, &[POD, OTHER_POD]);
        publish(&machine, &publish_call(2, OTHER_POD))
            .await
            .unwrap();
        machine.done();
        machine.state().hangs_at = Some("sync");
        unpublish_volume(&machine).await.unwrap();
        assert_eq!(machine.done(), UNPUBLISH_STEPS[1..]);
        assert_eq!(machine.shown_at(OTHER_POD), Some((2, true)));
    }

    /// Without the staging path, the pod's directory shows the same file system.
    #[tokio::test]
    async fn a_pod_is_written_back_also_without_a_staging_mount_or_a_record() {
        for is_record_lost in [true, false] {
            let machine = FakeMachine::with_volume(1, &[POD]);
            if is_record_lost {
                std::fs::remove_dir_all(machine.plugin_directory.path().join("volumes")).unwrap();
            } else {
                machine.unmount_all(Path::new(STAGING)).await.unwrap();
                machine.done();
            }
            machine.state().hangs_at = Some("sync");
            expect_not_written_back(&machine).await;
            assert_eq!(machine.shown_at(POD), Some((1, true)));
            assert_eq!(machine.done(), ["sync /kubelet/pods/one"]);
            // If the pod has the last mount of the disk, its unmount can wait for the NAS as well.
            machine.state().hangs_at = Some("unmount");
            for _ in 0..2 {
                expect_not_written_back(&machine).await;
                assert_eq!(machine.done().last().unwrap(), UNPUBLISH_STEPS[1]);
            }
            machine.state().hangs_at = None;
            unpublish_volume(&machine).await.unwrap();
            assert_eq!(machine.done(), UNPUBLISH_STEPS[1..]);
        }
    }

    async fn expect_not_written_back(machine: &FakeMachine) {
        let error = unpublish_volume(machine).await.unwrap_err();
        assert!(
            matches!(error, VolumeError::NotWrittenBack { .. }),
            "{error}"
        );
        assert!(names_abandon(&error), "{error}");
    }

    /// Pods whose directory shows something of somebody else, on top of the volume. A file system without a disk, for
    /// example a `tmpfs`, looks like a disk that is gone.
    fn with_covered_pods() -> [FakeMachine; 2] {
        [true, false].map(|is_disk| {
            let machine = FakeMachine::with_volume(1, &[POD]);
            {
                let mut state = machine.state();
                state.unknown_disk_is_alive = is_disk;
                state.mounts.push((PathBuf::from(POD), UNKNOWN));
            }
            machine
        })
    }

    /// Writing that back says nothing about what the pod has written, but unmounting takes both away.
    #[tokio::test]
    async fn a_foreign_mount_on_top_does_not_hide_what_the_pod_has_written() {
        for machine in with_covered_pods() {
            machine.state().connections[0].1 = ControllerState::Connecting;
            expect_not_written_back(&machine).await;
            assert_eq!(machine.done(), [""; 0]);
            machine.state().connections[0].1 = ControllerState::Live;
            unpublish_volume(&machine).await.unwrap();
            assert_eq!(machine.done(), UNPUBLISH_STEPS);
        }
    }

    #[tokio::test]
    async fn a_pod_stays_while_its_disk_cannot_be_reached_below_a_foreign_mount() {
        for is_staging_covered in [true, false] {
            for machine in with_covered_pods() {
                if is_staging_covered {
                    let staging = PathBuf::from(STAGING);
                    machine.state().mounts.push((staging, UNKNOWN));
                } else {
                    machine.state().mounts.remove(0);
                }
                let error = unpublish_volume(&machine).await.unwrap_err();
                assert!(
                    matches!(&error, VolumeError::ForeignDisk(path) if path == Path::new(POD)),
                    "{error}"
                );
                assert_eq!(machine.done(), [""; 0]);
                // Once the volume's disk is gone, for example after `node abandon`, nobody has to wait.
                machine.state().connections.clear();
                unpublish_volume(&machine).await.unwrap();
                assert_eq!(machine.shown_at(POD), None);
            }
        }
    }

    /// Asking would only leave a process behind that nobody can end. The kernel writes everything back by itself as soon
    /// as the connection is there again.
    #[tokio::test]
    async fn nothing_is_written_back_while_the_connection_is_down() {
        for state in [ControllerState::Connecting, ControllerState::Resetting] {
            let machine = FakeMachine::with_volume(1, &[POD]);
            machine.state().connections[0].1 = state;
            for error in [
                unpublish_volume(&machine).await.unwrap_err(),
                unstage_volume(&machine).await.unwrap_err(),
            ] {
                assert!(
                    matches!(error, VolumeError::NotWrittenBack { .. }),
                    "{error}"
                );
                assert!(error.to_string().contains("connection to the NAS is down"));
                assert!(names_abandon(&error), "{error}");
            }
            assert_eq!(machine.done(), [""; 0]);
            machine.state().connections[0].1 = ControllerState::Live;
            unpublish_volume(&machine).await.unwrap();
            unstage_volume(&machine).await.unwrap();
        }
    }

    /// Whoever hears of the loss gives everything up, also what would still arrive after the end of a network failure.
    #[tokio::test]
    async fn a_lost_write_is_reported_only_when_the_nas_is_back() {
        let machine = FakeMachine::with_volume(1, &[]);
        machine.state().lost_write = Some(LOST);
        expect_write_lost(&machine).await;
        machine.state().connections[0].1 = ControllerState::Connecting;
        let error = unstage_volume(&machine).await.unwrap_err();
        assert!(
            matches!(error, VolumeError::NotWrittenBack { .. }),
            "{error}"
        );
        machine.state().connections[0].1 = ControllerState::Live;
        expect_write_lost(&machine).await;
    }

    /// Nobody has asked the kernel, so nobody knows whether there was anything to lose.
    #[tokio::test]
    async fn log_tells_that_a_disk_has_gone_before_it_was_written_back() {
        for is_published in [true, false] {
            // The fake does not look at the ID, but the lines of the log have it.
            let volume = VolumeId(uuid::Uuid::new_v4());
            let machine = FakeMachine::with_volume(1, &[POD]);
            machine.state().connections[0].1 = ControllerState::Connecting;
            let take_away = async || {
                if is_published {
                    unpublish(&machine, volume, Path::new(POD)).await
                } else {
                    unstage(&machine, volume, Path::new(STAGING)).await
                }
            };
            take_away().await.unwrap_err();
            let lines = || crate::test_log::lines_with(&volume.to_string());
            assert_eq!(lines(), [""; 0]);
            machine.state().connections.clear();
            for _ in 0..2 {
                take_away().await.unwrap();
            }
            let lines = lines();
            assert_eq!(lines.len(), 1, "{lines:?}");
            for part in ["WARN", "the disk is gone", "is lost"] {
                assert!(lines[0].contains(part), "{}", lines[0]);
            }
        }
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
        // Another pod has the volume in between. It cannot leave either.
        publish(&machine, &publish_call(1, POD)).await.unwrap();
        machine.restart_plugin();
        machine.done();
        let error = unpublish_volume(&machine).await.unwrap_err();
        assert!(matches!(error, VolumeError::WriteLost { .. }), "{error}");
        assert_eq!(machine.shown_at(POD), Some((1, true)));
        expect_write_lost(&machine).await;
        // What was written since then is not lost as well.
        assert_eq!(machine.done(), ["sync /kubelet/staging"; 2]);

        // Once the disk is gone, or replaced, there is nothing left to give up.
        publish(&machine, &publish_call(2, POD)).await.unwrap();
        unpublish_volume(&machine).await.unwrap();
        unstage_volume(&machine).await.unwrap();
    }

    /// The node's own disk can be full or read-only.
    #[tokio::test]
    async fn a_lost_write_that_cannot_be_stored_is_not_forgotten() {
        let mut machine = FakeMachine::with_volume(1, &[]);
        let records = machine.plugin_directory.path().join("volumes");
        std::fs::remove_dir_all(&records).unwrap();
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
