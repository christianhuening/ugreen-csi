//! The node plugin. It works on this node only, and nothing here ever formats a disk.
//!
//! [`service`] answers Kubernetes, [`volume`] decides what happens in which order, and the other modules are its
//! building blocks. [`machine`] lies between them, so that tests can try the order without disks.
//!
//! Staging a volume takes these steps in this order. What a step needs from the one before is an argument that
//! only that step can make, so leaving one out does not compile:
//!
//! 1. [`nvme::NvmeHost::staged_disk`] and [`check::decide`]: is there anything to do? And
//!    [`mounts::MountOptions::parse`]: can it be done as asked?
//! 2. [`nvme::NvmeHost::delete_and_wait`] for every connection of an older generation, then
//!    [`nvme::NvmeHost::connect`], which refuses while such a connection is left.
//! 3. [`nvme::NvmeHost::find_disk`] gives a [`nvme::Disk`].
//! 4. [`nvme::NvmeHost::tune`] makes it a [`nvme::TunedDisk`].
//! 5. [`filesystem::check`] makes it a [`filesystem::CheckedDisk`]. If the connection was left over and
//!    [`nvme::NvmeHost::disk_use`] finds the disk busy, [`filesystem::CheckedDisk::already_mounted`] does.
//! 6. [`mounts::mount_ext4`] stores the stage record, mounts, and gives the staging [`mounts::MountEntry`].
//! 7. [`filesystem::grow_if_smaller`] and [`filesystem::apply_group`].
//! 8. [`mounts::place_private_clone`] shows the staging mount in the pod's directory.
//!
//! Taking it out of a pod's directory takes these:
//!
//! 1. [`filesystem::sync`] through the staging mount, unless the disk is dead or dies meanwhile. A lost write is noted in
//!    the stage record. While the connection is down, stop here.
//! 2. [`mounts::unmount_all`] for the pod's directory.
//!
//! Unstaging it takes these:
//!
//! 1. The same [`filesystem::sync`] once more, because other pods can have written since.
//! 2. [`mounts::unmount_all`].
//! 3. [`nvme::NvmeHost::disk_use`] for every disk of the volume. If one is busy, stop here.
//! 4. [`nvme::NvmeHost::delete_and_wait`] for every connection of the volume.
//!
//! Run all steps for a volume in one spawned task that owns the volume's lock. What a step has started goes on
//! when its future is dropped, and then nobody would keep the next call away from the disk.

pub mod abandon;
pub mod check;
#[cfg(test)]
mod fake_machine;
pub mod filesystem;
pub mod helper;
pub mod machine;
pub mod mounts;
pub mod nvme;
pub mod preflight;
pub mod service;
pub mod stage_record;
pub mod step;
pub mod volume;

use std::fmt;
use std::io;
use std::net::IpAddr;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::watch;
use tonic::service::Routes;

use crate::identity::IdentityService;
use crate::nft;
use crate::proto::csi::identity_server::IdentityServer;
use crate::proto::csi::node_server::NodeServer;
use crate::serve::{self, ServeError};
use machine::ThisNode;
use nvme::NvmeHost;
use preflight::NodeChecks;
use service::NodeService;
use stage_record::StageRecords;

/// The options of `ugreen-csi node`.
#[derive(Debug, clap::Args)]
pub struct NodeSettings {
    /// The unix socket on which Kubernetes calls.
    #[arg(long, value_name = "SOCKET")]
    pub csi_address: PathBuf,
    /// The name of this node in Kubernetes.
    #[arg(long, value_name = "NAME", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    pub node_name: String,
    /// The directory of the kubelet, at the same path as on the host. Usually /var/lib/kubelet.
    #[arg(long, value_name = "DIRECTORY")]
    pub kubelet_directory: PathBuf,
    /// The IP address under which the NAS serves its volumes, the same as in the agent's settings.
    #[arg(long, value_name = "ADDRESS", value_parser = preflight::parse_storage_address)]
    pub storage_address: IpAddr,
    /// The port that belongs to the storage address.
    #[arg(long, value_name = "PORT", default_value_t = 4420, value_parser = clap::value_parser!(u16).range(1..))]
    pub storage_port: u16,
    /// Where the plugin writes down which disks are mounted. Has to outlive the container.
    #[arg(long, value_name = "DIRECTORY")]
    pub state_directory: PathBuf,
}

#[derive(Debug, Error)]
pub enum NodeError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Serve(#[from] ServeError),
}

/// Runs the node plugin until the process is told to end.
pub async fn run(settings: NodeSettings) -> Result<(), NodeError> {
    let NodeSettings {
        csi_address,
        node_name,
        kubelet_directory,
        storage_address,
        storage_port,
        state_directory,
    } = settings;
    let stop = serve::stop_signal()?;
    let records = StageRecords::open(&state_directory)?;

    // The first check comes before the first call, so that no pod gets a volume from a node without a firewall.
    let checks = NodeChecks {
        kubelet_directory,
        firewall: nft::node_table(storage_address, storage_port),
    };
    let (sender, problem) = watch::channel(Some("the first check has not ended yet".to_string()));
    preflight::report(&sender, checks.problem().await);
    let checking = tokio::spawn(checks.repeat(sender));

    let machine = ThisNode {
        nvme: NvmeHost::default(),
        records: records.clone(),
        problem: problem.clone(),
    };
    let service = NodeService::new(machine, node_name, (storage_address, storage_port));
    let busy_volumes = service.busy_volumes();
    let routes = Routes::new(IdentityServer::new(IdentityService::new(problem)))
        .add_service(NodeServer::new(service));
    let result = serve::on_unix_socket(&csi_address, routes, stop).await;
    // The server has only waited for requests that are still open. If the rest takes too long as well, Kubernetes
    // ends the container.
    busy_volumes.wait_until_done().await;
    // A write-back goes on after its call has given up, and its error would be lost together with this process.
    helper::wait_for_syncs().await;
    records.store_lost_writes();
    checking.abort();
    Ok(result?)
}

/// The number under which the kernel knows a block device. Number and name both belong to one disk for as long as
/// that disk is open or mounted, even if the disk itself is gone; after that, both are given out again.
///
/// The mount table names a mounted disk by this number. That is why the stage record has it too.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeviceNumber {
    pub major: u32,
    pub minor: u32,
}

impl DeviceNumber {
    fn from_raw(raw: rustix::fs::Dev) -> Self {
        Self {
            major: rustix::fs::major(raw),
            minor: rustix::fs::minor(raw),
        }
    }
}

impl fmt::Display for DeviceNumber {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}:{}", self.major, self.minor)
    }
}

impl FromStr for DeviceNumber {
    type Err = io::Error;

    /// Reads the form that `/sys` and `/proc` use: `259:3`.
    fn from_str(text: &str) -> io::Result<Self> {
        text.split_once(':')
            .and_then(|(major, minor)| {
                Some(Self {
                    major: major.parse().ok()?,
                    minor: minor.parse().ok()?,
                })
            })
            .ok_or_else(|| invalid_data(format!("{text:?} is not a device number")))
    }
}

fn invalid_data(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Says in an error what was being done. For `map_err`.
fn while_doing<Source: Into<io::Error>>(
    action: impl fmt::Display,
) -> impl FnOnce(Source) -> io::Error {
    move |source| {
        let source = source.into();
        io::Error::new(source.kind(), format!("{action}: {source}"))
    }
}

/// Runs work that can wait for the NAS. It runs to its end even if nobody waits for the result any more.
async fn on_blocking_thread<Outcome: Send + 'static>(
    work: impl FnOnce() -> io::Result<Outcome> + Send + 'static,
) -> io::Result<Outcome> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(io::Error::from)
        .flatten()
}
