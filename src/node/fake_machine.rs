//! A node in memory for the tests of the sequences: it has mounts, connections and disks, and it writes down what is
//! done to it.

use std::collections::BTreeSet;
use std::fs::File;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rustix::fs::StatVfs;
use tokio::sync::Notify;
use uuid::Uuid;

use super::DeviceNumber;
use super::check::StagedDisk;
use super::filesystem::{CheckError, CheckResult, CheckedDisk, GrowError};
use super::helper::HelperError;
use super::machine::Machine;
use super::mounts::{MountEntry, MountOptions, Propagation};
use super::nvme::{
    ConnectError, ConnectRequest, Connection, ControllerState, DeleteError, Disk, DiskUse,
    FindDiskError, TunedDisk,
};
use crate::names::{ExportName, Generation, InstanceId, VolumeId, host_identity};
use crate::publish_context::PublishContext;

const INSTANCE: InstanceId = InstanceId(Uuid::from_u128(0x0123_4567_89ab_4def_8123_4567_89ab_cdef));
pub const VOLUME: VolumeId = VolumeId(Uuid::from_u128(0xaaaa_aaaa_0000_5000_8000_0000_0000_0001));
pub const STAGING: &str = "/kubelet/staging";
pub const GIBIBYTE: u64 = 1 << 30;
/// Stands for a disk whose generation nothing tells: that of somebody else or, if it is dead, one without a record.
pub const UNKNOWN: Generation = Generation(99);

/// What the controller tells the node about the attachment with this generation.
pub fn attachment(generation: u64) -> PublishContext {
    PublishContext {
        export: ExportName {
            instance: INSTANCE,
            volume: VOLUME,
            generation: Generation(generation),
            nonce: generation,
        },
        address: IpAddr::from([192, 0, 2, 10]),
        port: 4420,
        host: host_identity(INSTANCE, "node-1"),
    }
}

/// The disk of every attachment has a number of its own, so that the tests can tell them apart.
fn disk_of(generation: Generation) -> Disk {
    Disk {
        name: format!("nvme{generation}n1"),
        device: DeviceNumber {
            major: 259,
            minor: generation.0.try_into().unwrap(),
        },
        export: attachment(generation.0).export,
    }
}

#[derive(Default)]
pub struct FakeMachine {
    state: Mutex<State>,
    /// Lets an operation go on that `waits_at` names.
    pub go_on: Notify,
}

pub struct State {
    /// Everything that was done, in the order in which it was done. Looking is not written down.
    pub done: Vec<String>,
    pub problem: Option<String>,
    /// The generations that have a connection and a disk.
    pub connections: Vec<(Generation, ControllerState)>,
    /// Later ones lie on top of earlier ones.
    pub mounts: Vec<(PathBuf, Generation)>,
    pub mounted_read_only: bool,
    /// The file system does not write any more, although its disk is alive.
    pub stopped_after_error: bool,
    pub disk_bytes: u64,
    pub file_system_bytes: u64,
    pub check_result: Option<CheckResult>,
    /// Something outside of the plugin has the disk mounted.
    pub used_by_others: bool,
    pub unknown_disk_is_alive: bool,
    /// The operation with this beginning fails.
    pub fails_at: Option<&'static str>,
    /// The disk disappears during the operation with this beginning, which fails. As in the kernel, the disk can
    /// still be seen for a moment after that.
    pub disk_vanishes_at: Option<&'static str>,
    vanished_from: Option<Instant>,
    /// The operation with this beginning waits for `go_on`.
    pub waits_at: Option<&'static str>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            done: Vec::new(),
            problem: None,
            connections: Vec::new(),
            mounts: Vec::new(),
            mounted_read_only: false,
            stopped_after_error: false,
            disk_bytes: GIBIBYTE,
            file_system_bytes: GIBIBYTE,
            check_result: None,
            used_by_others: false,
            unknown_disk_is_alive: false,
            fails_at: None,
            disk_vanishes_at: None,
            vanished_from: None,
            waits_at: None,
        }
    }
}

impl State {
    fn disk_at(&self, path: &Path) -> Option<Generation> {
        let mut layers = self.mounts.iter().rev();
        layers
            .find(|(mount_point, _)| mount_point == path)
            .map(|(_, generation)| *generation)
    }

    fn is_alive(&self, generation: Generation) -> bool {
        if generation == UNKNOWN {
            return self.unknown_disk_is_alive;
        }
        self.connections
            .iter()
            .any(|(connected, state)| *connected == generation && state.is_alive())
    }

    fn is_in_use(&self, generation: Generation) -> bool {
        let mut mounts = self.mounts.iter();
        self.used_by_others || mounts.any(|(_, mounted)| *mounted == generation)
    }
}

impl FakeMachine {
    /// A volume that is staged with this generation and shown to these pods.
    pub fn with_volume(generation: u64, pods: &[&str]) -> Self {
        let machine = Self::default();
        let generation = Generation(generation);
        {
            let mut state = machine.state();
            state.connections.push((generation, ControllerState::Live));
            for path in [&[STAGING], pods].concat() {
                state.mounts.push((PathBuf::from(path), generation));
            }
        }
        machine
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        let mut state = self.state.lock().unwrap();
        let has_vanished = |moment: &mut Instant| *moment <= Instant::now();
        if state.vanished_from.take_if(has_vanished).is_some() {
            state.connections.clear();
        }
        state
    }

    /// What was done since the last question.
    pub fn done(&self) -> Vec<String> {
        std::mem::take(&mut self.state().done)
    }

    /// The generation that a path shows, and whether its disk is alive.
    pub fn shown_at(&self, path: &str) -> Option<(u64, bool)> {
        let state = self.state();
        let generation = state.disk_at(Path::new(path))?;
        Some((generation.0, state.is_alive(generation)))
    }

    fn perform(&self, operation: String) -> io::Result<()> {
        let mut state = self.state();
        state.done.push(operation.clone());
        let is_named = |name: Option<&str>| name.is_some_and(|name| operation.starts_with(name));
        if is_named(state.disk_vanishes_at) {
            state.vanished_from = Some(Instant::now() + Duration::from_millis(100));
            return Err(io::Error::other("the disk has disappeared"));
        }
        if is_named(state.fails_at) {
            return Err(io::Error::other(format!("{operation} fails")));
        }
        Ok(())
    }

    async fn perform_in_time(&self, operation: String) -> io::Result<()> {
        let waits = {
            let waits_at = self.state().waits_at;
            waits_at.is_some_and(|name| operation.starts_with(name))
        };
        let result = self.perform(operation);
        if waits {
            self.go_on.notified().await;
        }
        result
    }
}

impl Machine for FakeMachine {
    fn problem(&self) -> Option<String> {
        self.state().problem.clone()
    }

    fn top_mount(&self, path: &Path) -> io::Result<Option<MountEntry>> {
        let state = self.state();
        let access = if state.mounted_read_only { "ro" } else { "rw" };
        Ok(state.disk_at(path).map(|generation| MountEntry {
            mount_point: path.to_path_buf(),
            device: disk_of(generation).device,
            options: vec![access.to_string(), "relatime".to_string()],
            propagation: Propagation::Shared,
            stopped_after_error: state.stopped_after_error,
        }))
    }

    fn mounted_elsewhere(
        &self,
        _volume: VolumeId,
        staging: &Path,
    ) -> io::Result<BTreeSet<PathBuf>> {
        let state = self.state();
        let paths = state.mounts.iter().map(|(path, _)| path.clone());
        Ok(paths.filter(|path| path != staging).collect())
    }

    fn staged_disk(&self, _volume: VolumeId, mount: Option<&MountEntry>) -> io::Result<StagedDisk> {
        let Some(mount) = mount else {
            return Ok(StagedDisk::NotMounted);
        };
        let generation = Generation(mount.device.minor.into());
        Ok(StagedDisk::Mounted {
            generation: Some(generation).filter(|generation| *generation != UNKNOWN),
            alive: self.state().is_alive(generation),
        })
    }

    fn connections_of(&self, _volume: VolumeId) -> io::Result<Vec<Connection>> {
        let state = self.state();
        let connections = state.connections.iter();
        Ok(connections
            .map(|(generation, state)| Connection {
                controller: format!("nvme{generation}"),
                export: attachment(generation.0).export,
                state: *state,
            })
            .collect())
    }

    fn disks_of(&self, _volume: VolumeId) -> io::Result<Vec<Disk>> {
        let state = self.state();
        let connections = state.connections.iter();
        Ok(connections
            .map(|(generation, _)| disk_of(*generation))
            .collect())
    }

    async fn delete_connection(&self, connection: &Connection) -> Result<(), DeleteError> {
        let deleted = connection.export.generation;
        self.perform_in_time(format!("delete {deleted}")).await?;
        let mut state = self.state();
        state
            .connections
            .retain(|(generation, _)| *generation != deleted);
        Ok(())
    }

    async fn connect(&self, request: &ConnectRequest) -> Result<Connection, ConnectError> {
        let generation = request.export.generation;
        self.perform_in_time(format!("connect {generation}"))
            .await?;
        let connection = (generation, ControllerState::Live);
        let mut state = self.state();
        assert!(
            state.connections.iter().all(|known| *known == connection),
            "another connection is in the way"
        );
        state.connections = vec![connection];
        Ok(Connection {
            controller: format!("nvme{generation}"),
            export: request.export,
            state: ControllerState::Live,
        })
    }

    async fn find_disk(&self, export: &ExportName) -> Result<Disk, FindDiskError> {
        self.perform_in_time("find-disk".to_string()).await?;
        Ok(disk_of(export.generation))
    }

    async fn tune(&self, disk: &Disk) -> io::Result<TunedDisk> {
        self.perform_in_time("tune".to_string()).await?;
        Ok(TunedDisk {
            disk: disk.clone(),
            handle: File::open("/dev/null")?,
        })
    }

    async fn disk_use(&self, disk: &Disk) -> Result<DiskUse, HelperError> {
        let generation = disk.export.generation;
        if !self.state().is_alive(generation) {
            return Ok(DiskUse::Gone);
        }
        self.perform_in_time(format!("ask-for-use {generation}"))
            .await?;
        Ok(if self.state().is_in_use(generation) {
            DiskUse::Busy
        } else {
            DiskUse::Free
        })
    }

    fn rescan(&self, connection: &Connection) -> io::Result<()> {
        self.perform(format!("rescan {}", connection.export.generation))
    }

    async fn check(&self, disk: TunedDisk) -> Result<CheckResult, CheckError> {
        self.perform_in_time("check".to_string()).await?;
        // Like `e2fsck`, which refuses a disk that is mounted anywhere.
        if self.state().is_in_use(disk.disk.export.generation) {
            return Err(CheckError::Unfinished {
                path: disk.disk.path(),
                report: "the disk is in use".to_string(),
            });
        }
        let result = self.state().check_result.take();
        Ok(result.unwrap_or(CheckResult::Checked(CheckedDisk::not_mounted(disk))))
    }

    async fn mount(
        &self,
        disk: CheckedDisk,
        staging: &Path,
        _options: &MountOptions,
    ) -> io::Result<MountEntry> {
        let generation = disk.tuned.disk.export.generation;
        self.perform_in_time(format!("mount {generation}")).await?;
        self.state()
            .mounts
            .push((staging.to_path_buf(), generation));
        Ok(self.top_mount(staging)?.unwrap())
    }

    async fn grow(&self, disk: &Disk, required_bytes: Option<u64>) -> Result<u64, GrowError> {
        self.perform_in_time("grow".to_string()).await?;
        let mut state = self.state();
        let actual_bytes = state.disk_bytes;
        match required_bytes {
            Some(required_bytes) if actual_bytes < required_bytes => Err(GrowError::DiskTooSmall {
                name: disk.name.clone(),
                actual_bytes,
                required_bytes,
            }),
            Some(_) | None => {
                state.file_system_bytes = actual_bytes;
                Ok(actual_bytes)
            }
        }
    }

    async fn apply_group(&self, root: &Path, group: u32) -> io::Result<()> {
        self.perform_in_time(format!("group {group} at {}", root.display()))
            .await
    }

    async fn statistics(&self, _path: &Path) -> io::Result<StatVfs> {
        Ok(rustix::fs::statvfs("/")?)
    }

    fn show_in_pod(&self, staging: &MountEntry, target: &Path, read_only: bool) -> io::Result<()> {
        let access = if read_only { " read-only" } else { "" };
        self.perform(format!("show at {}{access}", target.display()))?;
        let generation = Generation(staging.device.minor.into());
        self.state().mounts.push((target.to_path_buf(), generation));
        Ok(())
    }

    async fn sync(&self, path: &Path) -> Result<(), HelperError> {
        self.perform_in_time(format!("sync {}", path.display()))
            .await?;
        Ok(())
    }

    async fn unmount_all(&self, path: &Path) -> Result<(), HelperError> {
        self.perform_in_time(format!("unmount {}", path.display()))
            .await?;
        self.state()
            .mounts
            .retain(|(mount_point, _)| mount_point != path);
        Ok(())
    }

    fn remove_directory(&self, path: &Path) -> io::Result<()> {
        self.perform(format!("remove {}", path.display()))
    }

    fn forget(&self, _volume: VolumeId) -> io::Result<()> {
        self.perform("forget".to_string())
    }
}
