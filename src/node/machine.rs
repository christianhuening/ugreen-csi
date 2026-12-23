//! What the sequences in [`super::volume`] need from the node. The tests put a fake in its place.

use std::collections::BTreeSet;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use rustix::fs::StatVfs;
use tokio::sync::watch;

use super::check::StagedDisk;
use super::filesystem::{self, CheckError, CheckResult, CheckedDisk, GrowError};
use super::helper::HelperError;
use super::mounts::{self, MountEntry, MountOptions};
use super::nvme::{
    ConnectError, ConnectRequest, Connection, DeleteError, Disk, DiskUse, FindDiskError, NvmeHost,
    TunedDisk,
};
use super::stage_record::StageRecords;
use super::{DeviceNumber, on_blocking_thread, while_doing};
use crate::names::{ExportName, Generation, VolumeId};

/// How long to wait for the kernel or the NAS. Kubernetes waits for two minutes for an answer. What takes longer
/// goes on, and the next call finds its result or waits for it.
mod limit {
    use std::time::Duration;

    /// Together less than two minutes, so that Kubernetes learns the reason while the NAS is away.
    pub const SYNC: Duration = Duration::from_secs(45);
    pub const UNMOUNT: Duration = Duration::from_secs(45);
    pub const DISK_USE: Duration = Duration::from_secs(10);
    pub const RESTORE_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

    pub const DELETE_CONNECTION: Duration = Duration::from_secs(60);
    pub const FIND_DISK: Duration = Duration::from_secs(30);
    pub const NEW_SIZE: Duration = Duration::from_secs(30);
    pub const STATISTICS: Duration = Duration::from_secs(10);
}

/// The steps themselves. Every method does one thing, and none of them decides anything.
pub trait Machine: Send + Sync + 'static {
    /// Why this node cannot take volumes at the moment, or `None` if it can.
    fn problem(&self) -> Option<String>;

    fn top_mount(&self, path: &Path) -> io::Result<Option<MountEntry>>;
    /// All disks that are mounted at a path, also those that another mount covers.
    fn disks_at(&self, path: &Path) -> io::Result<Vec<DeviceNumber>>;
    /// The paths other than `staging` at which the volume is mounted.
    fn mounted_elsewhere(&self, volume: VolumeId, staging: &Path) -> io::Result<BTreeSet<PathBuf>>;
    fn staged_disk(&self, volume: VolumeId, mount: Option<&MountEntry>) -> io::Result<StagedDisk>;
    /// Where the volume was staged last, or `None` if no usable record tells it.
    fn staging_path(&self, volume: VolumeId) -> Option<PathBuf>;

    fn connections_of(&self, volume: VolumeId) -> io::Result<Vec<Connection>>;
    fn disks_of(&self, volume: VolumeId) -> io::Result<Vec<Disk>>;
    /// **Loses what has not reached the NAS.** See [`NvmeHost::delete_and_wait`].
    fn delete_connection(
        &self,
        connection: &Connection,
    ) -> impl Future<Output = Result<(), DeleteError>> + Send;
    fn connect(
        &self,
        request: &ConnectRequest,
    ) -> impl Future<Output = Result<Connection, ConnectError>> + Send;
    fn find_disk(
        &self,
        export: &ExportName,
    ) -> impl Future<Output = Result<Disk, FindDiskError>> + Send;
    fn tune(&self, disk: &Disk) -> impl Future<Output = io::Result<TunedDisk>> + Send;
    /// Changes nothing if the time limit is right, which it normally is.
    fn restore_request_timeout(
        &self,
        export: &ExportName,
    ) -> impl Future<Output = io::Result<()>> + Send;
    fn disk_use(&self, disk: &Disk) -> impl Future<Output = Result<DiskUse, HelperError>> + Send;
    fn rescan(&self, connection: &Connection) -> io::Result<()>;

    fn check(
        &self,
        disk: TunedDisk,
    ) -> impl Future<Output = Result<CheckResult, CheckError>> + Send;
    fn mount(
        &self,
        disk: CheckedDisk,
        staging: &Path,
        options: &MountOptions,
    ) -> impl Future<Output = io::Result<MountEntry>> + Send;
    /// Returns the size of the disk. With `required_bytes`, it has at least this size.
    fn grow(
        &self,
        disk: &Disk,
        required_bytes: Option<u64>,
    ) -> impl Future<Output = Result<u64, GrowError>> + Send;
    fn apply_group(&self, root: &Path, group: u32) -> impl Future<Output = io::Result<()>> + Send;
    fn statistics(&self, path: &Path) -> impl Future<Output = io::Result<StatVfs>> + Send;

    /// Shows a staging mount in a pod's directory, which is created if it does not exist.
    fn show_in_pod(&self, staging: &MountEntry, target: &Path, read_only: bool) -> io::Result<()>;
    /// Writes a mounted disk back. Notes at once if something is lost, because the kernel tells it only once. Without a
    /// `generation`, it is not a disk of this volume, and nothing is noted.
    fn sync(
        &self,
        volume: VolumeId,
        generation: Option<Generation>,
        mount: &MountEntry,
    ) -> impl Future<Output = Result<(), HelperError>> + Send;
    /// Why something that was written to the mounted disk is lost, as far as it is noted.
    fn write_error(&self, volume: VolumeId, mount: &MountEntry) -> Option<String>;
    fn unmount_all(&self, path: &Path) -> impl Future<Output = Result<(), HelperError>> + Send;
    /// Removes an empty directory, if it exists.
    fn remove_directory(&self, path: &Path) -> io::Result<()>;
    /// Removes what the node has written down about a volume.
    fn forget(&self, volume: VolumeId) -> io::Result<()>;
}

/// The node on which this program runs.
pub struct ThisNode {
    pub nvme: NvmeHost,
    pub records: StageRecords,
    pub problem: watch::Receiver<Option<String>>,
}

impl Machine for ThisNode {
    fn problem(&self) -> Option<String> {
        self.problem.borrow().clone()
    }

    fn top_mount(&self, path: &Path) -> io::Result<Option<MountEntry>> {
        mounts::top_mount(path)
    }

    fn disks_at(&self, path: &Path) -> io::Result<Vec<DeviceNumber>> {
        mounts::disks_at(path)
    }

    fn mounted_elsewhere(&self, volume: VolumeId, staging: &Path) -> io::Result<BTreeSet<PathBuf>> {
        let disks = self.nvme.disks_of(volume)?;
        let disks: Vec<_> = disks.iter().map(|disk| disk.device).collect();
        mounts::mounted_elsewhere(staging, &disks)
    }

    fn staged_disk(&self, volume: VolumeId, mount: Option<&MountEntry>) -> io::Result<StagedDisk> {
        self.nvme.staged_disk(volume, mount, &self.records)
    }

    fn staging_path(&self, volume: VolumeId) -> Option<PathBuf> {
        Some(self.records.staged_volume(volume)?.staging)
    }

    fn connections_of(&self, volume: VolumeId) -> io::Result<Vec<Connection>> {
        self.nvme.connections_of(volume)
    }

    fn disks_of(&self, volume: VolumeId) -> io::Result<Vec<Disk>> {
        self.nvme.disks_of(volume)
    }

    async fn delete_connection(&self, connection: &Connection) -> Result<(), DeleteError> {
        self.nvme
            .delete_and_wait(connection, limit::DELETE_CONNECTION)
            .await
    }

    async fn connect(&self, request: &ConnectRequest) -> Result<Connection, ConnectError> {
        self.nvme.connect(request).await
    }

    async fn find_disk(&self, export: &ExportName) -> Result<Disk, FindDiskError> {
        self.nvme.find_disk(export, limit::FIND_DISK).await
    }

    async fn tune(&self, disk: &Disk) -> io::Result<TunedDisk> {
        self.nvme.tune(disk).await
    }

    async fn restore_request_timeout(&self, export: &ExportName) -> io::Result<()> {
        self.nvme
            .restore_request_timeout(export, limit::RESTORE_REQUEST_TIMEOUT)
            .await
    }

    async fn disk_use(&self, disk: &Disk) -> Result<DiskUse, HelperError> {
        self.nvme.disk_use(disk, limit::DISK_USE).await
    }

    fn rescan(&self, connection: &Connection) -> io::Result<()> {
        self.nvme.rescan(connection)
    }

    async fn check(&self, disk: TunedDisk) -> Result<CheckResult, CheckError> {
        filesystem::check(disk).await
    }

    async fn mount(
        &self,
        disk: CheckedDisk,
        staging: &Path,
        options: &MountOptions,
    ) -> io::Result<MountEntry> {
        mounts::mount_ext4(disk, &self.records, staging, options).await
    }

    async fn grow(&self, disk: &Disk, required_bytes: Option<u64>) -> Result<u64, GrowError> {
        filesystem::grow_if_smaller(&self.nvme, disk, required_bytes, limit::NEW_SIZE).await?;
        Ok(self.nvme.size_in_bytes(disk)?)
    }

    async fn apply_group(&self, root: &Path, group: u32) -> io::Result<()> {
        filesystem::apply_group(root, group).await
    }

    async fn statistics(&self, path: &Path) -> io::Result<StatVfs> {
        // ext4 answers from memory, so this does not wait for the NAS. The limit is a precaution.
        let root = path.to_path_buf();
        let look = on_blocking_thread(move || Ok(rustix::fs::statvfs(&root)?));
        tokio::time::timeout(limit::STATISTICS, look)
            .await
            .map_err(io::Error::from)
            .flatten()
            .map_err(while_doing(format!("cannot look at {}", path.display())))
    }

    fn show_in_pod(&self, staging: &MountEntry, target: &Path, read_only: bool) -> io::Result<()> {
        // This does not touch what is mounted there.
        match DirBuilder::new().mode(0o750).create(target) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(while_doing(
                format!("cannot create {}", target.display()),
            )(error)),
            Ok(()) | Err(_) => {
                let mount = mounts::place_private_clone(staging, target, read_only)?;
                // If the directory was written back before, that was about another disk.
                filesystem::forget_sync(&mount.mount_point);
                Ok(())
            }
        }
    }

    async fn sync(
        &self,
        volume: VolumeId,
        generation: Option<Generation>,
        mount: &MountEntry,
    ) -> Result<(), HelperError> {
        let write_back =
            generation.map(|generation| self.records.begin_write_back(volume, generation, mount));
        filesystem::sync(&mount.mount_point, limit::SYNC, move |reason| {
            if let Some(write_back) = write_back {
                write_back.note_lost_write(reason);
            }
        })
        .await
    }

    fn write_error(&self, volume: VolumeId, mount: &MountEntry) -> Option<String> {
        self.records.write_error(volume, mount.device)
    }

    async fn unmount_all(&self, path: &Path) -> Result<(), HelperError> {
        mounts::unmount_all(path, limit::UNMOUNT).await
    }

    fn remove_directory(&self, path: &Path) -> io::Result<()> {
        match fs::remove_dir(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(while_doing(format!(
                "cannot remove {}",
                path.display()
            ))(error)),
            Ok(()) | Err(_) => Ok(()),
        }
    }

    fn forget(&self, volume: VolumeId) -> io::Result<()> {
        self.records.remove(volume)
    }
}
