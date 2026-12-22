//! The start checks: does this NAS have what the agent needs? `agent status` shows them as well.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::net::{IpAddr, UdpSocket};
use std::path::Path;
use std::time::Duration;

use rustix::fs::{AtFlags, CWD, FsWord, StatxFlags};
use rustix::mount::MountFlags;

use crate::agent::settings::{AgentSettings, Firewall};
use crate::nft::{self, NftError, TableSpec};
use crate::process::{self, Limit};

const OLDEST_KERNEL: (u32, u32) = (6, 18);

const CONFIGFS: &str = "/sys/kernel/config";
/// From the kernel's `linux/magic.h`.
const CONFIGFS_MAGIC: FsWord = 0x6265_6570;

const PRIVILEGED_REMEDY: &str = "Run the agent's container with `privileged: true`";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Pass,
    /// The agent can work, but the owner should know.
    Warn,
    /// The agent must not start.
    Fail,
}

/// The result of one check. The message of a failure says what to do about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub name: &'static str,
    pub level: Level,
    pub message: String,
}

impl Finding {
    fn pass(name: &'static str, message: impl Into<String>) -> Self {
        Self::new(name, Level::Pass, message)
    }

    fn warn(name: &'static str, message: impl Into<String>) -> Self {
        Self::new(name, Level::Warn, message)
    }

    fn fail(name: &'static str, message: impl Into<String>) -> Self {
        Self::new(name, Level::Fail, message)
    }

    fn new(name: &'static str, level: Level, message: impl Into<String>) -> Self {
        Self {
            name,
            level,
            message: message.into(),
        }
    }
}

/// Runs all checks and returns all results, also after a failure, so that the owner sees everything at once.
///
/// Loads the kernel modules and mounts configfs if that has not happened yet. It changes nothing else.
pub async fn check_nas(settings: &AgentSettings) -> Vec<Finding> {
    let system = rustix::system::uname();
    vec![
        check_architecture(&system.machine().to_string_lossy()),
        check_kernel(&system.release().to_string_lossy()),
        check_module("nvmet").await,
        check_module("nvmet_tcp").await,
        // After the modules, because loading them also brings configfs on a kernel that has it as a module.
        check_configfs(),
        check_volume(&settings.directory),
        check_storage_address(settings.storage_address),
        check_firewall(settings).await,
    ]
}

fn check_architecture(machine: &str) -> Finding {
    const NAME: &str = "architecture";
    if machine == "x86_64" {
        Finding::pass(NAME, machine)
    } else {
        Finding::fail(
            NAME,
            format!(
                "this machine is {machine}, but the agent needs an x86-64 model. The kernels of UGREEN's \
                 ARM models have no NVMe target"
            ),
        )
    }
}

fn check_kernel(release: &str) -> Finding {
    const NAME: &str = "kernel";
    let (oldest_major, oldest_minor) = OLDEST_KERNEL;
    let mut numbers = release
        .split(|character: char| !character.is_ascii_digit())
        .map(str::parse::<u32>);
    match (numbers.next(), numbers.next()) {
        (Some(Ok(major)), Some(Ok(minor))) if (major, minor) >= OLDEST_KERNEL => {
            Finding::pass(NAME, release)
        }
        _ => Finding::fail(
            NAME,
            format!(
                "the kernel is {release:?}, but the agent needs {oldest_major}.{oldest_minor} or newer. \
                 Update UGOS"
            ),
        ),
    }
}

/// Loads the module if the kernel does not have it yet.
async fn check_module(module: &'static str) -> Finding {
    if Path::new("/sys/module").join(module).exists() {
        return Finding::pass(module, "loaded");
    }
    let time_limit = Limit::Within(Duration::from_secs(30));
    let problem = match process::run("modprobe", &[OsStr::new(module)], time_limit).await {
        Ok(output) if output.status.success() => return Finding::pass(module, "loaded just now"),
        Ok(output) => String::from_utf8_lossy(&output.stderr).trim().to_string(),
        Err(error) => error.to_string(),
    };
    Finding::fail(
        module,
        format!(
            "cannot load the kernel module {module}: {problem}. {PRIVILEGED_REMEDY} and with the NAS's \
             /lib/modules mounted read-only. If the module does not exist there, this NAS or its firmware is \
             not supported"
        ),
    )
}

/// Mounts configfs if it is missing. A container has its own view of /sys, where it is not mounted.
fn check_configfs() -> Finding {
    const NAME: &str = "configfs";
    let is_configfs = || Ok(rustix::fs::statfs(CONFIGFS)?.f_type == CONFIGFS_MAGIC);
    let mount_configfs = || {
        rustix::mount::mount("configfs", CONFIGFS, "configfs", MountFlags::empty(), None)?;
        is_configfs()
    };
    let result: rustix::io::Result<bool> = match is_configfs() {
        Ok(true) => return Finding::pass(NAME, format!("mounted at {CONFIGFS}")),
        Ok(false) => mount_configfs(),
        Err(error) => Err(error),
    };
    let problem = match result {
        Ok(true) => return Finding::pass(NAME, format!("mounted at {CONFIGFS} just now")),
        Ok(false) => "something else covers it".to_string(),
        Err(error) => error.to_string(),
    };
    Finding::fail(
        NAME,
        format!("cannot mount configfs at {CONFIGFS}: {problem}. {PRIVILEGED_REMEDY}"),
    )
}

const VOLUME: &str = "volume";

fn check_volume(directory: &Path) -> Finding {
    let mount = match mount_of(directory) {
        Ok(mount) => mount,
        Err(error) => {
            return Finding::fail(
                VOLUME,
                format!(
                    "cannot find out on which volume {} lies: {error}. Mount the volume directory into the \
                     container, at the same path as on the NAS",
                    directory.display()
                ),
            );
        }
    };
    let kernel_options = ext4_options(&mount.device);
    judge_volume(directory, &mount, kernel_options)
}

/// What /proc/self/mountinfo says about one mount.
#[derive(Debug, PartialEq, Eq)]
struct Mount {
    /// Major and minor number, such as `253:3`.
    device: String,
    file_system: String,
    /// The options of the file system itself, not those of this one mount of it.
    file_system_options: String,
}

/// The mount through which a path is reached. The kernel names it, so paths need not be compared.
fn mount_of(path: &Path) -> io::Result<Mount> {
    let status = rustix::fs::statx(CWD, path, AtFlags::empty(), StatxFlags::MNT_ID)?;
    if status.stx_mask & StatxFlags::MNT_ID.bits() == 0 {
        return Err(io::Error::other("the kernel does not name the mount"));
    }
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    find_mount(&mountinfo, status.stx_mnt_id)
        .ok_or_else(|| io::Error::other("its mount is not in /proc/self/mountinfo"))
}

/// Each line reads `ID parent-ID device root mount-point options [tags...] - file-system source options`.
/// Spaces inside a field are written as `\040`.
fn find_mount(mountinfo: &str, mount_id: u64) -> Option<Mount> {
    mountinfo.lines().find_map(|line| {
        let (mount_part, file_system_part) = line.split_once(" - ")?;
        let mut mount_fields = mount_part.split(' ');
        if mount_fields.next()?.parse() != Ok(mount_id) {
            return None;
        }
        let mut file_system_fields = file_system_part.split(' ');
        Some(Mount {
            device: mount_fields.nth(1)?.to_string(),
            file_system: file_system_fields.next()?.to_string(),
            file_system_options: file_system_fields.nth(1)?.to_string(),
        })
    })
}

/// All options in effect of the ext4 file system on a device, one per line.
fn ext4_options(device: &str) -> io::Result<String> {
    // Leads to a directory with the kernel's name for the device, which ext4 uses as well.
    let device_directory = fs::canonicalize(Path::new("/sys/dev/block").join(device))?;
    let kernel_name = device_directory
        .file_name()
        .ok_or_else(|| io::Error::other("the device has no name"))?;
    fs::read_to_string(Path::new("/proc/fs/ext4").join(kernel_name).join("options"))
}

/// Without write barriers, ext4 reports data as safe that is still in a cache of the disk.
///
/// `kernel_options` is needed because the mount options leave out what is stored as a default in the file
/// system itself (`tune2fs -o nobarrier`).
fn judge_volume(directory: &Path, mount: &Mount, kernel_options: io::Result<String>) -> Finding {
    let directory = directory.display();
    match mount.file_system.as_str() {
        "ext4" => {}
        "overlay" => {
            return Finding::fail(
                VOLUME,
                format!(
                    "{directory} lies in the container itself and would be lost with it. Mount the volume \
                     directory into the container, at the same path as on the NAS"
                ),
            );
        }
        other => {
            return Finding::fail(
                VOLUME,
                format!(
                    "{directory} is on a volume with {other}, but the agent needs ext4. Use a directory on an \
                     ext4 volume"
                ),
            );
        }
    }
    let nobarrier_in_mount_options = mount
        .file_system_options
        .split(',')
        .any(|option| option == "nobarrier");
    let has_barrier = kernel_options.map(|options| options.lines().any(|line| line == "barrier"));
    match has_barrier {
        Ok(true) if !nobarrier_in_mount_options => Finding::pass(
            VOLUME,
            format!("{directory} is on ext4 with write barriers"),
        ),
        Err(error) if !nobarrier_in_mount_options => Finding::warn(
            VOLUME,
            format!(
                "{directory} is on ext4 and its mount options do not switch off write barriers, but the \
                 complete options cannot be read: {error}"
            ),
        ),
        Ok(_) | Err(_) => Finding::fail(
            VOLUME,
            format!(
                "{directory} is on an ext4 volume without write barriers (`nobarrier`), so a power failure could \
                 destroy data that was reported as safe. Mount the volume with the option `barrier`"
            ),
        ),
    }
}

fn check_storage_address(storage_address: IpAddr) -> Finding {
    const NAME: &str = "storage address";
    // The kernel lets a socket use only addresses of this machine.
    match UdpSocket::bind((storage_address, 0)) {
        Ok(_socket) => Finding::pass(NAME, storage_address.to_string()),
        Err(error) => Finding::fail(
            NAME,
            format!(
                "the NAS cannot use the address {storage_address}: {error}. Give the NAS this fixed address, \
                 or correct storage_address in agent.toml. The container needs host networking"
            ),
        ),
    }
}

const FIREWALL: &str = "firewall";

async fn check_firewall(settings: &AgentSettings) -> Finding {
    match settings.firewall {
        Firewall::External => {
            return Finding::warn(
                FIREWALL,
                format!(
                    "the agent does not protect {}, because agent.toml says firewall = \"external\". \
                     Make sure that only the cluster nodes reach them",
                    protected_ports(settings)
                ),
            );
        }
        Firewall::Managed => {}
    }
    let table = nft::agent_table(
        settings.storage_address,
        settings.nvme_port,
        settings.agent_port,
        &settings.allowed_clients,
    );
    let is_applied = match nft::is_applied(&table).await {
        Ok(false) => nft::check(&table).await.map(|()| false),
        result => result,
    };
    judge_firewall(settings, &table, is_applied)
}

fn protected_ports(settings: &AgentSettings) -> String {
    format!(
        "ports {} and {} of {}",
        settings.nvme_port, settings.agent_port, settings.storage_address
    )
}

/// `is_applied` is an error if the kernel would not even take the table.
///
/// A missing table is no failure, because the agent applies it only after the start checks. But the ports may
/// be open already: the kernel keeps exporting while the agent restarts, and `agent status` runs at any time.
fn judge_firewall(
    settings: &AgentSettings,
    table: &TableSpec,
    is_applied: Result<bool, NftError>,
) -> Finding {
    let ports = protected_ports(settings);
    let ignored_clients: Vec<String> = settings
        .ignored_clients()
        .iter()
        .map(nft::address_or_network)
        .collect();
    let ignored = if ignored_clients.is_empty() {
        String::new()
    } else {
        format!(
            ". Ignored entries of allowed_clients, because they have another IP version than \
             storage_address: {}",
            ignored_clients.join(", ")
        )
    };
    match is_applied {
        Ok(true) => Finding::pass(
            FIREWALL,
            format!("only the allowed clients reach {ports}{ignored}"),
        ),
        Ok(false) => Finding::warn(
            FIREWALL,
            format!(
                "the table {} is not in place. The agent applies it when it starts and when it finds it \
                 missing. If {ports} are already open, everybody in the network can reach them until \
                 then{ignored}",
                table.name
            ),
        ),
        Err(error) => Finding::fail(
            FIREWALL,
            format!(
                "the agent cannot protect {ports}: {error}. {PRIVILEGED_REMEDY} and host networking, or \
                 protect them yourself and set firewall = \"external\" in agent.toml"
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a container sees whose volume directory is mounted from /volume1, and other cases.
    const MOUNTINFO: &str = "\
812 700 0:66 / / rw,relatime master:301 - overlay overlay rw,lowerdir=/l/A:/l/B,upperdir=/d,workdir=/w
813 812 0:69 / /proc rw,nosuid,nodev,noexec,relatime - proc proc rw
830 812 253:3 /ugreen-csi /volume1/ugreen-csi rw,relatime master:29 - ext4 /dev/mapper/group-volume1 rw,stripe=16
831 812 253:4 /x /volume2/a\\040-\\040b rw,relatime shared:4 master:5 - ext4 /dev/mapper/group-volume2 rw,nobarrier
832 812 0:44 /@sub /volume3/x rw,relatime - btrfs /dev/mapper/group-volume3 rw,space_cache=v2,subvolid=256
";

    fn mount(id: u64) -> Mount {
        find_mount(MOUNTINFO, id).unwrap()
    }

    #[test]
    fn kernel_must_be_at_least_6_18() {
        for release in [
            "6.18.15",
            "6.18.0-rc1",
            "6.18",
            "6.19.1-ugos+",
            "7.0.3",
            "10.2",
        ] {
            assert_eq!(check_kernel(release).level, Level::Pass, "{release}");
        }
        for release in [
            "6.17.9",
            "6.12.30-trim",
            "6.1.27",
            "5.99.1",
            "6",
            "",
            "unknown",
        ] {
            let finding = check_kernel(release);
            assert_eq!(finding.level, Level::Fail, "{release}");
            assert!(finding.message.contains("6.18"), "{}", finding.message);
        }
    }

    #[test]
    fn architecture_must_be_x86_64() {
        assert_eq!(check_architecture("x86_64").level, Level::Pass);
        let finding = check_architecture("aarch64");
        assert_eq!(finding.level, Level::Fail);
        assert!(finding.message.contains("aarch64"));
    }

    #[test]
    fn mount_is_found_by_its_id() {
        assert_eq!(
            find_mount(MOUNTINFO, 830),
            Some(Mount {
                device: "253:3".to_string(),
                file_system: "ext4".to_string(),
                file_system_options: "rw,stripe=16".to_string(),
            })
        );
        assert_eq!(find_mount(MOUNTINFO, 83), None);
        assert_eq!(find_mount("", 830), None);
    }

    #[test]
    fn volume_must_be_ext4_with_barriers() {
        let directory = Path::new("/volume1/ugreen-csi");
        let with_barrier = || Ok("rw\nbarrier\nuser_xattr\n".to_string());
        let without_barrier = || Ok("rw\nnobarrier\nuser_xattr\n".to_string());
        let unreadable = || Err(io::Error::from(io::ErrorKind::NotFound));

        let finding = judge_volume(directory, &mount(830), with_barrier());
        assert_eq!(finding.level, Level::Pass, "{}", finding.message);

        for (mount_id, kernel_options, level, expected) in [
            // The mount options do not show a default that is stored in the file system itself.
            (830, without_barrier(), Level::Fail, "write barriers"),
            (831, without_barrier(), Level::Fail, "write barriers"),
            (831, unreadable(), Level::Fail, "write barriers"),
            (830, unreadable(), Level::Warn, "write barriers"),
            (812, unreadable(), Level::Fail, "into the container"),
            (832, unreadable(), Level::Fail, "btrfs"),
        ] {
            let finding = judge_volume(directory, &mount(mount_id), kernel_options);
            assert_eq!(finding.level, level, "{}", finding.message);
            assert!(finding.message.contains(expected), "{}", finding.message);
            assert!(
                finding.message.contains("/volume1/ugreen-csi"),
                "{}",
                finding.message
            );
        }
    }

    #[test]
    fn storage_address_must_belong_to_this_machine() {
        assert_eq!(
            check_storage_address("127.0.0.1".parse().unwrap()).level,
            Level::Pass
        );
        for address in ["192.0.2.10", "2001:db8:1::10"] {
            let finding = check_storage_address(address.parse().unwrap());
            assert_eq!(finding.level, Level::Fail);
            assert!(finding.message.contains(address));
            assert!(finding.message.contains("storage_address"));
        }
    }

    fn judge_firewall_for(allowed_clients: &[&str], is_applied: Result<bool, NftError>) -> Finding {
        let settings = AgentSettings {
            directory: "/volume1/ugreen-csi".into(),
            storage_address: "192.0.2.10".parse().unwrap(),
            nvme_port: 4420,
            agent_port: 7420,
            allowed_clients: allowed_clients
                .iter()
                .map(|client| client.parse().unwrap())
                .collect(),
            firewall: Firewall::Managed,
        };
        let table = nft::agent_table(
            settings.storage_address,
            settings.nvme_port,
            settings.agent_port,
            &settings.allowed_clients,
        );
        judge_firewall(&settings, &table, is_applied)
    }

    /// `agent status` shows the checks while the ports are open, so the text must not claim that they are closed.
    #[test]
    fn missing_table_is_reported_as_a_danger_to_open_ports() {
        let finding = judge_firewall_for(&["192.0.2.11/32"], Ok(false));
        assert_eq!(finding.level, Level::Warn);
        for expected in [
            "ugreen_csi_agent",
            "If ports 4420 and 7420 of 192.0.2.10 are already open, everybody",
        ] {
            assert!(finding.message.contains(expected), "{}", finding.message);
        }
    }

    #[test]
    fn clients_that_the_firewall_leaves_out_are_named() {
        let clients = [
            "192.0.2.11/32",
            "2001:db8:1::12/128",
            "2001:db8:2::/64",
            "198.51.100.0/24",
        ];
        for (is_applied, level) in [(true, Level::Pass), (false, Level::Warn)] {
            let finding = judge_firewall_for(&clients, Ok(is_applied));
            assert_eq!(finding.level, level);
            assert!(
                finding
                    .message
                    .ends_with(": 2001:db8:1::12, 2001:db8:2::/64"),
                "{}",
                finding.message
            );
            let finding = judge_firewall_for(&["192.0.2.11/32"], Ok(is_applied));
            assert!(!finding.message.contains("allowed_clients"));
        }
    }
}
