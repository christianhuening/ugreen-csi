//! The storage target as the kernel's NVMe target, set up through configfs.
//!
//! ```text
//! /sys/kernel/config/nvmet
//!   hosts/<host name>                  every node that was ever allowed to use a volume
//!   ports/1                            the only port
//!   ports/1/subsystems/<name>          link: makes a subsystem reachable
//!   subsystems/<name>                  one export, or the placeholder that keeps the port open
//!   subsystems/<name>/namespaces/1     the disk
//!   subsystems/<name>/allowed_hosts/   links to the hosts that may connect
//! ```
//!
//! These are not files on a disk. Creating a directory creates an object in the kernel together with its
//! attributes, and what a system call waits for differs from place to place. This is what the module relies on,
//! read in the source of 6.18.15 and tried in the VM tests `nvmet` and `nvmet-hang`:
//!
//! - **Removing `namespaces/1` is the fence.** The call returns when the last running write has finished and
//!   the kernel has closed the file. It waits without a time limit and cannot be interrupted.
//! - While it waits, the kernel holds the locks of `namespaces/` and `namespaces/1`, so **every look into these
//!   directories waits as well**. The first step of the fence removes the link to the port. So everybody else
//!   looks for the link first, and at the namespace only if the link is there.
//! - Writing 0 to `enable` would wait in the same way, but under a lock that every attach, detach and reconnect
//!   of all volumes needs. The agent never does that.
//! - Writing 1 to `enable` holds this lock too, while the kernel opens the backing file. The agent opens the
//!   file itself before that and keeps it open, so that a hanging disk stops only that one call.
//! - The kernel may accept a value and still not use it. So every value is read back.
//!
//! An entry in `hosts/` stays after the fence. All volumes of a node share it, so another export may be about to
//! link to it. It allows nothing by itself, and there is one per node.
//!
//! **The files are opened for direct I/O** (`buffered_io` is 0). With buffered I/O, everything that a node has
//! written but not flushed would sit in the memory of the NAS, and an error while it is written back would show
//! up only at the next flush. Direct I/O also keeps the NAS from storing the same data twice in its memory. In
//! both modes the node sees a disk with a write cache, and its flush becomes an `fsync` of the file.

use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::IpAddr;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use super::target::{
    ExportSpec, ExportStatus, ListedExport, Target, TargetError, open_backing_file, write_back,
};
use crate::names::{
    ExportName, ExportNameError, InstanceId, NQN_PREFIX, VolumeId, placeholder_nqn,
};

const CONFIGURATION_ROOT: &str = "/sys/kernel/config/nvmet";
const PORT: &str = "ports/1";
const NAMESPACE: &str = "namespaces/1";

/// The kernel's NVMe target, with one port for all volumes.
pub struct NvmetTarget {
    configuration: Configuration,
    instance: InstanceId,
    address: IpAddr,
    port: u16,
}

/// Runs the fence for one export and returns when it is complete. This is the work of `agent fence-worker`.
pub fn withdraw(name: &ExportName, backing_file: &Path) -> Result<(), TargetError> {
    Configuration::of_the_kernel().withdraw(name, backing_file)
}

impl NvmetTarget {
    /// `instance` names the placeholder. Nodes connect to `address` and the TCP port `port`.
    pub fn new(instance: InstanceId, address: IpAddr, port: u16) -> Self {
        Self {
            configuration: Configuration::of_the_kernel(),
            instance,
            address,
            port,
        }
    }

    fn port_settings(&self) -> [(&'static str, String); 4] {
        let address_family = match self.address {
            IpAddr::V4(_) => "ipv4",
            IpAddr::V6(_) => "ipv6",
        };
        [
            ("addr_trtype", "tcp".to_string()),
            ("addr_adrfam", address_family.to_string()),
            ("addr_traddr", self.address.to_string()),
            ("addr_trsvcid", self.port.to_string()),
        ]
    }
}

impl Target for NvmetTarget {
    fn close_outdated_port(&self) -> Result<(), TargetError> {
        let configuration = &self.configuration;
        configuration.check_visible()?;
        let port = configuration.root.join(PORT);
        let links = if_present(names_in(&port.join("subsystems")))?.unwrap_or_default();
        if links.is_empty() {
            return Ok(());
        }
        let mut is_outdated = false;
        for (attribute, value) in self.port_settings() {
            is_outdated |= read_attribute(&port.join(attribute))? != *value;
        }
        if !is_outdated {
            return Ok(());
        }
        let links = links.iter().map(|link| link.to_string_lossy());
        let (placeholders, others): (Vec<_>, Vec<_>) = links.partition(|link| is_placeholder(link));
        let users = others
            .iter()
            .filter(|link| link.parse::<ExportName>().is_ok())
            .count();
        if users > 0 {
            let address = read_attribute(&port.join("addr_traddr"))?;
            let port_number = read_attribute(&port.join("addr_trsvcid"))?;
            return Err(TargetError::OutdatedPortInUse {
                expected: format!("{} port {}", self.address, self.port),
                found: format!(
                    "{} port {}",
                    address.to_string_lossy(),
                    port_number.to_string_lossy()
                ),
                users,
            });
        }
        if !others.is_empty() {
            // Other software uses the port. `open_port` then says so.
            return Ok(());
        }
        // The kernel closes the port with the last link. Another placeholder than this agent's comes from an earlier
        // `agent init`. If its agent is still running, it had no volume attached either.
        for placeholder in placeholders {
            if_present(remove_link(&configuration.port_link(&placeholder)))?;
        }
        Ok(())
    }

    fn open_port(&self) -> Result<(), TargetError> {
        let configuration = &self.configuration;
        let placeholder = placeholder_nqn(self.instance);
        let subsystem = configuration.subsystem(&placeholder);
        create_directory_if_missing(&subsystem)?;
        set_attribute(&subsystem.join("attr_allow_any_host"), OsStr::new("0"))?;

        let port = configuration.root.join(PORT);
        create_directory_if_missing(&port)?;
        // The first link opens the port, and from then on its settings cannot be changed.
        let is_open = !names_in(&port.join("subsystems"))?.is_empty();
        for (attribute, value) in self.port_settings() {
            let path = port.join(attribute);
            let found = read_attribute(&path)?;
            if found == *value {
                continue;
            }
            if is_open {
                return Err(TargetError::PortDiffers {
                    path,
                    expected: value,
                    found: found.to_string_lossy().into_owned(),
                });
            }
            set_attribute(&path, OsStr::new(&value))?;
        }
        if !configuration.is_linked(&placeholder)? {
            configuration.link(&placeholder)?;
        }
        Ok(())
    }

    fn port_is_open(&self) -> Result<bool, TargetError> {
        self.configuration.check_visible()?;
        if !self
            .configuration
            .is_linked(&placeholder_nqn(self.instance))?
        {
            return Ok(false);
        }
        let port = self.configuration.root.join(PORT);
        for (attribute, value) in self.port_settings() {
            if !attribute_is(&port.join(attribute), OsStr::new(&value))? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn export(&self, spec: &ExportSpec) -> Result<(), TargetError> {
        // Linking a subsystem to a closed port would open it.
        if !self.port_is_open()? {
            return Err(TargetError::PortClosed);
        }
        // Kept open until the kernel has opened it as well, so that the kernel need not wait for the disk.
        let _open_file = open_backing_file(&spec.backing_file)?;

        let configuration = &self.configuration;
        let nqn = spec.name.to_string();
        let subsystem = configuration.subsystem(&nqn);
        create_directory(&subsystem)?;
        create_directory(&subsystem.join(NAMESPACE))?;
        for (attribute, value) in export_attributes(spec) {
            set_attribute(&subsystem.join(attribute), &value)?;
        }

        let host = configuration.root.join("hosts").join(&spec.host.nqn);
        create_directory_if_missing(&host)?;
        create_link(&host, &subsystem.join("allowed_hosts").join(&spec.host.nqn))?;
        configuration.link(&nqn)
    }

    fn status(&self, spec: &ExportSpec) -> Result<ExportStatus, TargetError> {
        let configuration = &self.configuration;
        configuration.check_visible()?;
        let nqn = spec.name.to_string();
        let subsystem = configuration.subsystem(&nqn);
        if !exists(&subsystem)? {
            return Ok(ExportStatus::Missing);
        }
        // This comes first: without the link, a fence may be running, and then the rest would wait for it.
        if !configuration.is_linked(&nqn)? {
            return Ok(ExportStatus::Incomplete);
        }
        for (attribute, value) in export_attributes(spec) {
            if !attribute_is(&subsystem.join(attribute), &value)? {
                return Ok(ExportStatus::Incomplete);
            }
        }
        if names_in(&subsystem.join("allowed_hosts"))? != [OsStr::new(&spec.host.nqn)] {
            return Ok(ExportStatus::Incomplete);
        }
        Ok(ExportStatus::Complete)
    }

    fn list(&self) -> Result<Vec<ListedExport>, TargetError> {
        let mut exports = Vec::new();
        for nqn in names_in(&self.configuration.root.join("subsystems"))? {
            let nqn = nqn.to_string_lossy();
            match nqn.parse::<ExportName>() {
                Ok(name) => exports.push(ListedExport {
                    name,
                    status: if self.configuration.is_linked(&nqn)? {
                        ExportStatus::Complete
                    } else {
                        ExportStatus::Incomplete
                    },
                }),
                Err(ExportNameError::ForeignPrefix(_)) => {}
                Err(ExportNameError::Malformed(_)) if is_placeholder(&nqn) => {}
                Err(ExportNameError::Malformed(name)) if is_from_check_script(&nqn) => {
                    return Err(TargetError::LeftByCheckScript(name));
                }
                Err(ExportNameError::Malformed(name)) => {
                    return Err(TargetError::UnknownExport(name));
                }
            }
        }
        Ok(exports)
    }

    fn withdraw(&self, name: &ExportName, backing_file: &Path) -> Result<(), TargetError> {
        self.configuration.withdraw(name, backing_file)
    }

    fn announce_new_size(&self, name: &ExportName) -> Result<(), TargetError> {
        let namespace = self
            .configuration
            .subsystem(&name.to_string())
            .join(NAMESPACE);
        // This attribute cannot be read back.
        write_attribute(&namespace.join("revalidate_size"), OsStr::new("1"))
    }
}

/// The kernel's configuration tree. The path is a field only so that tests can read a copied tree.
struct Configuration {
    root: PathBuf,
}

impl Configuration {
    fn of_the_kernel() -> Self {
        Self {
            root: PathBuf::from(CONFIGURATION_ROOT),
        }
    }

    fn subsystem(&self, nqn: &str) -> PathBuf {
        self.root.join("subsystems").join(nqn)
    }

    fn port_link(&self, nqn: &str) -> PathBuf {
        self.root.join(PORT).join("subsystems").join(nqn)
    }

    fn link(&self, nqn: &str) -> Result<(), TargetError> {
        create_link(&self.subsystem(nqn), &self.port_link(nqn))
    }

    fn is_linked(&self, nqn: &str) -> Result<bool, TargetError> {
        exists(&self.port_link(nqn))
    }

    /// Fails if this process does not see the kernel's configuration, for example because configfs is not
    /// mounted. Everything would look as if it did not exist, although the volumes are exported.
    fn check_visible(&self) -> Result<(), TargetError> {
        let subsystems = self.root.join("subsystems");
        fs::metadata(&subsystems)
            .map(drop)
            .map_err(kernel_error("find", &subsystems))
    }

    /// See [`Target::withdraw`]. Several processes may do this at the same time for the same export.
    fn withdraw(&self, name: &ExportName, backing_file: &Path) -> Result<(), TargetError> {
        self.check_visible()?;
        let nqn = name.to_string();
        let subsystem = self.subsystem(&nqn);

        // Closes the node's connections.
        if_present(remove_link(&self.port_link(&nqn)))?;
        // Keeps the node from coming back.
        let allowed_hosts = subsystem.join("allowed_hosts");
        for host in if_present(names_in(&allowed_hosts))?.unwrap_or_default() {
            if_present(remove_link(&allowed_hosts.join(host)))?;
        }
        // The fence. Nothing before this step proves that the node has stopped writing.
        let removed_namespace = if_present(remove_directory(&subsystem.join(NAMESPACE)))?;
        write_back(backing_file, removed_namespace.is_some())?;
        if_present(remove_directory(&subsystem))?;
        Ok(())
    }
}

/// The attributes of an export, in the order in which they are written. `enable` comes last, because the
/// others cannot be changed after it.
fn export_attributes(spec: &ExportSpec) -> [(PathBuf, OsString); 6] {
    let namespace = Path::new(NAMESPACE);
    let volume = spec.name.volume;
    [
        ("attr_allow_any_host".into(), "0".into()),
        ("attr_serial".into(), serial_number(volume).into()),
        (namespace.join("buffered_io"), "0".into()),
        (
            namespace.join("device_path"),
            spec.backing_file.clone().into(),
        ),
        (namespace.join("device_uuid"), volume.to_string().into()),
        (namespace.join("enable"), "1".into()),
    ]
}

/// A serial number has at most 20 characters, so it takes only the beginning of the volume's ID. Nothing
/// identifies a disk by it.
fn serial_number(volume: VolumeId) -> String {
    let mut digits = volume.0.simple().to_string();
    digits.truncate(20);
    digits
}

fn is_placeholder(nqn: &str) -> bool {
    nqn.strip_prefix(NQN_PREFIX)
        .and_then(|rest| rest.strip_prefix(':'))
        .and_then(|rest| rest.strip_suffix(":placeholder"))
        .is_some_and(|instance| instance.parse::<InstanceId>().is_ok())
}

/// `scripts/nas-check.sh` exports a file under such a name, to find out whether the NAS can do it at all.
fn is_from_check_script(nqn: &str) -> bool {
    nqn.strip_prefix(NQN_PREFIX)
        .is_some_and(|rest| rest.starts_with(":nas-check:"))
}

fn kernel_error(action: &'static str, path: &Path) -> impl FnOnce(io::Error) -> TargetError {
    move |source| TargetError::Kernel {
        action,
        path: path.to_path_buf(),
        source,
    }
}

/// Returns `None` instead of an error if the entry that the call was about does not exist.
fn if_present<T>(result: Result<T, TargetError>) -> Result<Option<T>, TargetError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(TargetError::Kernel { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn exists(path: &Path) -> Result<bool, TargetError> {
    path.try_exists().map_err(kernel_error("find", path))
}

/// The sorted names of the entries of a directory.
fn names_in(directory: &Path) -> Result<Vec<OsString>, TargetError> {
    let mut names = fs::read_dir(directory)
        .and_then(|entries| {
            entries
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<io::Result<Vec<_>>>()
        })
        .map_err(kernel_error("list", directory))?;
    names.sort();
    Ok(names)
}

fn create_directory(path: &Path) -> Result<(), TargetError> {
    fs::create_dir(path).map_err(kernel_error("create", path))
}

fn create_directory_if_missing(path: &Path) -> Result<(), TargetError> {
    match fs::create_dir(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result.map_err(kernel_error("create", path)),
    }
}

fn remove_directory(path: &Path) -> Result<(), TargetError> {
    fs::remove_dir(path).map_err(kernel_error("remove", path))
}

fn create_link(target: &Path, link: &Path) -> Result<(), TargetError> {
    symlink(target, link).map_err(kernel_error("create", link))
}

fn remove_link(path: &Path) -> Result<(), TargetError> {
    fs::remove_file(path).map_err(kernel_error("remove", path))
}

/// The value of an attribute, without the line break that the kernel adds.
fn read_attribute(path: &Path) -> Result<OsString, TargetError> {
    let mut value = fs::read(path).map_err(kernel_error("read", path))?;
    if value.last() == Some(&b'\n') {
        value.pop();
    }
    Ok(OsString::from_vec(value))
}

fn attribute_is(path: &Path, expected: &OsStr) -> Result<bool, TargetError> {
    Ok(if_present(read_attribute(path))?.is_some_and(|value| value == expected))
}

/// The kernel takes a value only in one piece, and it must not create a file, as `fs::write` would try to.
fn write_attribute(path: &Path, value: &OsStr) -> Result<(), TargetError> {
    OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|mut attribute| attribute.write_all(value.as_bytes()))
        .map_err(kernel_error("write", path))
}

fn set_attribute(path: &Path, value: &OsStr) -> Result<(), TargetError> {
    write_attribute(path, value)?;
    let found = read_attribute(path)?;
    if found == value {
        return Ok(());
    }
    Err(TargetError::NotAccepted {
        path: path.to_path_buf(),
        expected: value.to_string_lossy().into_owned(),
        found: found.to_string_lossy().into_owned(),
    })
}

/// These tests read trees of ordinary files that look like the kernel's. An ordinary directory does not behave
/// like configfs, so everything that creates or removes objects of the kernel is tested in the VM tests only.
#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::names::{Generation, host_identity, volume_id};

    const INSTANCE: InstanceId =
        InstanceId(Uuid::from_u128(0x0123_4567_89ab_4def_8123_4567_89ab_cdef));
    const OTHER_INSTANCE: InstanceId =
        InstanceId(Uuid::from_u128(0xfedc_ba98_7654_4321_8fed_cba9_8765_4321));

    /// What 6.18.15 showed for the port and for the export in `RecordedTree::new`.
    const RECORDED_ATTRIBUTES: [(&str, &str); 10] = [
        ("ports/1/addr_adrfam", "ipv4\n"),
        ("ports/1/addr_traddr", "192.0.2.10\n"),
        ("ports/1/addr_trsvcid", "4420\n"),
        ("ports/1/addr_trtype", "tcp\n"),
        ("SUBSYSTEM/attr_allow_any_host", "0\n"),
        ("SUBSYSTEM/attr_serial", "c49f7492b0565a64bf87\n"),
        ("SUBSYSTEM/namespaces/1/buffered_io", "0\n"),
        (
            "SUBSYSTEM/namespaces/1/device_path",
            "/volume1/ugreen-csi/data.img\n",
        ),
        (
            "SUBSYSTEM/namespaces/1/device_uuid",
            "c49f7492-b056-5a64-bf87-0008eb674168\n",
        ),
        ("SUBSYSTEM/namespaces/1/enable", "1\n"),
    ];

    struct RecordedTree {
        directory: tempfile::TempDir,
        spec: ExportSpec,
    }

    impl RecordedTree {
        fn new() -> Self {
            let spec = ExportSpec {
                name: ExportName {
                    instance: INSTANCE,
                    volume: volume_id(INSTANCE, "pvc-1"),
                    generation: Generation::FIRST,
                    nonce: 7,
                },
                backing_file: "/volume1/ugreen-csi/data.img".into(),
                host: host_identity(INSTANCE, "node-1"),
            };
            let tree = Self {
                directory: tempfile::tempdir().unwrap(),
                spec,
            };
            for (attribute, value) in RECORDED_ATTRIBUTES {
                let path = tree.path(attribute);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, value).unwrap();
            }
            tree.add_subsystem(&tree.spec.name.to_string());
            tree.add_subsystem(&placeholder_nqn(INSTANCE));
            tree.allow_host("node-1");
            tree
        }

        fn path(&self, entry: &str) -> PathBuf {
            let subsystem = format!("subsystems/{}", self.spec.name);
            self.directory
                .path()
                .join(entry.replace("SUBSYSTEM", &subsystem))
        }

        fn link(&self, nqn: &str) -> PathBuf {
            self.path(&format!("ports/1/subsystems/{nqn}"))
        }

        fn add_subsystem(&self, nqn: &str) {
            let subsystem = self.path(&format!("subsystems/{nqn}"));
            fs::create_dir_all(&subsystem).unwrap();
            fs::create_dir_all(self.path("ports/1/subsystems")).unwrap();
            symlink(&subsystem, self.link(nqn)).unwrap();
        }

        fn allow_host(&self, node: &str) {
            let host = host_identity(INSTANCE, node).nqn;
            let directory = self.path(&format!("hosts/{host}"));
            fs::create_dir_all(&directory).unwrap();
            fs::create_dir_all(self.path("SUBSYSTEM/allowed_hosts")).unwrap();
            let link = self.path(&format!("SUBSYSTEM/allowed_hosts/{host}"));
            symlink(&directory, link).unwrap();
        }

        fn target(&self) -> NvmetTarget {
            NvmetTarget {
                configuration: Configuration {
                    root: self.directory.path().to_path_buf(),
                },
                instance: INSTANCE,
                address: "192.0.2.10".parse().unwrap(),
                port: 4420,
            }
        }

        fn status(&self) -> ExportStatus {
            self.target().status(&self.spec).unwrap()
        }
    }

    #[test]
    fn recorded_export_is_complete() {
        assert_eq!(RecordedTree::new().status(), ExportStatus::Complete);
    }

    #[test]
    fn every_other_attribute_value_makes_an_export_incomplete() {
        let subsystem_attributes = RECORDED_ATTRIBUTES
            .iter()
            .filter(|(attribute, _)| attribute.starts_with("SUBSYSTEM"));
        for (attribute, value) in subsystem_attributes {
            let tree = RecordedTree::new();
            for other_value in ["\n", "2\n", &format!("{value}\n"), &format!(" {value}")] {
                fs::write(tree.path(attribute), other_value).unwrap();
                assert_eq!(tree.status(), ExportStatus::Incomplete, "{attribute}");
            }
            fs::remove_file(tree.path(attribute)).unwrap();
            assert_eq!(tree.status(), ExportStatus::Incomplete, "{attribute}");
        }
    }

    #[test]
    fn export_is_complete_only_for_exactly_its_own_host() {
        let mut tree = RecordedTree::new();
        tree.allow_host("node-2");
        assert_eq!(tree.status(), ExportStatus::Incomplete);

        let first_host = &tree.spec.host.nqn;
        fs::remove_file(tree.path(&format!("SUBSYSTEM/allowed_hosts/{first_host}"))).unwrap();
        assert_eq!(tree.status(), ExportStatus::Incomplete);

        tree.spec.host = host_identity(INSTANCE, "node-2");
        assert_eq!(tree.status(), ExportStatus::Complete);
    }

    /// While a fence runs, looking at the namespace would wait for it.
    #[test]
    fn without_a_link_to_the_port_the_namespace_is_not_touched() {
        let tree = RecordedTree::new();
        fs::remove_file(tree.link(&tree.spec.name.to_string())).unwrap();
        // Reading these now would be an error.
        fs::remove_dir_all(tree.path("SUBSYSTEM/namespaces")).unwrap();
        fs::write(tree.path("SUBSYSTEM/namespaces"), "").unwrap();
        assert_eq!(tree.status(), ExportStatus::Incomplete);
        assert_eq!(
            tree.target().list().unwrap(),
            [ListedExport {
                name: tree.spec.name,
                status: ExportStatus::Incomplete
            }]
        );
    }

    #[test]
    fn missing_export_and_missing_configuration_are_different() {
        let mut tree = RecordedTree::new();
        tree.spec.name.generation = tree.spec.name.generation.next();
        assert_eq!(tree.status(), ExportStatus::Missing);

        fs::remove_dir_all(tree.path("subsystems")).unwrap();
        let target = tree.target();
        target.status(&tree.spec).unwrap_err();
        target.port_is_open().unwrap_err();
        target.list().unwrap_err();
        target
            .withdraw(&tree.spec.name, &tree.spec.backing_file)
            .unwrap_err();
    }

    #[test]
    fn list_contains_all_exports_of_the_driver_and_nothing_else() {
        let tree = RecordedTree::new();
        let foreign_name = ExportName {
            instance: OTHER_INSTANCE,
            ..tree.spec.name
        };
        tree.add_subsystem(&foreign_name.to_string());
        tree.add_subsystem(&placeholder_nqn(OTHER_INSTANCE));
        tree.add_subsystem("nqn.2014-08.org.nvmexpress:other-software");

        let names: Vec<ExportName> = tree
            .target()
            .list()
            .unwrap()
            .into_iter()
            .map(|export| export.name)
            .collect();
        assert_eq!(names, [tree.spec.name, foreign_name]);
    }

    /// It may be the export of a newer version, so the agent must not overlook it.
    #[test]
    fn unreadable_name_of_this_driver_is_an_error() {
        let tree = RecordedTree::new();
        let unknown_name = format!("{NQN_PREFIX}:something-new");
        tree.add_subsystem(&unknown_name);
        let error = tree.target().list().unwrap_err();
        assert!(matches!(error, TargetError::UnknownExport(name) if name == unknown_name));
    }

    #[test]
    fn leftover_of_the_check_script_is_an_error_that_names_the_remedy() {
        let tree = RecordedTree::new();
        tree.add_subsystem(&format!("{NQN_PREFIX}:nas-check:{}", Uuid::from_u128(1)));
        let error = tree.target().list().unwrap_err();
        assert!(matches!(error, TargetError::LeftByCheckScript(_)));
        assert!(error.to_string().contains("nas-check.sh cleanup"));
    }

    #[test]
    fn port_is_open_only_with_the_placeholder_and_the_right_settings() {
        let tree = RecordedTree::new();
        assert!(tree.target().port_is_open().unwrap());

        let other_port = NvmetTarget {
            port: 4421,
            ..tree.target()
        };
        assert!(!other_port.port_is_open().unwrap());
        let other_address = NvmetTarget {
            address: "2001:db8:1::10".parse().unwrap(),
            ..tree.target()
        };
        assert!(!other_address.port_is_open().unwrap());

        fs::remove_file(tree.link(&placeholder_nqn(INSTANCE))).unwrap();
        assert!(!tree.target().port_is_open().unwrap());
    }

    #[test]
    fn outdated_port_is_closed_only_if_nothing_is_attached_through_it() {
        let tree = RecordedTree::new();
        let placeholder = tree.link(&placeholder_nqn(INSTANCE));
        let export = tree.link(&tree.spec.name.to_string());
        let with_new_port = NvmetTarget {
            port: 4421,
            ..tree.target()
        };
        let with_new_address = NvmetTarget {
            address: "2001:db8:1::10".parse().unwrap(),
            ..tree.target()
        };

        for (target, expected) in [
            (&with_new_port, "192.0.2.10 port 4421"),
            (&with_new_address, "2001:db8:1::10 port 4420"),
        ] {
            let error = target.close_outdated_port().unwrap_err();
            assert!(
                matches!(&error, TargetError::OutdatedPortInUse { found, expected: named, users: 1 }
                    if found == "192.0.2.10 port 4420" && named == expected),
                "{error}"
            );
            assert!(placeholder.is_symlink() && export.is_symlink());
        }

        fs::remove_file(export).unwrap();
        tree.target().close_outdated_port().unwrap();
        assert!(placeholder.is_symlink(), "its settings are right");
        with_new_port.close_outdated_port().unwrap();
        assert!(!placeholder.is_symlink());
        // Closed already, and never opened since the NAS has started.
        with_new_port.close_outdated_port().unwrap();
        fs::remove_dir_all(tree.path("ports/1")).unwrap();
        with_new_port.close_outdated_port().unwrap();
    }

    /// The owner has started over with `agent init` and then given another port. The NAS has not restarted since.
    #[test]
    fn outdated_port_is_closed_although_an_earlier_agent_has_opened_it() {
        let tree = RecordedTree::new();
        let earlier_placeholder = tree.link(&placeholder_nqn(OTHER_INSTANCE));
        tree.add_subsystem(&placeholder_nqn(OTHER_INSTANCE));
        let with_new_port = NvmetTarget {
            port: 4421,
            ..tree.target()
        };
        // Only the attachment counts.
        let error = with_new_port.close_outdated_port().unwrap_err();
        assert!(
            matches!(error, TargetError::OutdatedPortInUse { users: 1, .. }),
            "{error}"
        );
        assert!(earlier_placeholder.is_symlink());

        fs::remove_file(tree.link(&tree.spec.name.to_string())).unwrap();
        fs::remove_file(tree.link(&placeholder_nqn(INSTANCE))).unwrap();
        with_new_port.close_outdated_port().unwrap();
        assert!(!earlier_placeholder.is_symlink());
    }

    #[test]
    fn link_of_other_software_is_neither_an_attachment_nor_removed() {
        let tree = RecordedTree::new();
        fs::remove_file(tree.link(&tree.spec.name.to_string())).unwrap();
        let foreign_name = "nqn.2014-08.org.nvmexpress:other-software";
        tree.add_subsystem(foreign_name);
        let with_new_port = NvmetTarget {
            port: 4421,
            ..tree.target()
        };
        with_new_port.close_outdated_port().unwrap();
        assert!(tree.link(foreign_name).is_symlink());
        assert!(tree.link(&placeholder_nqn(INSTANCE)).is_symlink());
    }

    #[test]
    fn serial_number_fits() {
        assert_eq!(
            serial_number(volume_id(INSTANCE, "pvc-1")),
            "c49f7492b0565a64bf87"
        );
    }
}
