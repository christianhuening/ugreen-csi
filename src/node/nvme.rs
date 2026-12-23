//! Connects this node to exports of the NAS, finds their disks and deletes the connections again.
//!
//! Everything here goes through `/sys` and `/dev/nvme-fabrics`; no NVMe tools are needed. A disk is always
//! looked up by the name of its export and the volume's UUID, never by its own name: names like `nvme1n1` are
//! given out again.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::time::Instant;

use super::check::StagedDisk;
use super::helper::{self, HelperError, Task};
use super::mounts::MountEntry;
use super::stage_record::StageRecords;
use super::{DeviceNumber, invalid_data, on_blocking_thread, while_doing};
use crate::names::{ExportName, HostIdentity, VolumeId};

/// How long the kernel waits for the answer to one request before it drops the connection and sends the request
/// again. Its default of 30 seconds is shorter than a NAS disk can stall, and then several copies of one write
/// are under way at once.
const REQUEST_TIMEOUT_MILLISECONDS: &str = "600000";
/// The same for requests that somebody gives up.
const ABANDONED_REQUEST_TIMEOUT_MILLISECONDS: &str = "5000";

const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The kernel makes connections one after another. Waiting here instead of there keeps threads free.
static CONNECTING: Mutex<()> = Mutex::const_new(());

/// The kernel's NVMe client on this node. The paths are fields so that tests can use a recorded `/sys`.
#[derive(Clone, Debug)]
pub struct NvmeHost {
    pub sys_root: PathBuf,
    pub fabrics_device: PathBuf,
}

impl Default for NvmeHost {
    fn default() -> Self {
        Self {
            sys_root: PathBuf::from("/sys"),
            fabrics_device: PathBuf::from("/dev/nvme-fabrics"),
        }
    }
}

/// A connection to an export of this driver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connection {
    /// The kernel's name for it, such as `nvme1`.
    pub controller: String,
    pub export: ExportName,
    pub state: ControllerState,
}

impl fmt::Display for Connection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            controller,
            export,
            state,
        } = self;
        write!(formatter, "{controller} to {export}, state {state:?}")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControllerState {
    New,
    Live,
    Resetting,
    Connecting,
    Deleting,
    DeletingNoIo,
    Dead,
}

impl ControllerState {
    /// The connection works, or the kernel is restoring it while requests wait.
    pub fn is_alive(self) -> bool {
        match self {
            Self::Live | Self::Resetting | Self::Connecting => true,
            Self::New | Self::Deleting | Self::DeletingNoIo | Self::Dead => false,
        }
    }
}

impl FromStr for ControllerState {
    type Err = io::Error;

    fn from_str(text: &str) -> io::Result<Self> {
        Ok(match text {
            "new" => Self::New,
            "live" => Self::Live,
            "resetting" => Self::Resetting,
            "connecting" => Self::Connecting,
            "deleting" => Self::Deleting,
            "deleting (no IO)" => Self::DeletingNoIo,
            "dead" => Self::Dead,
            unknown => {
                return Err(invalid_data(format!(
                    "unknown state {unknown:?} of an NVMe controller"
                )));
            }
        })
    }
}

/// What the kernel needs to connect to an export. `Display` writes it in the kernel's form.
#[derive(Clone, Debug)]
pub struct ConnectRequest {
    pub export: ExportName,
    pub address: IpAddr,
    pub port: u16,
    pub host: HostIdentity,
}

impl fmt::Display for ConnectRequest {
    /// `ctrl_loss_tmo=-1`: while the NAS is away, requests wait for it, however long it takes.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            export,
            address,
            port,
            host: HostIdentity { nqn, id },
        } = self;
        write!(
            formatter,
            "transport=tcp,traddr={address},trsvcid={port},nqn={export},hostnqn={nqn},hostid={id},\
             ctrl_loss_tmo=-1,reconnect_delay=5,nr_io_queues=4,queue_size=64"
        )
    }
}

#[derive(Debug, Error)]
pub enum ConnectError {
    /// Another generation of the volume, or a connection that is being deleted. It has to go first: with two
    /// connections, the kernel could show the old disk under the new name or refuse the new one.
    #[error("another connection of the volume is in the way: {0}")]
    InTheWay(Connection),
    #[error("cannot connect to {export} at {address}: {source}")]
    Refused {
        export: ExportName,
        address: IpAddr,
        source: io::Error,
    },
    #[error("the connection to {0} was lost as soon as it was made")]
    Lost(ExportName),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// The disk of an export. The name is only good for as long as the disk is open or mounted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Disk {
    /// Such as `nvme1n1`.
    pub name: String,
    pub device: DeviceNumber,
    pub export: ExportName,
}

impl Disk {
    pub fn path(&self) -> PathBuf {
        Path::new("/dev").join(&self.name)
    }
}

/// A disk with this driver's settings. It is held open, so name and number stay with this disk.
#[derive(Debug)]
pub struct TunedDisk {
    pub(super) disk: Disk,
    pub(super) handle: File,
}

/// Whether anything on this node still uses a disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskUse {
    /// Nothing has it open exclusively, so its file system is mounted nowhere.
    Free,
    /// Something still has its file system mounted, perhaps where this process cannot see it. Deleting the
    /// connection now would lose data.
    Busy,
    /// The disk has disappeared, or its connection will not come back. Nothing can be written to it any more.
    Gone,
}

#[derive(Debug, Error)]
pub enum FindDiskError {
    #[error("no disk with the ID {volume} has appeared for {export}")]
    NotFound {
        export: ExportName,
        volume: VolumeId,
    },
    #[error("{export} has several disks: {names:?}")]
    Several {
        export: ExportName,
        names: Vec<String>,
    },
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug, Error)]
pub enum DeleteError {
    /// The kernel is still at it. While the NAS does not answer, this can take a minute or longer.
    #[error("the connection is still being deleted: {connection}")]
    StillThere { connection: Connection },
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl NvmeHost {
    /// The connections of a volume, whatever their generation and state.
    pub fn connections_of(&self, volume: VolumeId) -> io::Result<Vec<Connection>> {
        let controllers = self.sys_root.join("class/nvme");
        let mut connections = Vec::new();
        for controller in names_in(&controllers)? {
            let directory = controllers.join(&controller);
            let Some(export) = read_export(&directory.join("subsysnqn"))? else {
                continue;
            };
            if export.volume != volume {
                continue;
            }
            // Without a state, the connection has just disappeared.
            if let Some(state) = read_attribute(&directory.join("state"))? {
                connections.push(Connection {
                    controller,
                    export,
                    state: state.parse()?,
                });
            }
        }
        Ok(connections)
    }

    /// Connects to an export, or finds the connection that an interrupted call has left. Refuses while any other
    /// connection of the volume exists.
    ///
    /// If the NAS disappears in the middle, this takes about a minute, and other calls wait for their turn.
    pub async fn connect(&self, request: &ConnectRequest) -> Result<Connection, ConnectError> {
        let turn = CONNECTING.lock().await;
        let host = self.clone();
        let request = request.clone();
        // The turn belongs to the work and not to the caller, who may give up earlier.
        tokio::task::spawn_blocking(move || {
            let result = host.connect_now(&request);
            drop(turn);
            result
        })
        .await
        .map_err(io::Error::from)?
    }

    fn connect_now(&self, request: &ConnectRequest) -> Result<Connection, ConnectError> {
        if let Some(existing) = self.usable_connection(&request.export)? {
            return Ok(existing);
        }
        match self.write_connect_request(request) {
            Ok(()) => {}
            // Somebody else has made the same connection in this moment.
            Err(error) if error.raw_os_error() == Some(Errno::ALREADY.raw_os_error()) => {}
            Err(source) => {
                return Err(ConnectError::Refused {
                    export: request.export,
                    address: request.address,
                    source,
                });
            }
        }
        self.usable_connection(&request.export)?
            .ok_or(ConnectError::Lost(request.export))
    }

    /// The connection to exactly this export, provided that the volume has no other one.
    fn usable_connection(&self, export: &ExportName) -> Result<Option<Connection>, ConnectError> {
        let mut usable = None;
        for connection in self.connections_of(export.volume)? {
            if connection.export != *export || !connection.state.is_alive() {
                return Err(ConnectError::InTheWay(connection));
            }
            usable = Some(connection);
        }
        Ok(usable)
    }

    /// The kernel takes the whole request in one write, which returns when the connection stands.
    fn write_connect_request(&self, request: &ConnectRequest) -> io::Result<()> {
        let request = request.to_string();
        let written = File::options()
            .write(true)
            .open(&self.fabrics_device)?
            .write(request.as_bytes())?;
        if written == request.len() {
            Ok(())
        } else {
            Err(io::ErrorKind::WriteZero.into())
        }
    }

    /// The disks of a volume that exist at this moment, whatever their generation.
    pub fn disks_of(&self, volume: VolumeId) -> io::Result<Vec<Disk>> {
        let mut disks = Vec::new();
        for BlockDevice {
            name,
            export,
            hidden,
        } in self.block_devices_of(volume)?
        {
            if hidden {
                continue;
            }
            if let Some(device) = read_attribute(&self.block_directory(&name).join("dev"))? {
                disks.push(Disk {
                    name,
                    device: device.parse()?,
                    export,
                });
            }
        }
        Ok(disks)
    }

    fn block_directory(&self, name: &str) -> PathBuf {
        self.sys_root.join("block").join(name)
    }

    /// The directory of a mounted disk. While the kernel removes a disk, this is there for a moment longer than
    /// [`Self::block_directory`], and as long as it is there, it has all its content.
    fn directory_of_mounted(&self, device: DeviceNumber) -> PathBuf {
        self.sys_root.join("dev/block").join(device.to_string())
    }

    /// Whether a mounted disk still exists and does not belong to this volume.
    pub(super) fn is_of_others(&self, device: DeviceNumber, volume: VolumeId) -> io::Result<bool> {
        let directory = self.directory_of_mounted(device);
        // Asked in this order, a disk that disappears in between is a dead one and not somebody else's.
        Ok(export_behind(&directory, volume)?.is_none() && directory.try_exists()?)
    }

    fn block_devices_of(&self, volume: VolumeId) -> io::Result<Vec<BlockDevice>> {
        let mut block_devices = Vec::new();
        for name in names_in(&self.sys_root.join("block"))? {
            if !name.starts_with("nvme") {
                continue;
            }
            let directory = self.block_directory(&name);
            if let Some(export) = export_behind(&directory, volume)?
                && let Some(hidden) = read_attribute(&directory.join("hidden"))?
            {
                block_devices.push(BlockDevice {
                    name,
                    export,
                    hidden: hidden != "0",
                });
            }
        }
        Ok(block_devices)
    }

    /// Waits until the export's disk with the volume's UUID has appeared and can be opened. There must be exactly
    /// one. If the NAS disappears just now, opening the disk can take longer than `wait`, until the NAS is back.
    pub async fn find_disk(
        &self,
        export: &ExportName,
        wait: Duration,
    ) -> Result<Disk, FindDiskError> {
        let deadline = Instant::now() + wait;
        loop {
            let problem = match self.only_disk_of(export)? {
                Some(disk) => match self.open_in_background(&disk).await {
                    Ok(_) => return Ok(disk),
                    // The kernel shows a new disk in `/sys` a moment before it can be opened.
                    Err(error) if error.kind() == io::ErrorKind::NotFound => error.into(),
                    Err(error) => return Err(error.into()),
                },
                None => FindDiskError::NotFound {
                    export: *export,
                    volume: export.volume,
                },
            };
            if Instant::now() >= deadline {
                return Err(problem);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    fn only_disk_of(&self, export: &ExportName) -> Result<Option<Disk>, FindDiskError> {
        let mut disks = self.disks_of(export.volume)?;
        disks.retain(|disk| disk.export == *export);
        if disks.len() > 1 {
            return Err(FindDiskError::Several {
                export: *export,
                names: disks.into_iter().map(|disk| disk.name).collect(),
            });
        }
        Ok(disks.pop())
    }

    /// What the top mount at a volume's staging path is. Looks only at `/sys` and the stage records, so it
    /// answers at once even while the NAS is away.
    pub fn staged_disk(
        &self,
        volume: VolumeId,
        mount: Option<&MountEntry>,
        records: &StageRecords,
    ) -> io::Result<StagedDisk> {
        let Some(mount) = mount else {
            return Ok(StagedDisk::NotMounted);
        };
        if let Some(export) = export_behind(&self.directory_of_mounted(mount.device), volume)? {
            return Ok(StagedDisk::Mounted {
                generation: Some(export.generation),
                alive: self.is_connected(&export)?,
            });
        }
        Ok(if self.is_of_others(mount.device, volume)? {
            StagedDisk::Mounted {
                generation: None,
                alive: true,
            }
        } else {
            StagedDisk::Mounted {
                generation: records.generation_of(volume, mount.device),
                alive: false,
            }
        })
    }

    fn is_connected(&self, export: &ExportName) -> io::Result<bool> {
        let connections = self.connections_of(export.volume)?;
        Ok(connections
            .iter()
            .any(|connection| connection.export == *export && connection.state.is_alive()))
    }

    /// Finds out whether anything still uses a disk, by opening it exclusively for a moment. This sees every mount
    /// on the node, also those in other containers.
    ///
    /// Meant for unstaging: after [`super::mounts::unmount_all`] has removed the plugin's own mounts, and before
    /// [`Self::delete_and_wait`]. The caller must hold the volume's lock, because a mount or a file system check
    /// at the same moment would find the disk busy.
    ///
    /// Works while the NAS is away. Opening a disk normally does not wait for the NAS, but it does if the kernel
    /// has not finished reading the partition table of a new disk. For that case, a process of its own opens the
    /// disk, and there is a time limit.
    pub async fn disk_use(&self, disk: &Disk, limit: Duration) -> Result<DiskUse, HelperError> {
        let is_gone = || -> io::Result<bool> {
            Ok(!self.disks_of(disk.export.volume)?.contains(disk)
                || !self.is_connected(&disk.export)?)
        };
        if is_gone()? {
            return Ok(DiskUse::Gone);
        }
        let answer = helper::run(Task::OpenExclusively, &disk.path(), limit).await;
        // If the disk has disappeared in the meantime, the answer can be about another one with the same name.
        if is_gone()? {
            return Ok(DiskUse::Gone);
        }
        match answer?.as_str() {
            FREE => Ok(DiskUse::Free),
            BUSY => Ok(DiskUse::Busy),
            unknown => Err(HelperError::Failed(format!(
                "unknown answer {unknown:?} about {}",
                disk.path().display()
            ))),
        }
    }

    /// Sets the request timeout and switches discard off, because discard would give back the space that the NAS
    /// has reserved. Both settings survive a reconnect.
    pub async fn tune(&self, disk: &Disk) -> io::Result<TunedDisk> {
        let host = self.clone();
        let disk = disk.clone();
        // The kernel finishes all running requests before it changes a setting.
        on_blocking_thread(move || {
            let handle = host.open(&disk)?;
            host.apply_settings(&disk)?;
            Ok(TunedDisk { disk, handle })
        })
        .await
    }

    async fn open_in_background(&self, disk: &Disk) -> io::Result<File> {
        let host = self.clone();
        let disk = disk.clone();
        on_blocking_thread(move || host.open(&disk)).await
    }

    /// Opens a disk for reading and makes sure that it is still the one that was found. The kind of the error is
    /// `NotFound` if the disk is not there, or not yet.
    pub(super) fn open(&self, disk: &Disk) -> io::Result<File> {
        let path = disk.path();
        let handle = File::open(&path).map_err(|error| {
            // This is the kernel's answer for a disk that is just being added or removed. It has no kind.
            let kind = if error.raw_os_error() == Some(Errno::NXIO.raw_os_error()) {
                io::ErrorKind::NotFound
            } else {
                error.kind()
            };
            io::Error::new(kind, format!("cannot open {}: {error}", path.display()))
        })?;
        let status = rustix::fs::fstat(&handle)?;
        // The kernel gives name and number to no other disk while this one is open. So what `/sys` says now
        // stays true.
        if DeviceNumber::from_raw(status.st_rdev) != disk.device
            || !self.disks_of(disk.export.volume)?.contains(disk)
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "{} is no longer the disk of {}",
                    path.display(),
                    disk.export
                ),
            ));
        }
        Ok(handle)
    }

    fn apply_settings(&self, disk: &Disk) -> io::Result<()> {
        self.change_request_timeout(&disk.export, REQUEST_TIMEOUT_MILLISECONDS)?;
        change_setting(
            &self
                .block_directory(&disk.name)
                .join("queue/discard_max_bytes"),
            "0",
        )
    }

    /// Gives the requests of a connection that stays in use their full time again. `node abandon` shortens it, and can
    /// be interrupted before the connection is gone.
    ///
    /// Some kernels wait for all running requests before they change it. So this can fail after `wait`, although the
    /// kernel still changes it later.
    pub async fn restore_request_timeout(
        &self,
        export: &ExportName,
        wait: Duration,
    ) -> io::Result<()> {
        let host = self.clone();
        let export = *export;
        let restore = on_blocking_thread(move || {
            host.change_request_timeout(&export, REQUEST_TIMEOUT_MILLISECONDS)
        });
        tokio::time::timeout(wait, restore)
            .await
            .map_err(io::Error::from)
            .flatten()
            .map_err(while_doing(format!(
                "cannot set the time limit for requests to {export}"
            )))
    }

    /// Applies to requests that begin after this.
    fn change_request_timeout(&self, export: &ExportName, milliseconds: &str) -> io::Result<()> {
        let mut timed_devices = self.block_devices_of(export.volume)?;
        timed_devices.retain(|device| device.export == *export);
        // With multipath, requests run out of time on the hidden path devices, and the disk itself has no such
        // setting. Without it, there are no paths.
        if timed_devices.iter().any(|device| device.hidden) {
            timed_devices.retain(|device| device.hidden);
        }
        for device in timed_devices {
            let directory = self.block_directory(&device.name);
            change_setting(&directory.join("queue/io_timeout"), milliseconds)?;
        }
        Ok(())
    }

    /// The size of a disk as this node knows it.
    pub(super) fn size_in_bytes(&self, disk: &Disk) -> io::Result<u64> {
        const BYTES_PER_SECTOR: u64 = 512;
        let file = self.block_directory(&disk.name).join("size");
        read_attribute(&file)?
            .and_then(|sectors| sectors.parse::<u64>().ok())
            .and_then(|sectors| sectors.checked_mul(BYTES_PER_SECTOR))
            .ok_or_else(|| invalid_data(format!("{} has no usable value", file.display())))
    }

    /// Deletes exactly this connection and waits until it and its disk are gone.
    ///
    /// **Data that has not reached the NAS is lost**, also when the disk is still mounted. Whether that is
    /// allowed is the caller's decision. The deletion goes on if the time is up; a later call waits for it.
    pub async fn delete_and_wait(
        &self,
        connection: &Connection,
        wait: Duration,
    ) -> Result<(), DeleteError> {
        let deadline = Instant::now() + wait;
        let request = {
            let host = self.clone();
            let connection = connection.clone();
            on_blocking_thread(move || host.write_to_controller(&connection, "delete_controller"))
        };
        // The kernel answers this request only when the connection is gone, or at once if somebody else has
        // already asked.
        let mut request = tokio::spawn(request);
        if let Ok(finished) = tokio::time::timeout_at(deadline, &mut request).await {
            finished.map_err(io::Error::from)??;
        }
        while self.open_controller(connection)?.is_some() {
            if Instant::now() >= deadline {
                return Err(DeleteError::StillThere {
                    connection: connection.clone(),
                });
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        Ok(())
    }

    /// Like [`Self::delete_and_wait`], for a connection on which requests may still wait for the NAS.
    ///
    /// The kernel drops such requests when it notices that the NAS is away. But it does not notice that any more once
    /// it deletes the connection, and then every request has to run out of time first. So they are ended before that.
    pub async fn abandon_and_wait(
        &self,
        connection: &Connection,
        wait: Duration,
    ) -> Result<(), DeleteError> {
        let deadline = Instant::now() + wait;
        let end_requests = self.end_requests(connection);
        // This fails if the disk is just going, if the kernel already tries to come back, or if the NAS is away. In
        // all of these cases no request is under way any more.
        if let Ok(Err(error)) = tokio::time::timeout_at(deadline, end_requests).await {
            tracing::debug!("the connection was not reset: {error}");
        }
        self.delete_and_wait(connection, deadline.duration_since(Instant::now()))
            .await
    }

    /// Ends all requests under way by resetting the connection. While the NAS is away, this fails after about a minute.
    ///
    /// If the NAS answers but its disk hangs, the kernel sends the requests again after the reset. Only then does this
    /// shorten their time limit, and a second reset makes them start again with it. Not earlier: somebody may interrupt
    /// this while the NAS is away, and then the connection stays in use.
    async fn end_requests(&self, connection: &Connection) -> io::Result<()> {
        // Fails unless the connection works again afterwards.
        self.reset(connection).await?;
        let change = {
            let host = self.clone();
            let export = connection.export;
            on_blocking_thread(move || {
                host.change_request_timeout(&export, ABANDONED_REQUEST_TIMEOUT_MILLISECONDS)
            })
        };
        let mut change = tokio::spawn(change);
        // Before this change, some kernels wait for all running requests. Then only the reset lets it go on.
        let changed = tokio::time::timeout(Duration::from_secs(1), &mut change).await;
        self.reset(connection).await?;
        match changed {
            Ok(changed) => changed,
            Err(_) => change.await,
        }
        .map_err(io::Error::from)?
    }

    async fn reset(&self, connection: &Connection) -> io::Result<()> {
        let host = self.clone();
        let connection = connection.clone();
        on_blocking_thread(move || host.write_to_controller(&connection, "reset_controller")).await
    }

    /// Asks the kernel to look at the size of the connection's disk again. The new size arrives some time later.
    pub fn rescan(&self, connection: &Connection) -> io::Result<()> {
        self.write_to_controller(connection, "rescan_controller")
    }

    /// Does nothing if the connection is gone.
    fn write_to_controller(&self, connection: &Connection, attribute: &str) -> io::Result<()> {
        let Some(controller) = self.open_controller(connection)? else {
            return Ok(());
        };
        let flags = OFlags::WRONLY | OFlags::TRUNC | OFlags::CLOEXEC;
        match rustix::fs::openat(&controller, attribute, flags, Mode::empty())
            .and_then(|file| rustix::io::write(file, b"1"))
        {
            Ok(_) | Err(Errno::NOENT | Errno::NODEV) => Ok(()),
            Err(error) => Err(while_doing(format!(
                "cannot write {attribute} of {connection}"
            ))(error)),
        }
    }

    /// The controller's directory in `/sys`, or `None` if the connection is gone. An open directory never leads
    /// to another controller, even if that one gets the same name.
    fn open_controller(&self, connection: &Connection) -> io::Result<Option<OwnedFd>> {
        let directory = self
            .sys_root
            .join("class/nvme")
            .join(&connection.controller);
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let controller = match rustix::fs::open(&directory, flags, Mode::empty()) {
            Ok(controller) => controller,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => {
                return Err(while_doing(format!("cannot open {}", directory.display()))(
                    error,
                ));
            }
        };
        let name = read_attribute_at(&controller, Path::new("subsysnqn"))?;
        Ok((name == Some(connection.export.to_string())).then_some(controller))
    }
}

const FREE: &str = "free";
const BUSY: &str = "busy";

/// The part of [`NvmeHost::disk_use`] that runs in a process of its own.
pub(super) fn open_exclusively_here(device: &Path) -> io::Result<&'static str> {
    let flags = OFlags::RDONLY | OFlags::EXCL | OFlags::CLOEXEC;
    match rustix::fs::open(device, flags, Mode::empty()) {
        Ok(_) => Ok(FREE),
        Err(Errno::BUSY) => Ok(BUSY),
        Err(error) => Err(while_doing(format!("cannot open {}", device.display()))(
            error,
        )),
    }
}

/// A block device of a volume. With multipath, the usable disk comes with a hidden one for every connection.
struct BlockDevice {
    name: String,
    export: ExportName,
    hidden: bool,
}

fn names_in(directory: &Path) -> io::Result<Vec<String>> {
    let mut names = fs::read_dir(directory)
        .and_then(|entries| {
            entries
                .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
                .collect::<io::Result<Vec<_>>>()
        })
        .map_err(while_doing(format!("cannot list {}", directory.display())))?;
    names.sort_unstable();
    Ok(names)
}

/// The export behind the directory of a block device, or `None` if this is not a disk of the volume.
fn export_behind(directory: &Path, volume: VolumeId) -> io::Result<Option<ExportName>> {
    // `device` is the subsystem of a usable disk, or the controller of a path to it. Both have the name.
    let export = read_export(&directory.join("device/subsysnqn"))?;
    let Some(export) = export.filter(|export| export.volume == volume) else {
        return Ok(None);
    };
    let id = read_attribute(&directory.join("wwid"))?;
    Ok((id == Some(format!("uuid.{volume}"))).then_some(export))
}

/// The export that a `subsysnqn` file names, or `None` for the disks and connections of others.
fn read_export(file: &Path) -> io::Result<Option<ExportName>> {
    Ok(read_attribute(file)?.and_then(|name| name.parse().ok()))
}

/// The value in a file of `/sys`, or `None` if what it describes is gone.
fn read_attribute(file: &Path) -> io::Result<Option<String>> {
    read_attribute_at(rustix::fs::CWD, file)
}

fn read_attribute_at(directory: impl AsFd, file: &Path) -> io::Result<Option<String>> {
    let read = || -> io::Result<String> {
        let flags = OFlags::RDONLY | OFlags::CLOEXEC;
        let mut content = String::new();
        File::from(rustix::fs::openat(directory, file, flags, Mode::empty())?)
            .read_to_string(&mut content)?;
        Ok(content.trim_end().to_string())
    };
    match read() {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if [Errno::NOENT, Errno::NODEV]
                .map(|gone| Some(gone.raw_os_error()))
                .contains(&error.raw_os_error()) =>
        {
            Ok(None)
        }
        Err(error) => Err(while_doing(format!("cannot read {}", file.display()))(
            error,
        )),
    }
}

/// Writes a setting in `/sys`, unless it is right already, because the write can wait for running requests. Reads it
/// back, because the kernel corrects some values without an error.
fn change_setting(file: &Path, value: &str) -> io::Result<()> {
    if read_attribute(file)?.as_deref() == Some(value) {
        return Ok(());
    }
    File::options()
        .write(true)
        .truncate(true)
        .open(file)
        .and_then(|mut handle| handle.write_all(value.as_bytes()))
        .map_err(while_doing(format!(
            "cannot write {value} to {}",
            file.display()
        )))?;
    let actual = read_attribute(file)?;
    if actual.as_deref() == Some(value) {
        Ok(())
    } else {
        Err(invalid_data(format!(
            "{} is {actual:?} instead of {value}",
            file.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;

    use tempfile::TempDir;
    use uuid::Uuid;

    use super::*;
    use crate::names::{Generation, InstanceId, host_identity};
    use crate::node::mounts::Propagation;
    use crate::node::stage_record::StagedVolume;

    const INSTANCE: InstanceId =
        InstanceId(Uuid::from_u128(0x0123_4567_89ab_4def_8123_4567_89ab_cdef));
    const FIRST_VOLUME: VolumeId =
        VolumeId(Uuid::from_u128(0xaaaa_aaaa_0000_5000_8000_0000_0000_0001));
    const SECOND_VOLUME: VolumeId =
        VolumeId(Uuid::from_u128(0xaaaa_aaaa_0000_5000_8000_0000_0000_0002));
    const UNKNOWN_VOLUME: VolumeId =
        VolumeId(Uuid::from_u128(0xaaaa_aaaa_0000_5000_8000_0000_0000_0003));

    const MULTIPATH: &str = include_str!("../../tests/sys-trees/multipath.txt");
    const MULTIPATH_DYING: &str = include_str!("../../tests/sys-trees/multipath-dying.txt");
    const NO_MULTIPATH: &str = include_str!("../../tests/sys-trees/no-multipath.txt");

    const FIRST_CONTROLLER: &str = "devices/virtual/nvme-fabrics/ctl/nvme1";

    fn export(volume: VolumeId, generation: u64) -> ExportName {
        ExportName {
            instance: INSTANCE,
            volume,
            generation: Generation(generation),
            nonce: 0xab,
        }
    }

    fn device(minor: u32) -> DeviceNumber {
        DeviceNumber { major: 259, minor }
    }

    /// A recorded `/sys` tree in a directory of its own.
    struct RecordedTree {
        directory: TempDir,
    }

    impl RecordedTree {
        fn new(recording: &str) -> Self {
            let directory = tempfile::tempdir().unwrap();
            for line in recording.lines().filter(|line| !line.starts_with('#')) {
                if let Some((link, target)) = line.split_once(" -> ") {
                    let link = directory.path().join(link);
                    fs::create_dir_all(link.parent().unwrap()).unwrap();
                    symlink(target, link).unwrap();
                } else {
                    let (file, content) = line.split_once(" = ").unwrap();
                    let file = directory.path().join(file);
                    fs::create_dir_all(file.parent().unwrap()).unwrap();
                    fs::write(file, format!("{content}\n")).unwrap();
                }
            }
            Self { directory }
        }

        fn host(&self) -> NvmeHost {
            NvmeHost {
                sys_root: self.directory.path().to_path_buf(),
                fabrics_device: self.directory.path().join("nvme-fabrics"),
            }
        }

        fn write(&self, file: &str, content: &str) {
            fs::write(self.directory.path().join(file), content).unwrap();
        }

        fn read(&self, file: &str) -> String {
            fs::read_to_string(self.directory.path().join(file)).unwrap()
        }

        fn set_first_state(&self, state: &str) {
            self.write(&format!("{FIRST_CONTROLLER}/state"), &format!("{state}\n"));
        }
    }

    fn mount_of(minor: u32) -> MountEntry {
        MountEntry {
            mount_point: PathBuf::from("/staging"),
            device: device(minor),
            options: vec!["rw".to_string()],
            propagation: Propagation::Private,
            stopped_after_error: false,
        }
    }

    /// Records that know generation 9 of the first volume, on the device 259:2.
    fn records_with_generation_nine() -> (TempDir, StageRecords) {
        let directory = tempfile::tempdir().unwrap();
        let records = StageRecords::open(directory.path()).unwrap();
        let staged = StagedVolume {
            generation: Generation(9),
            device: device(2),
            staging: PathBuf::from("/staging"),
            write_error: None,
        };
        records.store(FIRST_VOLUME, &staged).unwrap();
        (directory, records)
    }

    #[test]
    fn connections_are_found_by_volume() {
        for (recording, first_controller, second_controller) in [
            (MULTIPATH, "nvme1", "nvme2"),
            (NO_MULTIPATH, "nvme0", "nvme1"),
        ] {
            let tree = RecordedTree::new(recording);
            let connection = |controller: &str, export| Connection {
                controller: controller.to_string(),
                export,
                state: ControllerState::Live,
            };
            assert_eq!(
                tree.host().connections_of(FIRST_VOLUME).unwrap(),
                [connection(first_controller, export(FIRST_VOLUME, 3))]
            );
            assert_eq!(
                tree.host().connections_of(SECOND_VOLUME).unwrap(),
                [connection(second_controller, export(SECOND_VOLUME, 4))]
            );
            assert_eq!(tree.host().connections_of(UNKNOWN_VOLUME).unwrap(), []);
        }
    }

    #[test]
    fn every_controller_state_is_read() {
        let tree = RecordedTree::new(MULTIPATH);
        for (text, state, is_alive) in [
            ("new", ControllerState::New, false),
            ("live", ControllerState::Live, true),
            ("resetting", ControllerState::Resetting, true),
            ("connecting", ControllerState::Connecting, true),
            ("deleting", ControllerState::Deleting, false),
            ("deleting (no IO)", ControllerState::DeletingNoIo, false),
            ("dead", ControllerState::Dead, false),
        ] {
            tree.set_first_state(text);
            let connections = tree.host().connections_of(FIRST_VOLUME).unwrap();
            assert_eq!(connections[0].state, state);
            assert_eq!(state.is_alive(), is_alive, "{text}");
        }
        tree.set_first_state("something new");
        assert!(tree.host().connections_of(FIRST_VOLUME).is_err());
        assert!(tree.host().connections_of(SECOND_VOLUME).is_ok());
    }

    #[test]
    fn disk_is_found_by_export_name_and_uuid() {
        for (recording, name, device) in [
            (MULTIPATH, "nvme1n1", device(2)),
            (NO_MULTIPATH, "nvme0n1", device(0)),
        ] {
            let tree = RecordedTree::new(recording);
            let disk = tree.host().only_disk_of(&export(FIRST_VOLUME, 3)).unwrap();
            assert_eq!(
                disk,
                Some(Disk {
                    name: name.to_string(),
                    device,
                    export: export(FIRST_VOLUME, 3),
                })
            );
        }
    }

    #[tokio::test]
    async fn disk_is_not_found_with_another_generation_or_uuid() {
        let tree = RecordedTree::new(MULTIPATH);
        let error = tree
            .host()
            .find_disk(&export(FIRST_VOLUME, 4), Duration::from_millis(1))
            .await
            .unwrap_err();
        assert!(matches!(error, FindDiskError::NotFound { .. }), "{error}");

        tree.write(
            "devices/virtual/nvme-subsystem/nvme-subsys1/nvme1n1/wwid",
            &format!("uuid.{SECOND_VOLUME}\n"),
        );
        let error = tree
            .host()
            .find_disk(&export(FIRST_VOLUME, 3), Duration::ZERO)
            .await
            .unwrap_err();
        assert!(matches!(error, FindDiskError::NotFound { .. }), "{error}");
    }

    #[tokio::test]
    async fn disk_that_exists_twice_is_not_used() {
        let tree = RecordedTree::new(MULTIPATH);
        let second_disk = "devices/virtual/nvme-subsystem/nvme-subsys2";
        tree.write(
            &format!("{second_disk}/subsysnqn"),
            &export(FIRST_VOLUME, 3).to_string(),
        );
        tree.write(
            &format!("{second_disk}/nvme2n1/wwid"),
            &format!("uuid.{FIRST_VOLUME}\n"),
        );
        let error = tree
            .host()
            .find_disk(&export(FIRST_VOLUME, 3), Duration::ZERO)
            .await
            .unwrap_err();
        assert!(matches!(error, FindDiskError::Several { .. }), "{error}");
    }

    /// The kernel shows a new disk in `/sys` a moment before it can be opened.
    #[tokio::test]
    async fn disk_that_cannot_be_opened_yet_is_waited_for() {
        let tree = RecordedTree::new(&MULTIPATH.replace("nvme1n1", "nvme999n1"));
        let error = tree
            .host()
            .find_disk(&export(FIRST_VOLUME, 3), Duration::from_millis(1))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("cannot open /dev/nvme999n1"),
            "{error}"
        );
    }

    /// The kernel answers with ENXIO for a disk that is just being added, and also for a socket.
    #[test]
    fn disk_that_is_just_being_added_counts_as_not_found() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        let _listener = UnixListener::bind(&socket).unwrap();
        let disk = Disk {
            name: format!("..{}", socket.display()),
            device: device(2),
            export: export(FIRST_VOLUME, 3),
        };
        let error = NvmeHost::default().open(&disk).unwrap_err();
        assert!(error.to_string().contains("os error 6"), "{error}");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn disk_without_a_working_connection_is_gone() {
        let tree = RecordedTree::new(MULTIPATH);
        let disk = tree.host().disks_of(FIRST_VOLUME).unwrap().pop().unwrap();
        let successor = Disk {
            device: device(9),
            ..disk.clone()
        };
        let use_of = async |disk: &Disk| {
            let limit = Duration::from_secs(20);
            tree.host().disk_use(disk, limit).await.unwrap()
        };
        assert_eq!(use_of(&successor).await, DiskUse::Gone);
        for state in ["deleting", "deleting (no IO)", "dead"] {
            tree.set_first_state(state);
            assert_eq!(use_of(&disk).await, DiskUse::Gone, "{state}");
        }
    }

    #[test]
    fn staged_disk_takes_its_generation_from_the_connection() {
        let (_directory, records) = records_with_generation_nine();
        for (recording, minor) in [(MULTIPATH, 2), (NO_MULTIPATH, 0)] {
            let tree = RecordedTree::new(recording);
            let found = |volume, mount: Option<&MountEntry>| {
                tree.host().staged_disk(volume, mount, &records).unwrap()
            };
            assert_eq!(found(FIRST_VOLUME, None), StagedDisk::NotMounted);
            assert_eq!(
                found(FIRST_VOLUME, Some(&mount_of(minor))),
                StagedDisk::Mounted {
                    generation: Some(Generation(3)),
                    alive: true
                }
            );
        }
    }

    #[test]
    fn staged_disk_without_a_working_connection_is_dead() {
        let (_directory, records) = records_with_generation_nine();
        let tree = RecordedTree::new(MULTIPATH);
        for (state, alive) in [
            ("connecting", true),
            ("resetting", true),
            ("deleting", false),
            ("dead", false),
        ] {
            tree.set_first_state(state);
            assert_eq!(
                tree.host()
                    .staged_disk(FIRST_VOLUME, Some(&mount_of(2)), &records)
                    .unwrap(),
                StagedDisk::Mounted {
                    generation: Some(Generation(3)),
                    alive
                },
                "{state}"
            );
        }
    }

    #[test]
    fn staged_disk_that_is_gone_takes_its_generation_from_the_record() {
        let (_directory, records) = records_with_generation_nine();
        let tree = RecordedTree::new(MULTIPATH_DYING);
        assert_eq!(
            tree.host().connections_of(FIRST_VOLUME).unwrap()[0].state,
            ControllerState::DeletingNoIo
        );
        assert_eq!(tree.host().disks_of(FIRST_VOLUME).unwrap(), []);
        for (mount, generation) in [(mount_of(2), Some(Generation(9))), (mount_of(3), None)] {
            assert_eq!(
                tree.host()
                    .staged_disk(FIRST_VOLUME, Some(&mount), &records)
                    .unwrap(),
                StagedDisk::Mounted {
                    generation,
                    alive: false
                }
            );
        }
    }

    /// While the kernel removes a disk, its entry in `block` goes first and that in `dev/block` a moment later.
    #[test]
    fn staged_disk_that_is_just_being_removed_is_not_somebody_elses() {
        let (_directory, records) = records_with_generation_nine();
        for (recording, name, minor) in [(MULTIPATH, "nvme1n1", 2), (NO_MULTIPATH, "nvme0n1", 0)] {
            let tree = RecordedTree::new(recording);
            fs::remove_file(tree.directory.path().join("block").join(name)).unwrap();
            assert_eq!(tree.host().disks_of(FIRST_VOLUME).unwrap(), []);
            let connection = tree.host().connections_of(FIRST_VOLUME).unwrap().remove(0);
            tree.write(
                &format!("class/nvme/{}/state", connection.controller),
                "deleting (no IO)\n",
            );
            assert_eq!(
                tree.host()
                    .staged_disk(FIRST_VOLUME, Some(&mount_of(minor)), &records)
                    .unwrap(),
                StagedDisk::Mounted {
                    generation: Some(Generation(3)),
                    alive: false
                },
                "{name}"
            );
        }
    }

    #[test]
    fn staged_disk_of_somebody_else_has_no_generation() {
        let (_directory, records) = records_with_generation_nine();
        let tree = RecordedTree::new(MULTIPATH);
        assert!(!tree.host().is_of_others(device(2), FIRST_VOLUME).unwrap());
        assert!(!tree.host().is_of_others(device(9), FIRST_VOLUME).unwrap());
        // The foreign NVMe disk, and the disk of the other volume.
        for minor in [0, 4] {
            let is_of_others = tree.host().is_of_others(device(minor), FIRST_VOLUME);
            assert!(is_of_others.unwrap());
            assert_eq!(
                tree.host()
                    .staged_disk(FIRST_VOLUME, Some(&mount_of(minor)), &records)
                    .unwrap(),
                StagedDisk::Mounted {
                    generation: None,
                    alive: true
                }
            );
        }
    }

    #[test]
    fn settings_go_where_requests_wait() {
        let tree = RecordedTree::new(MULTIPATH);
        let disk = &tree.host().disks_of(FIRST_VOLUME).unwrap()[0];
        tree.host().apply_settings(disk).unwrap();
        assert_eq!(
            tree.read("block/nvme1c1n1/queue/io_timeout").trim(),
            "600000"
        );
        assert_eq!(
            tree.read("block/nvme1n1/queue/discard_max_bytes").trim(),
            "0"
        );
        for untouched in ["nvme0n1", "nvme2c2n1"] {
            assert_eq!(
                tree.read(&format!("block/{untouched}/queue/io_timeout")),
                "30000\n"
            );
        }

        let tree = RecordedTree::new(NO_MULTIPATH);
        let disk = &tree.host().disks_of(FIRST_VOLUME).unwrap()[0];
        tree.host().apply_settings(disk).unwrap();
        assert_eq!(tree.read("block/nvme0n1/queue/io_timeout").trim(), "600000");
        assert_eq!(
            tree.read("block/nvme0n1/queue/discard_max_bytes").trim(),
            "0"
        );
        assert_eq!(tree.read("block/nvme1n1/queue/io_timeout"), "30000\n");
    }

    #[tokio::test]
    async fn deleting_never_touches_a_controller_that_inherited_the_name() {
        let tree = RecordedTree::new(MULTIPATH);
        let delete_file = format!("{FIRST_CONTROLLER}/delete_controller");
        tree.write(&delete_file, "");
        let gone = Connection {
            controller: "nvme1".to_string(),
            export: export(FIRST_VOLUME, 2),
            state: ControllerState::Live,
        };
        tree.host()
            .delete_and_wait(&gone, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(tree.read(&delete_file), "");
    }

    #[tokio::test]
    async fn deleting_reports_a_connection_that_stays() {
        let tree = RecordedTree::new(MULTIPATH);
        let delete_file = format!("{FIRST_CONTROLLER}/delete_controller");
        tree.write(&delete_file, "");
        let connection = tree
            .host()
            .connections_of(FIRST_VOLUME)
            .unwrap()
            .pop()
            .unwrap();
        let error = tree
            .host()
            .delete_and_wait(&connection, Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(matches!(error, DeleteError::StillThere { .. }), "{error}");
        // On a busy machine, the time can be up before the write has begun. It goes on all the same.
        let written = async {
            while tree.read(&delete_file) != "1" {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), written)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn abandoning_ends_the_requests_before_it_deletes_the_connection() {
        let tree = RecordedTree::new(MULTIPATH);
        let [reset_file, delete_file] = ["reset_controller", "delete_controller"]
            .map(|attribute| format!("{FIRST_CONTROLLER}/{attribute}"));
        // The connection of the other volume.
        let untouched = [&reset_file, &delete_file].map(|file| file.replace("nvme1", "nvme2"));
        for file in [&reset_file, &delete_file].into_iter().chain(&untouched) {
            tree.write(file, "");
        }
        let connection = &tree.host().connections_of(FIRST_VOLUME).unwrap()[0];
        let error = tree
            .host()
            .abandon_and_wait(connection, Duration::from_millis(500))
            .await
            .unwrap_err();
        assert!(matches!(error, DeleteError::StillThere { .. }), "{error}");
        assert_eq!(tree.read("block/nvme1c1n1/queue/io_timeout").trim(), "5000");
        assert_eq!(tree.read("block/nvme2c2n1/queue/io_timeout"), "30000\n");
        assert_eq!(
            (tree.read(&reset_file), tree.read(&delete_file)),
            ("1".into(), "1".into())
        );
        assert_eq!(untouched.map(|file| tree.read(&file)), ["", ""]);
    }

    /// The reset fails while the NAS is away. If somebody interrupts the command then, the connection stays in use.
    #[tokio::test]
    async fn abandoning_leaves_the_time_limit_alone_while_the_nas_is_away() {
        let tree = RecordedTree::new(MULTIPATH);
        fs::create_dir(
            tree.directory
                .path()
                .join(FIRST_CONTROLLER)
                .join("reset_controller"),
        )
        .unwrap();
        let delete_file = format!("{FIRST_CONTROLLER}/delete_controller");
        tree.write(&delete_file, "");
        let connection = &tree.host().connections_of(FIRST_VOLUME).unwrap()[0];
        tree.host()
            .abandon_and_wait(connection, Duration::from_millis(500))
            .await
            .unwrap_err();
        assert_eq!(tree.read("block/nvme1c1n1/queue/io_timeout"), "30000\n");
        assert_eq!(tree.read(&delete_file), "1");
    }

    #[tokio::test]
    async fn requests_get_their_time_back_only_if_it_was_changed() {
        let tree = RecordedTree::new(MULTIPATH);
        let changed = "block/nvme1c1n1/queue/io_timeout";
        let restore = || async {
            tree.host()
                .restore_request_timeout(&export(FIRST_VOLUME, 3), Duration::from_secs(20))
                .await
                .unwrap();
        };
        tree.write(changed, "5000\n");
        restore().await;
        assert_eq!(tree.read(changed), "600000");
        assert_eq!(tree.read("block/nvme2c2n1/queue/io_timeout"), "30000\n");
        // The kernel ends every value with a line break. If it is still there, nothing was written.
        tree.write(changed, "600000\n");
        restore().await;
        assert_eq!(tree.read(changed), "600000\n");
    }

    #[test]
    fn rescan_asks_only_the_controller_of_the_connection() {
        let tree = RecordedTree::new(MULTIPATH);
        let rescan_files = [FIRST_VOLUME, SECOND_VOLUME].map(|volume| {
            let connection = tree.host().connections_of(volume).unwrap().pop().unwrap();
            format!("class/nvme/{}/rescan_controller", connection.controller)
        });
        for rescan_file in &rescan_files {
            tree.write(rescan_file, "");
        }
        let connection = &tree.host().connections_of(FIRST_VOLUME).unwrap()[0];
        tree.host().rescan(connection).unwrap();
        assert_eq!(rescan_files.map(|file| tree.read(&file)), ["1", ""]);
    }

    fn connect_request(address: &str) -> ConnectRequest {
        ConnectRequest {
            export: export(FIRST_VOLUME, 3),
            address: address.parse().unwrap(),
            port: 4420,
            host: host_identity(INSTANCE, "node-1.example.org"),
        }
    }

    #[test]
    fn connect_request_is_one_line_with_every_option() {
        let host_id = host_identity(INSTANCE, "node-1.example.org").id;
        for address in ["192.0.2.10", "2001:db8:1::10"] {
            assert_eq!(
                connect_request(address).to_string(),
                format!(
                    "transport=tcp,traddr={address},trsvcid=4420,\
                     nqn=nqn.2026-12.de.huenix.ugreen-csi:01234567-89ab-4def-8123-456789abcdef:\
                     aaaaaaaa-0000-5000-8000-000000000001:3:00000000000000ab,\
                     hostnqn=nqn.2014-08.org.nvmexpress:uuid:{host_id},hostid={host_id},\
                     ctrl_loss_tmo=-1,reconnect_delay=5,nr_io_queues=4,queue_size=64"
                )
            );
        }
    }

    #[tokio::test]
    async fn connect_uses_an_existing_connection_with_the_same_name() {
        let tree = RecordedTree::new(MULTIPATH);
        tree.write("nvme-fabrics", "");
        let connection = tree
            .host()
            .connect(&connect_request("192.0.2.10"))
            .await
            .unwrap();
        assert_eq!(connection.controller, "nvme1");
        assert_eq!(tree.read("nvme-fabrics"), "");
    }

    #[tokio::test]
    async fn connect_refuses_while_another_connection_of_the_volume_is_left() {
        for (recording, generation) in [(MULTIPATH, 2), (MULTIPATH, 4), (MULTIPATH_DYING, 4)] {
            let tree = RecordedTree::new(recording);
            tree.write("nvme-fabrics", "");
            let request = ConnectRequest {
                export: export(FIRST_VOLUME, generation),
                ..connect_request("192.0.2.10")
            };
            let error = tree.host().connect(&request).await.unwrap_err();
            let ConnectError::InTheWay(connection) = error else {
                panic!("unexpected error: {error}");
            };
            assert_eq!(connection.export.generation, Generation(3));
            assert_eq!(tree.read("nvme-fabrics"), "");
        }
    }

    #[tokio::test]
    async fn connect_does_not_use_a_dying_connection_with_the_same_name() {
        let tree = RecordedTree::new(MULTIPATH_DYING);
        tree.write("nvme-fabrics", "");
        let error = tree
            .host()
            .connect(&connect_request("192.0.2.10"))
            .await
            .unwrap_err();
        assert!(matches!(error, ConnectError::InTheWay(_)), "{error}");
        assert_eq!(tree.read("nvme-fabrics"), "");
    }
}
