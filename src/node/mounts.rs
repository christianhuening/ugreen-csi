//! Finds, makes and removes mounts.
//!
//! What is mounted is read from `/proc/self/mountinfo` alone. A mounted path is never looked at itself, because
//! that waits for the NAS.

use std::collections::BTreeSet;
use std::ffi::{CString, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::fs::{AtFlags, CWD, StatxFlags};
use rustix::mount::{MountFlags, MoveMountFlags, OpenTreeFlags, UnmountFlags};
use thiserror::Error;

use super::filesystem::{self, CheckedDisk};
use super::helper::{self, HelperError, Task};
use super::stage_record::{StageRecords, StagedVolume};
use super::step::{self, Step};
use super::{DeviceNumber, invalid_data, on_blocking_thread, while_doing};
use crate::sys;

const MOUNT_TABLE: &str = "/proc/self/mountinfo";

/// The uppermost mount at a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountEntry {
    /// The path without symbolic links.
    pub mount_point: PathBuf,
    pub device: DeviceNumber,
    /// The options of this mount, such as `ro`. Other mounts of the same disk can have different ones.
    pub options: Vec<String>,
    pub propagation: Propagation,
    /// ext4 has found an error and does not write any more, whatever `options` say. This holds for every mount of the
    /// disk, until the last one is gone. Only kernels from 6.15 on tell it.
    pub stopped_after_error: bool,
}

impl MountEntry {
    pub fn is_read_only(&self) -> bool {
        self.options.iter().any(|option| option == "ro")
    }
}

/// What happens to mounts that are made below a mount later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Propagation {
    /// They stay here.
    Private,
    /// They also appear in the linked mounts, for example on the host, and the other way round.
    Shared,
    /// They stay here, but those of the linked mounts appear here.
    ReceivesOnly,
}

/// The uppermost mount at `path`, or `None` if nothing is mounted exactly there.
pub fn top_mount(path: &Path) -> io::Result<Option<MountEntry>> {
    Ok(top_of(mounts_at(path)?)?.map(|mount| mount.entry))
}

/// The disks that are mounted at exactly this path, in no particular order.
pub fn disks_at(path: &Path) -> io::Result<Vec<DeviceNumber>> {
    let mounts = mounts_at(path)?.into_iter();
    Ok(mounts.map(|mount| mount.entry.device).collect())
}

/// All mounts at exactly this path, in no particular order.
fn mounts_at(path: &Path) -> io::Result<Vec<MountLine>> {
    let Some(path) = resolve(path)? else {
        return Ok(Vec::new());
    };
    mounts_in(&read_mount_table()?, &path)
}

fn read_mount_table() -> io::Result<Vec<u8>> {
    fs::read(MOUNT_TABLE).map_err(while_doing(format!("cannot read {MOUNT_TABLE}")))
}

/// Every mount of one of these disks.
pub fn mounts_of(disks: &[DeviceNumber]) -> io::Result<Vec<MountEntry>> {
    mounts_of_in(&read_mount_table()?, disks)
}

fn mounts_of_in(table: &[u8], disks: &[DeviceNumber]) -> io::Result<Vec<MountEntry>> {
    let mounts = parse_table(table)?.into_iter().map(|mount| mount.entry);
    Ok(mounts
        .filter(|mount| disks.contains(&mount.device))
        .collect())
}

/// The paths other than `staging` at which a volume is mounted: the directories of pods, and what Kubernetes
/// derives from them for single containers. `disks` are the volume's disks that still exist. Those that are gone
/// are recognised by the layers at the staging path.
pub fn mounted_elsewhere(staging: &Path, disks: &[DeviceNumber]) -> io::Result<BTreeSet<PathBuf>> {
    let layers = mounts_at(staging)?;
    let mut all_disks: Vec<DeviceNumber> = layers.iter().map(|mount| mount.entry.device).collect();
    all_disks.extend(disks);
    let mounts = mounts_of(&all_disks)?.into_iter();
    let mut mount_points: BTreeSet<PathBuf> = mounts.map(|mount| mount.mount_point).collect();
    for layer in &layers {
        mount_points.remove(&layer.entry.mount_point);
    }
    Ok(mount_points)
}

/// The mount through which a path is reached. Looks at the path itself, so it is not meant for a volume.
pub fn mount_containing(path: &Path) -> io::Result<MountEntry> {
    let status = rustix::fs::statx(CWD, path, AtFlags::empty(), StatxFlags::MNT_ID)
        .map_err(while_doing(format!("cannot look at {}", path.display())))?;
    parse_table(&read_mount_table()?)?
        .into_iter()
        .find(|mount| {
            status.stx_mask & StatxFlags::MNT_ID.bits() != 0 && mount.id == status.stx_mnt_id
        })
        .map(|mount| mount.entry)
        .ok_or_else(|| io::Error::other(format!("the mount of {} is unknown", path.display())))
}

/// The path without symbolic links, as the kernel writes it in the mount table. The last part is taken as it is,
/// because looking at it would touch what is mounted there. `None` if the directory above it does not exist.
fn resolve(path: &Path) -> io::Result<Option<PathBuf>> {
    if !path.is_absolute() {
        return Err(invalid_path(path));
    }
    let Some(parent) = path.parent() else {
        return Ok(Some(path.to_path_buf()));
    };
    let name = path.file_name().ok_or_else(|| invalid_path(path))?;
    match parent.canonicalize() {
        Ok(parent) => Ok(Some(parent.join(name))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(while_doing(format!("cannot resolve {}", parent.display()))(
            error,
        )),
    }
}

fn resolve_existing(path: &Path) -> io::Result<PathBuf> {
    resolve(path)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("the directory above {} does not exist", path.display()),
        )
    })
}

fn invalid_path(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} is not a complete path", path.display()),
    )
}

/// One line of the mount table.
struct MountLine {
    /// Belongs to this mount until it is completely removed. Then the kernel gives it out again.
    id: u64,
    /// The mount that this one lies in or, if both have the same path, on.
    parent: u64,
    entry: MountEntry,
}

fn mounts_in(table: &[u8], path: &Path) -> io::Result<Vec<MountLine>> {
    let mut mounts = parse_table(table)?;
    mounts.retain(|mount| mount.entry.mount_point == path);
    Ok(mounts)
}

fn parse_table(table: &[u8]) -> io::Result<Vec<MountLine>> {
    let lines = table.split(|byte| *byte == b'\n');
    lines
        .filter(|line| !line.is_empty())
        .map(|line| {
            parse_line(line).ok_or_else(|| {
                let line = String::from_utf8_lossy(line);
                invalid_data(format!("cannot understand {line:?} in {MOUNT_TABLE}"))
            })
        })
        .collect()
}

/// The uppermost of all mounts at one path.
fn top_of(mut mounts: Vec<MountLine>) -> io::Result<Option<MountLine>> {
    // Neither the order of the lines nor the numbers tell what lies on top, only the parents do.
    let covered: Vec<u64> = mounts.iter().map(|mount| mount.parent).collect();
    mounts.retain(|mount| !covered.contains(&mount.id));
    let top = mounts.pop();
    if let (Some(top), Some(_)) = (&top, mounts.first()) {
        // This happens if something was mounted over a directory above. A wrong guess could take a dead disk
        // for a living one.
        return Err(invalid_data(format!(
            "cannot tell which mount at {} is visible",
            top.entry.mount_point.display()
        )));
    }
    Ok(top)
}

/// Reads `<id> <parent> <device> <root> <mount point> <options> [<optional field>...] - <type> <source>
/// <options of the file system>`.
fn parse_line(line: &[u8]) -> Option<MountLine> {
    let mut fields = line.split(|byte| *byte == b' ');
    let mut next_text = || std::str::from_utf8(fields.next()?).ok();
    let id = next_text()?.parse().ok()?;
    let parent = next_text()?.parse().ok()?;
    let device = next_text()?.parse().ok()?;
    let mount_point = unescape(fields.nth(1)?);
    let options = std::str::from_utf8(fields.next()?).ok()?;
    let mut propagation = Propagation::Private;
    loop {
        let field = fields.next()?;
        if field == b"-" {
            break;
        }
        if field.starts_with(b"shared:") {
            propagation = Propagation::Shared;
        } else if field.starts_with(b"master:") && propagation == Propagation::Private {
            propagation = Propagation::ReceivesOnly;
        }
    }
    // Not read as text, because other file systems can write anything there.
    let mut file_system_options = fields.nth(2)?.split(|byte| *byte == b',');
    Some(MountLine {
        id,
        parent,
        entry: MountEntry {
            mount_point,
            device,
            options: options.split(',').map(str::to_string).collect(),
            propagation,
            stopped_after_error: file_system_options.any(|option| option == b"emergency_ro"),
        },
    })
}

/// The kernel writes blanks, tabs, line breaks and backslashes as a backslash and three octal digits.
fn unescape(field: &[u8]) -> PathBuf {
    let mut path = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((first, others)) = rest.split_first() {
        let escaped = (*first == b'\\')
            .then(|| others.split_at_checked(3))
            .flatten()
            .and_then(|(digits, after)| {
                let digits = std::str::from_utf8(digits).ok()?;
                Some((u8::from_str_radix(digits, 8).ok()?, after))
            });
        let (byte, after) = escaped.unwrap_or((*first, others));
        path.push(byte);
        rest = after;
    }
    PathBuf::from(OsString::from_vec(path))
}

/// Mount options that a StorageClass may ask for. All others are refused, because some of them, such as
/// `nobarrier` and `data=writeback`, break the promise that a confirmed write is safe.
///
/// With `ro`, the file system can neither grow nor be given to a group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountOptions {
    flags: MountFlags,
    commit_seconds: Option<u32>,
}

#[derive(Debug, Error)]
#[error(
    "the mount option {0:?} is not supported, only ro, nodev, nosuid, noexec, atime, noatime, relatime, strictatime, \
     diratime, nodiratime and commit=<seconds>"
)]
pub struct UnsupportedMountOption(String);

impl MountOptions {
    /// Takes one option per element, as in a CSI request. Of options that exclude each other, the last one counts.
    pub fn parse(options: &[impl AsRef<str>]) -> Result<Self, UnsupportedMountOption> {
        let access_times = MountFlags::NOATIME | MountFlags::STRICTATIME;
        let mut flags = MountFlags::empty();
        let mut commit_seconds = None;
        for option in options.iter().map(AsRef::as_ref) {
            match option {
                "ro" => flags |= MountFlags::RDONLY,
                "nodev" => flags |= MountFlags::NODEV,
                "nosuid" => flags |= MountFlags::NOSUID,
                "noexec" => flags |= MountFlags::NOEXEC,
                // `relatime` is what the kernel does without any flag.
                "atime" | "relatime" => flags -= access_times,
                "noatime" => flags = (flags - access_times) | MountFlags::NOATIME,
                "strictatime" => flags = (flags - access_times) | MountFlags::STRICTATIME,
                "diratime" => flags -= MountFlags::NODIRATIME,
                "nodiratime" => flags |= MountFlags::NODIRATIME,
                other => {
                    commit_seconds = Some(
                        parse_commit(other)
                            .ok_or_else(|| UnsupportedMountOption(other.to_string()))?,
                    );
                }
            }
        }
        Ok(Self {
            flags,
            commit_seconds,
        })
    }

    /// The options that the kernel hands on to ext4.
    fn for_ext4(&self) -> io::Result<CString> {
        // If the kernel finds damage, it stops writing instead of carrying on.
        let mut options = "errors=remount-ro".to_string();
        if let Some(seconds) = self.commit_seconds {
            options.push_str(&format!(",commit={seconds}"));
        }
        Ok(CString::new(options)?)
    }
}

/// Reads `commit=<seconds>`: how often ext4 writes back what no application has asked to be written.
fn parse_commit(option: &str) -> Option<u32> {
    /// The kernel counts in ticks, of which there are at most 1000 per second, and refuses more than this.
    const MOST_SECONDS: u32 = i32::MAX.unsigned_abs() / 1000;
    option
        .strip_prefix("commit=")?
        .parse()
        .ok()
        .filter(|seconds| *seconds <= MOST_SECONDS)
}

/// Mounts a checked disk at the staging path, over whatever is mounted there. A dead mount below stays: if this
/// fails, it is still there.
///
/// Before that, the stage record is stored, so that the generation is known even when the disk is gone.
pub async fn mount_ext4(
    disk: CheckedDisk,
    records: &StageRecords,
    path: &Path,
    options: &MountOptions,
) -> io::Result<MountEntry> {
    let records = records.clone();
    let staging = resolve_existing(path)?;
    let flags = options.flags;
    let ext4_options = options.for_ext4()?;
    let is_already_mounted = disk.is_already_mounted;
    let mount = on_blocking_thread(move || {
        let found = &disk.tuned.disk;
        let staged = StagedVolume {
            generation: found.export.generation,
            device: found.device,
            staging: staging.clone(),
            write_error: None,
        };
        records.store_before_mount(found.export.volume, staged, is_already_mounted)?;
        step::before(Step::Mount);
        rustix::mount::mount(
            found.path(),
            &staging,
            "ext4",
            flags,
            ext4_options.as_c_str(),
        )
        .map_err(while_doing(format!(
            "cannot mount {} at {}",
            found.path().display(),
            staging.display()
        )))?;
        expect_on_top(&staging, found.device)
    })
    .await?;
    // If it is the same file system as before, an error that nobody has received yet still counts.
    if !is_already_mounted {
        filesystem::forget_sync(&mount.mount_point);
    }
    Ok(mount)
}

/// Shows the disk of a staging mount at `target`, over whatever is mounted there, in one step: `target` is never
/// without a mount in between.
///
/// The new mount does not belong together with the staging mount or with any other. Removing one of them leaves
/// the rest alone.
pub fn place_private_clone(
    staging: &MountEntry,
    target: &Path,
    read_only: bool,
) -> io::Result<MountEntry> {
    let target = resolve_existing(target)?;
    let action = format!(
        "cannot show {} at {}",
        staging.mount_point.display(),
        target.display()
    );
    let place = || -> io::Result<()> {
        let clone = rustix::mount::open_tree(
            CWD,
            &staging.mount_point,
            OpenTreeFlags::OPEN_TREE_CLONE | OpenTreeFlags::OPEN_TREE_CLOEXEC,
        )?;
        // The staging mount may have changed since it was looked at. Without it, this would be a directory on
        // the node's own disk.
        let device = DeviceNumber::from_raw(rustix::fs::fstat(&clone)?.st_dev);
        if device != staging.device {
            return Err(invalid_data(format!(
                "the disk there is {device} instead of {}",
                staging.device
            )));
        }
        sys::make_mount_private(&clone, read_only)?;
        rustix::mount::move_mount(
            &clone,
            "",
            CWD,
            &target,
            MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH,
        )?;
        Ok(())
    };
    place().map_err(while_doing(action))?;
    expect_on_top(&target, staging.device)
}

fn expect_on_top(path: &Path, device: DeviceNumber) -> io::Result<MountEntry> {
    top_mount(path)?
        .filter(|mount| mount.device == device)
        .ok_or_else(|| {
            io::Error::other(format!(
                "{device} was mounted at {}, but it is not on top there",
                path.display()
            ))
        })
}

/// Unmounts until nothing is left at `path`. The last unmount of a disk writes everything back, so it can wait
/// for the NAS. If the time is up or the future is dropped, the work goes on, and the next call waits for it.
///
/// The kernel takes a mount out of its table before it writes back. So after an error, a path that looks
/// unmounted does not mean that everything has reached the NAS; only a successful call does.
pub async fn unmount_all(path: &Path, limit: Duration) -> Result<(), HelperError> {
    helper::run(Task::Unmount, path, limit).await?;
    match top_mount(path)? {
        None => Ok(()),
        Some(_) => Err(HelperError::Failed(format!(
            "something new has been mounted at {} in the meantime",
            path.display()
        ))),
    }
}

/// Takes one of `disks` after the other away from `path`, even if they are in use, until nothing or another disk is
/// left there. Whoever uses a disk keeps it, but nobody finds it at the path any more. Returns what is left.
///
/// Only for disks that are gone: otherwise the last unmount writes everything back and can wait for the NAS.
pub fn unmount_lazily(path: &Path, disks: &[DeviceNumber]) -> io::Result<Option<MountEntry>> {
    loop {
        match top_mount(path)? {
            Some(top) if disks.contains(&top.device) => {
                let flags = UnmountFlags::DETACH | UnmountFlags::NOFOLLOW;
                rustix::mount::unmount(&top.mount_point, flags)
                    .map_err(while_doing(format!("cannot unmount {}", path.display())))?;
            }
            left => return Ok(left),
        }
    }
}

/// The part of [`unmount_all`] that runs in a process of its own.
///
/// It removes only what is mounted at its start. When an unmount has waited for the NAS for a long time, its
/// caller has given up, and by now a new disk can be mounted here that is in use.
pub(super) fn unmount_all_here(path: &Path) -> io::Result<()> {
    let mut mounts = mounts_at(path)?;
    let mut to_remove: Vec<u64> = mounts.iter().map(|mount| mount.id).collect();
    while let Some(top) = top_of(mounts)? {
        let Some(position) = to_remove.iter().position(|id| *id == top.id) else {
            break;
        };
        // A new mount can get this number as soon as the old one is gone.
        to_remove.swap_remove(position);
        rustix::mount::unmount(&top.entry.mount_point, UnmountFlags::NOFOLLOW)
            .map_err(while_doing(format!("cannot unmount {}", path.display())))?;
        mounts = mounts_at(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// The beginning is recorded in a virtual machine; there, `/nix/store` is mounted twice, and the upper mount
    /// has the lower number.
    const MOUNT_TABLE: &[u8] = br"34 1 253:0 / / rw,relatime shared:1 - ext4 /dev/vda rw
85 34 0:34 / /nix/store rw,relatime shared:9 - overlay overlay rw,lowerdir=/sysroot/nix/.ro-store,uuid=on
42 85 0:34 / /nix/store ro,nosuid,nodev,relatime shared:10 - overlay overlay rw,lowerdir=/sysroot,uuid=on
35 34 0:6 / /dev rw,nosuid shared:11 - devtmpfs devtmpfs rw,size=49144k,nr_inodes=118142,mode=755
90 34 259:2 / /data/kube\040let/a\134b\011c\012d rw,noatime shared:70 - ext4 /dev/nvme1n1 rw
91 34 259:2 / /data/pods/one rw,relatime - ext4 /dev/nvme1n1 rw
93 91 259:4 / /data/pods/one ro,relatime master:3 - ext4 /dev/nvme2n1 rw
92 93 259:6 / /data/pods/one ro,relatime shared:71 master:3 - ext4 /dev/nvme3n1 rw
94 34 259:8 / /hidden rw,relatime - ext4 /dev/nvme4n1 rw
95 34 259:9 / /hidden rw,relatime - ext4 /dev/nvme5n1 rw
";

    fn top_mount_in(table: &[u8], path: &Path) -> io::Result<Option<MountEntry>> {
        Ok(top_of(mounts_in(table, path)?)?.map(|mount| mount.entry))
    }

    fn find(path: &str) -> io::Result<Option<MountEntry>> {
        top_mount_in(MOUNT_TABLE, Path::new(path))
    }

    fn device_at(path: &str) -> Option<String> {
        find(path)
            .unwrap()
            .map(|mount: MountEntry| mount.device.to_string())
    }

    #[test]
    fn mount_entry_has_device_options_and_propagation() {
        assert_eq!(
            find("/dev").unwrap(),
            Some(MountEntry {
                mount_point: PathBuf::from("/dev"),
                device: DeviceNumber { major: 0, minor: 6 },
                options: vec!["rw".to_string(), "nosuid".to_string()],
                propagation: Propagation::Shared,
                stopped_after_error: false,
            })
        );
        assert_eq!(find("/").unwrap().unwrap().device.to_string(), "253:0");
        for nothing in ["/de", "/dev/pts", "/data/kube", "/data/pods"] {
            assert_eq!(find(nothing).unwrap(), None, "{nothing}");
        }
    }

    #[test]
    fn mounts_of_a_disk_are_found_in_every_layer() {
        let disk = |minor| DeviceNumber { major: 259, minor };
        let paths = |disks: &[DeviceNumber]| -> Vec<String> {
            let mounts = mounts_of_in(MOUNT_TABLE, disks).unwrap();
            let mounts = mounts.iter();
            mounts
                .map(|mount| mount.mount_point.display().to_string())
                .collect()
        };
        assert_eq!(
            paths(&[disk(2)]),
            ["/data/kube let/a\\b\tc\nd", "/data/pods/one"]
        );
        assert_eq!(paths(&[disk(4)]), ["/data/pods/one"]);
        assert_eq!(paths(&[disk(6), disk(8)]), ["/data/pods/one", "/hidden"]);
        assert_eq!(paths(&[disk(7)]), [""; 0]);
    }

    #[test]
    fn escaped_characters_are_understood() {
        assert_eq!(
            device_at("/data/kube let/a\\b\tc\nd").as_deref(),
            Some("259:2")
        );
        assert_eq!(device_at(r"/data/kube\040let/a\134b\011c\012d"), None);
    }

    #[test]
    fn top_of_several_mounts_is_found_by_their_parents() {
        assert_eq!(
            find("/nix/store").unwrap().unwrap().options,
            ["ro", "nosuid", "nodev", "relatime"]
        );
        assert_eq!(device_at("/data/pods/one").as_deref(), Some("259:6"));
    }

    #[test]
    fn mounts_that_do_not_lie_on_each_other_are_an_error() {
        assert!(find("/hidden").is_err());
    }

    #[test]
    fn damaged_table_is_an_error() {
        for line in [
            "34 1 253:0 / /",
            "34 1 253:0 / / rw - ext4 /dev/vda",
            "34 x 253:0 / / rw - ext4 /dev/vda rw",
            "34 1 253 / / rw - ext4 /dev/vda rw",
        ] {
            assert!(
                top_mount_in(line.as_bytes(), Path::new("/")).is_err(),
                "{line}"
            );
        }
    }

    #[test]
    fn propagation_is_read_from_the_optional_fields() {
        let table = b"1 0 0:1 / /private rw - tmpfs tmpfs rw
2 0 0:1 / /receives rw master:3 propagate_from:2 - tmpfs tmpfs rw
3 0 0:1 / /both rw shared:4 master:3 - tmpfs tmpfs rw
4 0 0:1 / /unbindable rw unbindable - tmpfs tmpfs rw
";
        for (path, propagation) in [
            ("/private", Propagation::Private),
            ("/receives", Propagation::ReceivesOnly),
            ("/both", Propagation::Shared),
            ("/unbindable", Propagation::Private),
        ] {
            let mount = top_mount_in(table, Path::new(path)).unwrap().unwrap();
            assert_eq!(mount.propagation, propagation, "{path}");
        }
    }

    #[test]
    fn file_system_that_has_stopped_is_recognised() {
        for (options, expected) in [
            ("rw,errors=remount-ro", false),
            ("ro,errors=remount-ro", false),
            ("rw,errors=remount-ro,emergency_ro", true),
        ] {
            let line = format!("1 0 259:2 / /staging rw shared:4 - ext4 /dev/nvme1n1 {options}");
            let mount = top_mount_in(line.as_bytes(), Path::new("/staging"));
            let stopped = mount.unwrap().unwrap().stopped_after_error;
            assert_eq!(stopped, expected, "{line}");
        }
    }

    /// Nothing obliges other file systems to write readable text there.
    #[test]
    fn strange_options_of_other_file_systems_do_no_harm() {
        let line = b"1 0 0:1 / /other rw - fuse.strange \xff rw,name=\xff,flag\n";
        let mount = top_mount_in(line, Path::new("/other")).unwrap().unwrap();
        assert!(!mount.stopped_after_error);
    }

    #[test]
    fn path_is_resolved_without_touching_the_mount_point() {
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().canonicalize().unwrap().join("real");
        std::fs::create_dir(&real).unwrap();
        symlink(&real, directory.path().join("kubelet")).unwrap();
        // The last part does not exist, and it is not looked up either.
        assert_eq!(
            resolve(&directory.path().join("kubelet/staging")).unwrap(),
            Some(real.join("staging"))
        );
        assert_eq!(resolve(Path::new("/")).unwrap(), Some(PathBuf::from("/")));
        assert_eq!(
            resolve(&directory.path().join("gone/staging")).unwrap(),
            None
        );
        assert!(resolve(&directory.path().join("real/..")).is_err());
        assert!(resolve(Path::new("staging")).is_err());
    }

    #[test]
    fn allowed_mount_options_reach_the_kernel() {
        for (options, flags, for_ext4) in [
            (&[][..], MountFlags::empty(), c"errors=remount-ro"),
            (
                &["ro", "nodev", "nosuid", "noexec", "nodiratime"],
                MountFlags::RDONLY
                    | MountFlags::NODEV
                    | MountFlags::NOSUID
                    | MountFlags::NOEXEC
                    | MountFlags::NODIRATIME,
                c"errors=remount-ro",
            ),
            (
                &["strictatime", "commit=30", "noatime"],
                MountFlags::NOATIME,
                c"errors=remount-ro,commit=30",
            ),
            (
                &["noatime", "strictatime"],
                MountFlags::STRICTATIME,
                c"errors=remount-ro",
            ),
            (
                &["nodiratime", "noatime", "diratime", "relatime"],
                MountFlags::empty(),
                c"errors=remount-ro",
            ),
        ] {
            let parsed = MountOptions::parse(options).unwrap();
            assert_eq!(parsed.flags, flags, "{options:?}");
            assert_eq!(parsed.for_ext4().unwrap().as_c_str(), for_ext4);
        }
    }

    #[test]
    fn other_mount_options_are_refused_by_name() {
        for option in [
            "nobarrier",
            "barrier=0",
            "data=writeback",
            "noload",
            "errors=continue",
            "discard",
            "rw",
            "RO",
            " ro",
            "",
            "ro,nobarrier",
            "commit",
            "commit=",
            "commit=-1",
            "commit=5,nobarrier",
            "commit=4294967",
        ] {
            let error = MountOptions::parse(&["noatime", option]).unwrap_err();
            let expected = format!("the mount option {option:?} is not supported");
            assert!(error.to_string().starts_with(&expected), "{error}");
        }
    }

    #[test]
    fn missing_path_has_no_mount() {
        assert_eq!(top_mount(Path::new("/nonexistent/one/two")).unwrap(), None);
    }
}
