//! Checks, grows and prepares the ext4 file system on a volume's disk. It never creates one: a disk without a
//! file system is an error, whatever the reason.

use std::ffi::{CStr, OsStr};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use rustix::fs::{AtFlags, CWD, Dir, FileType, Gid, Mode, OFlags};
use thiserror::Error;
use tokio::time::Instant;

use super::helper::{self, HelperError, Task};
use super::mounts::top_mount;
use super::nvme::{Disk, NvmeHost, TunedDisk};
use super::{invalid_data, on_blocking_thread, while_doing};
use crate::process::{self, Limit, ProcessError};

/// A disk with an ext4 that is ready to be mounted. [`check`] makes one, or [`CheckedDisk::already_mounted`].
#[derive(Debug)]
pub struct CheckedDisk {
    pub(super) tuned: TunedDisk,
    pub(super) is_already_mounted: bool,
}

impl CheckedDisk {
    /// For a disk that [`NvmeHost::disk_use`] has found busy: its file system is still mounted on this node. One more
    /// mount shows the same file system, so there is nothing to check, and `e2fsck` would refuse the disk.
    ///
    /// If something other than a mount uses the disk, the kernel refuses to mount it.
    pub fn already_mounted(tuned: TunedDisk) -> Self {
        Self {
            tuned,
            is_already_mounted: true,
        }
    }

    pub(super) fn not_mounted(tuned: TunedDisk) -> Self {
        Self {
            tuned,
            is_already_mounted: false,
        }
    }
}

#[derive(Debug)]
pub enum CheckResult {
    Checked(CheckedDisk),
    /// There is no ext4. Whatever is there instead stays as it is.
    NoFileSystem,
    /// There are errors that need a person. Repairs that `e2fsck` made before it gave up stay; it only makes those
    /// that it calls safe.
    Damaged(String),
}

/// The disk could not be checked, so nothing is known about its file system.
#[derive(Debug, Error)]
pub enum CheckError {
    #[error("the check of {} did not work: {report}", path.display())]
    Unfinished { path: PathBuf, report: String },
    #[error(transparent)]
    Process(#[from] ProcessError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Checks the file system on a disk that is not mounted, and repairs what `e2fsck` calls safe to repair. A disk
/// without ext4 is never written to.
///
/// Await this in a spawned task that owns the volume's lock. `e2fsck` is never stopped, so if the future is
/// dropped, it goes on without anybody who keeps others away from the disk.
pub async fn check(disk: TunedDisk) -> Result<CheckResult, CheckError> {
    let (disk, superblock) = on_blocking_thread(move || {
        let superblock = Superblock::read(&disk.handle).map_err(while_doing(format!(
            "cannot read {}",
            disk.disk.path().display()
        )))?;
        Ok((disk, superblock))
    })
    .await?;
    if superblock.is_none() {
        return Ok(CheckResult::NoFileSystem);
    }

    let path = disk.disk.path();
    let arguments = [OsStr::new("-p"), path.as_os_str()];
    let output = process::run("e2fsck", &arguments, Limit::None).await?;
    result_of(disk, &output)
}

/// What the end of `e2fsck` means.
fn result_of(disk: TunedDisk, output: &Output) -> Result<CheckResult, CheckError> {
    match output.status.code() {
        Some(0) => Ok(CheckResult::Checked(CheckedDisk::not_mounted(disk))),
        // All errors are corrected. That can have cost a file.
        Some(1) => {
            tracing::warn!(
                volume = %disk.disk.export.volume,
                disk = disk.disk.name,
                "the check has repaired errors in the file system: {}",
                report_of(output).replace('\n', "; ")
            );
            Ok(CheckResult::Checked(CheckedDisk::not_mounted(disk)))
        }
        // The rest is a sum. 4 stands for errors that are left.
        Some(code) if code & 4 != 0 => Ok(CheckResult::Damaged(report_of(output))),
        // 2 asks for a restart of the machine; the manual does not say that it is harmless for a disk that is not
        // mounted, and by e2fsck's source it is only used for the machine's own root disk. So it is as unexpected
        // here as a check that broke off (8).
        Some(_) | None => Err(CheckError::Unfinished {
            path: disk.disk.path(),
            report: report_of(output),
        }),
    }
}

/// What a program has said, short enough for an error message in Kubernetes.
fn report_of(output: &Output) -> String {
    let text = [&output.stdout, &output.stderr]
        .map(|stream| String::from_utf8_lossy(stream).trim().to_string())
        .join("\n");
    format!("{} ({})", shorten(text.trim()), output.status)
}

/// Leaves out the middle of a long text. `e2fsck` says at the end why it has given up, after a line for every
/// repair.
fn shorten(text: &str) -> String {
    const FIRST: usize = 500;
    const LAST: usize = 1500;
    let characters = text.chars().count();
    if characters <= FIRST + LAST {
        return text.to_string();
    }
    let first: String = text.chars().take(FIRST).collect();
    let last: String = text.chars().skip(characters - LAST).collect();
    format!("{first}\n[...]\n{last}")
}

/// The few fields of an ext4 superblock that matter here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Superblock {
    block_size: u64,
    blocks: u64,
    first_block: u64,
    blocks_per_group: u64,
}

impl Superblock {
    const OFFSET: u64 = 1024;
    const SIZE: usize = 1024;

    /// `None` if there is no ext4, nor one of its predecessors.
    fn read(device: &File) -> io::Result<Option<Self>> {
        let mut content = [0; Self::SIZE];
        device.read_exact_at(&mut content, Self::OFFSET)?;
        Self::parse(&content)
    }

    fn parse(content: &[u8; Self::SIZE]) -> io::Result<Option<Self>> {
        const MAGIC: u64 = 0xef53;
        const FEATURE_64BIT: u64 = 0x80;
        let number = |offset: usize, length: usize| {
            content[offset..offset + length]
                .iter()
                .rev()
                .fold(0, |value, byte| value << 8 | u64::from(*byte))
        };
        if number(0x38, 2) != MAGIC {
            return Ok(None);
        }
        let block_size = u32::try_from(number(0x18, 4))
            .ok()
            .and_then(|exponent| 1024_u64.checked_shl(exponent))
            .filter(|block_size| (1024..=65536).contains(block_size))
            .ok_or_else(|| invalid_data("the superblock has no valid block size".to_string()))?;
        let high_blocks = if number(0x60, 4) & FEATURE_64BIT == 0 {
            0
        } else {
            number(0x150, 4)
        };
        Ok(Some(Self {
            block_size,
            blocks: high_blocks << 32 | number(0x4, 4),
            first_block: number(0x14, 4),
            blocks_per_group: number(0x20, 4),
        }))
    }

    fn missing_bytes(&self, disk_bytes: u64) -> u64 {
        (disk_bytes / self.block_size)
            .saturating_sub(self.blocks)
            .saturating_mul(self.block_size)
    }

    /// Whether the file system is as large as the disk allows. The kernel leaves out a last block group that
    /// could not even hold its own management data. With blocks of 4096 bytes, that is always less than 16 MiB.
    fn fills(&self, disk_bytes: u64) -> bool {
        const MOST_LEFT_OUT: u64 = 16 * 1024 * 1024;
        let missing = self.missing_bytes(disk_bytes);
        let ends_with_a_whole_group = self
            .blocks
            .checked_sub(self.first_block)
            .and_then(|blocks| blocks.checked_rem(self.blocks_per_group))
            == Some(0);
        missing == 0 || (missing < MOST_LEFT_OUT && ends_with_a_whole_group)
    }
}

#[derive(Debug, Error)]
pub enum GrowError {
    /// The new size has not arrived yet. Trying again later helps.
    #[error("{name} still has {actual_bytes} instead of {required_bytes} bytes")]
    DiskTooSmall {
        name: String,
        actual_bytes: u64,
        required_bytes: u64,
    },
    #[error("cannot grow the file system on {name}: {report}")]
    Failed { name: String, report: String },
    #[error(transparent)]
    Process(#[from] ProcessError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Grows the **mounted** file system to the size of its disk, if it is smaller. Await it in a spawned task that
/// owns the volume's lock, like [`check`].
///
/// With `required_bytes`, it first waits until the disk has at least that size, and success means that the file
/// system has it too. Ask for the new size with [`NvmeHost::rescan`] before.
pub async fn grow_if_smaller(
    host: &NvmeHost,
    disk: &Disk,
    required_bytes: Option<u64>,
    wait: Duration,
) -> Result<(), GrowError> {
    let disk_bytes = wait_for_size(host, disk, required_bytes.unwrap_or(0), wait).await?;
    if read_mounted_superblock(host, disk)
        .await?
        .missing_bytes(disk_bytes)
        == 0
    {
        return Ok(());
    }
    let output = process::run("resize2fs", &[disk.path().as_os_str()], Limit::None).await?;
    let grown = read_mounted_superblock(host, disk).await?;
    if output.status.success() && grown.fills(disk_bytes) {
        Ok(())
    } else {
        Err(GrowError::Failed {
            name: disk.name.clone(),
            report: report_of(&output),
        })
    }
}

async fn wait_for_size(
    host: &NvmeHost,
    disk: &Disk,
    required_bytes: u64,
    wait: Duration,
) -> Result<u64, GrowError> {
    const POLL_INTERVAL: Duration = Duration::from_millis(100);
    let deadline = Instant::now() + wait;
    loop {
        let actual_bytes = host.size_in_bytes(disk)?;
        if actual_bytes >= required_bytes {
            return Ok(actual_bytes);
        }
        if Instant::now() >= deadline {
            return Err(GrowError::DiskTooSmall {
                name: disk.name.clone(),
                actual_bytes,
                required_bytes,
            });
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn read_mounted_superblock(host: &NvmeHost, disk: &Disk) -> io::Result<Superblock> {
    let host = host.clone();
    let disk = disk.clone();
    on_blocking_thread(move || {
        Superblock::read(&host.open(&disk)?)?
            .ok_or_else(|| invalid_data(format!("{} has no ext4", disk.name)))
    })
    .await
}

/// Gives a volume to a group in the way Kubernetes does it for `fsGroup` (`pkg/volume/volume_linux.go`, v1.37):
/// everything belongs to the group, which may read and write it; directories also pass the group on to new
/// files. Symbolic links are not followed.
///
/// The root directory comes last. So if it is as it should be, everything is, and nothing has to be done.
pub async fn apply_group(root: &Path, group: u32) -> io::Result<()> {
    let root = root.to_path_buf();
    on_blocking_thread(move || {
        let group = Gid::from_raw(group);
        let directory = open_directory(CWD, &root).map_err(cannot_change(&root))?;
        let status = rustix::fs::fstat(&directory).map_err(cannot_change(&root))?;
        let mode = Mode::from_raw_mode(status.st_mode);
        if status.st_gid == group.as_raw() && mode.contains(DIRECTORY_MODE) {
            return Ok(());
        }
        change_directory(directory, &root, group, 0)
    })
    .await
}

const FILE_MODE: Mode = Mode::from_raw_mode(0o0660);
const DIRECTORY_MODE: Mode = Mode::from_raw_mode(0o2770);

/// Every level keeps a directory open, and a process may only have so many open files. Kubernetes has a limit as
/// well, by the length of the path.
const DEEPEST_LEVEL: u32 = 200;

fn cannot_change<Source: Into<io::Error>>(path: &Path) -> impl FnOnce(Source) -> io::Error {
    while_doing(format!("cannot set the group of {}", path.display()))
}

fn open_directory(parent: impl AsFd, name: impl rustix::path::Arg) -> io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    Ok(rustix::fs::openat(parent, name, flags, Mode::empty())?)
}

/// Changes the content of a directory and then the directory itself. Works with open directories instead of
/// paths, because a running container could replace a directory by a symbolic link in the meantime.
fn change_directory(directory: OwnedFd, path: &Path, group: Gid, level: u32) -> io::Result<()> {
    if level > DEEPEST_LEVEL {
        return Err(cannot_change(path)(io::Error::other(
            "too many levels of directories",
        )));
    }
    let mut directory = Dir::new(directory).map_err(cannot_change(path))?;
    while let Some(entry) = directory.read() {
        let entry = entry.map_err(cannot_change(path))?;
        let name = entry.file_name();
        if name != c"." && name != c".." {
            let parent = directory.fd().map_err(cannot_change(path))?;
            let entry_path = path.join(OsStr::from_bytes(name.to_bytes()));
            change_entry(parent, name, &entry_path, group, level)?;
        }
    }
    let directory = directory.fd().map_err(cannot_change(path))?;
    change_one(directory, DIRECTORY_MODE, group).map_err(cannot_change(path))
}

fn change_entry(
    parent: BorrowedFd<'_>,
    name: &CStr,
    path: &Path,
    group: Gid,
    level: u32,
) -> io::Result<()> {
    // Opened in this way, nothing happens to a device or a pipe, and a link stays a link.
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let entry =
        rustix::fs::openat(parent, name, flags, Mode::empty()).map_err(cannot_change(path))?;
    let status = rustix::fs::fstat(&entry).map_err(cannot_change(path))?;
    match FileType::from_raw_mode(status.st_mode) {
        FileType::Directory => {
            let directory = open_directory(&entry, c".").map_err(cannot_change(path))?;
            drop(entry);
            change_directory(directory, path, group, level + 1)
        }
        FileType::Symlink => change_group(entry.as_fd(), group).map_err(cannot_change(path)),
        FileType::RegularFile
        | FileType::Fifo
        | FileType::Socket
        | FileType::CharacterDevice
        | FileType::BlockDevice
        | FileType::Unknown => {
            change_one(entry.as_fd(), FILE_MODE, group).map_err(cannot_change(path))
        }
    }
}

fn change_group(entry: BorrowedFd<'_>, group: Gid) -> io::Result<()> {
    Ok(rustix::fs::chownat(
        entry,
        c"",
        None,
        Some(group),
        AtFlags::EMPTY_PATH,
    )?)
}

/// Sets the group and adds the permissions to those that are there.
fn change_one(entry: BorrowedFd<'_>, permissions: Mode, group: Gid) -> io::Result<()> {
    // Read before the group changes, because that takes some permissions away.
    let mode = Mode::from_raw_mode(rustix::fs::fstat(entry)?.st_mode);
    change_group(entry, group)?;
    // The kernel changes permissions only by path if the file was not really opened. This path leads to exactly
    // the open file.
    let path = format!("/proc/self/fd/{}", entry.as_raw_fd());
    Ok(rustix::fs::chmod(path, mode | permissions)?)
}

/// Writes everything back that applications have written to the file system mounted at `path`, and reports
/// whether it reached the NAS. If the time is up or the future is dropped, the work goes on, and the next call
/// waits for it and gets its error.
///
/// The kernel reports lost data only once: after [`HelperError::WriteLost`], the next call can succeed although data
/// is missing. So `note` gets the reason, as soon as it is known and also if nobody waits for it any more.
///
/// `forget_sync` is for the time when another file system is mounted at `path`.
pub async fn sync(
    path: &Path,
    limit: Duration,
    note: impl FnOnce(&str) + Send + 'static,
) -> Result<(), HelperError> {
    helper::sync(path, limit, note).await.map(drop)
}

/// Makes sure that the next [`sync`] of `path` does not get the error of the file system that was there before.
pub(super) fn forget_sync(path: &Path) {
    helper::forget(Task::Sync, path);
}

#[derive(Debug, Error)]
pub(super) enum SyncError {
    /// The kernel could not write something back. It tells that only once.
    #[error(transparent)]
    WriteLost(io::Error),
    /// The kernel was not even asked, so it can still tell what is lost.
    #[error(transparent)]
    NotDone(#[from] io::Error),
}

/// The part of [`sync`] that runs in a process of its own.
pub(super) fn sync_here(path: &Path) -> Result<(), SyncError> {
    let action = format!("cannot write back {}", path.display());
    // Without a mount, this would write back the node's own disk and report success.
    let Some(mount) = top_mount(path)? else {
        let error = io::Error::other("nothing is mounted there");
        return Err(while_doing(action)(error).into());
    };
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let root = rustix::fs::open(&mount.mount_point, flags, Mode::empty())
        .map_err(while_doing(action.clone()))?;
    rustix::fs::syncfs(&root)
        // When ext4 has stopped after an error, kernels before 6.15 write nothing any more and yet report success.
        // This second question they answer with an error.
        .and_then(|()| rustix::fs::fsync(&root))
        .map_err(|error| SyncError::WriteLost(while_doing(action)(error)))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    use uuid::Uuid;

    use super::*;
    use crate::names::VolumeId;
    use crate::node::DeviceNumber;
    use crate::node::fake_machine::attachment;
    use crate::test_log;

    const MIB: u64 = 1024 * 1024;

    fn superblock(blocks: u64) -> Superblock {
        Superblock {
            block_size: 4096,
            blocks,
            first_block: 0,
            blocks_per_group: 32768,
        }
    }

    #[test]
    fn superblock_is_read() {
        let mut content = [0; Superblock::SIZE];
        assert_eq!(Superblock::parse(&content).unwrap(), None);

        content[0x4..0x8].copy_from_slice(&76800_u32.to_le_bytes());
        content[0x18..0x1c].copy_from_slice(&2_u32.to_le_bytes());
        content[0x20..0x24].copy_from_slice(&32768_u32.to_le_bytes());
        content[0x38..0x3a].copy_from_slice(&[0x53, 0xef]);
        content[0x150..0x154].copy_from_slice(&1_u32.to_le_bytes());
        assert_eq!(
            Superblock::parse(&content).unwrap(),
            Some(superblock(76800))
        );

        content[0x60..0x64].copy_from_slice(&0x2c2_u32.to_le_bytes());
        assert_eq!(
            Superblock::parse(&content).unwrap(),
            Some(superblock((1 << 32) + 76800))
        );

        for nonsense in [7, 54, 64, u32::MAX] {
            content[0x18..0x1c].copy_from_slice(&nonsense.to_le_bytes());
            assert!(Superblock::parse(&content).is_err());
        }
    }

    #[test]
    fn file_system_fills_the_disk_if_only_a_useless_rest_is_missing() {
        let one_gibibyte = superblock(262_144);
        assert!(one_gibibyte.fills(1024 * MIB));
        assert!(one_gibibyte.fills(1024 * MIB + 4095));
        assert!(one_gibibyte.fills(1030 * MIB));
        assert!(!one_gibibyte.fills(1040 * MIB));
        assert!(!one_gibibyte.fills(2048 * MIB));
        let part_of_a_group = superblock(262_144 + 25_600);
        assert!(part_of_a_group.fills(1124 * MIB));
        assert!(!part_of_a_group.fills(1125 * MIB));
        assert_eq!(part_of_a_group.missing_bytes(1125 * MIB), MIB);
    }

    /// `e2fsck -p` lists its repairs first and says last why it has given up.
    #[test]
    fn long_report_keeps_its_beginning_and_its_end() {
        let repairs = "Inode 12 ref count is 2, should be 1.  FIXED.\n".repeat(100);
        let output = Output {
            status: ExitStatus::from_raw(4 << 8),
            stdout: format!("recovering journal\n{repairs}Unattached inode 92\n").into_bytes(),
            stderr: b"RUN fsck MANUALLY.\n".to_vec(),
        };
        let report = report_of(&output);
        assert!(report.starts_with("recovering journal\n"), "{report}");
        assert!(report.contains("\n[...]\n"), "{report}");
        let end = "Unattached inode 92\nRUN fsck MANUALLY. (exit status: 4)";
        assert!(report.ends_with(end), "{report}");
        assert!(report.len() < 2100, "{}", report.len());

        let short = Output {
            stdout: b"clean\n".to_vec(),
            stderr: Vec::new(),
            ..output
        };
        assert_eq!(report_of(&short), "clean (exit status: 4)");
    }

    /// `e2fsck -p` can also remove a damaged file, and nobody else would ever hear of it.
    #[test]
    fn log_tells_what_a_check_has_repaired() {
        test_log::start();
        for (code, expected_lines) in [(0, 0), (1, 1)] {
            let volume = VolumeId(Uuid::new_v4());
            let mut export = attachment(1).export;
            export.volume = volume;
            let disk = TunedDisk {
                disk: Disk {
                    name: "nvme0n1".to_string(),
                    device: DeviceNumber {
                        major: 259,
                        minor: 0,
                    },
                    export,
                },
                handle: File::open("/dev/null").unwrap(),
            };
            let output = Output {
                status: ExitStatus::from_raw(code << 8),
                stdout: b"Entry 'file' has an unused inode.  CLEARED.\n11/64 files\n".to_vec(),
                stderr: Vec::new(),
            };
            let result = result_of(disk, &output).unwrap();
            assert!(matches!(result, CheckResult::Checked(_)), "{result:?}");
            let lines = test_log::lines_with(&volume.to_string());
            assert_eq!(lines.len(), expected_lines, "{lines:?}");
            for line in lines {
                for part in ["WARN", "has repaired errors", "Entry 'file'", "11/64 files"] {
                    assert!(line.contains(part), "{line}");
                }
            }
        }
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Everything here keeps the group of the test's own user, because only root can choose another.
    #[tokio::test]
    async fn apply_group_sets_the_modes_of_kubernetes() {
        let outside = tempfile::NamedTempFile::new().unwrap();
        set_mode(outside.path(), 0o600);
        let volume = tempfile::tempdir().unwrap();
        let root = volume.path();
        let directory = root.join("data");
        let file = directory.join("table");
        let program = directory.join("program");
        fs::create_dir(&directory).unwrap();
        fs::write(&file, "").unwrap();
        fs::write(&program, "").unwrap();
        symlink(outside.path(), directory.join("link")).unwrap();
        symlink("/nonexistent", root.join("broken link")).unwrap();
        set_mode(&program, 0o4711);
        set_mode(&file, 0o600);
        set_mode(&directory, 0o700);
        set_mode(root, 0o755);

        let group = fs::metadata(root).unwrap().gid();
        apply_group(root, group).await.unwrap();

        assert_eq!(mode_of(root), 0o2775);
        assert_eq!(mode_of(&directory), 0o2770);
        assert_eq!(mode_of(&file), 0o660);
        assert_eq!(mode_of(&program), 0o4771);
        assert_eq!(mode_of(outside.path()), 0o600);
    }

    #[tokio::test]
    async fn apply_group_leaves_a_finished_volume_alone() {
        let volume = tempfile::tempdir().unwrap();
        let file = volume.path().join("private");
        fs::write(&file, "").unwrap();
        set_mode(&file, 0o600);
        set_mode(volume.path(), 0o2770);
        let group = fs::metadata(volume.path()).unwrap().gid();
        apply_group(volume.path(), group).await.unwrap();
        assert_eq!(mode_of(&file), 0o600);
    }

    #[tokio::test]
    async fn apply_group_marks_the_root_only_when_everything_is_done() {
        let volume = tempfile::tempdir().unwrap();
        let root = volume.path();
        let mut deepest = root.to_path_buf();
        for _ in 0..=DEEPEST_LEVEL {
            deepest.push("d");
        }
        fs::create_dir_all(&deepest).unwrap();
        set_mode(root, 0o755);
        let group = fs::metadata(root).unwrap().gid();

        let error = apply_group(root, group).await.unwrap_err();
        assert!(error.to_string().contains("too many levels"), "{error}");
        assert_eq!(mode_of(root), 0o755);

        fs::remove_dir(&deepest).unwrap();
        apply_group(root, group).await.unwrap();
        assert_eq!(mode_of(root), 0o2775);
        assert_eq!(mode_of(&root.join("d/d/d")) & 0o2770, 0o2770);
    }

    #[test]
    fn nothing_is_written_back_where_nothing_is_mounted() {
        let directory = tempfile::tempdir().unwrap();
        let error = sync_here(directory.path()).unwrap_err();
        assert!(matches!(error, SyncError::NotDone(_)), "{error}");
        assert!(error.to_string().contains("nothing is mounted"), "{error}");
    }
}
