//! `ugreen-csi node abandon`: gives a volume on this node up, although not everything has reached the NAS.
//!
//! The driver never does this by itself. It is for a NAS that does not come back, or for a volume that Kubernetes
//! cannot take off the node for another reason.

use std::collections::BTreeSet;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::time::Duration;

use thiserror::Error;

use super::DeviceNumber;
use super::mounts::{self, MountEntry};
use super::nvme::{Connection, ControllerState, DeleteError, NvmeHost};
use super::stage_record::StageRecords;
use crate::names::VolumeId;

/// While the NAS is away, the kernel can need more than a minute to delete a connection.
const DELETE_LIMIT: Duration = Duration::from_secs(180);

#[derive(Debug, Error)]
pub enum AbandonError {
    #[error("this is not the ID of the volume, so nothing was changed")]
    NotConfirmed,
    #[error(
        "the node has connected or mounted the volume again while this command waited for the answer, so nothing was \
         changed. Run the command again to see what is there now"
    )]
    Changed,
    #[error("{0}. Run the command again to go on waiting")]
    Delete(#[from] DeleteError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Asks for confirmation, unless `confirmation` already names the volume, and then deletes the volume's connections
/// and unmounts it. Whatever an interrupted run has left, the next one completes.
///
/// It does not wait for calls that the running node plugin is working on. They may be the reason for this command,
/// and they fail as soon as the connection is gone.
pub async fn run(
    volume: VolumeId,
    confirmation: Option<VolumeId>,
    state_directory: &Path,
) -> Result<(), AbandonError> {
    let host = NvmeHost::default();
    let records = StageRecords::open_existing(state_directory)?;
    let announced = Holdings::find(&host, &records, volume)?;
    if announced.connections.is_empty() && announced.mounts.is_empty() {
        println!("The volume {volume} is not on this node. There is nothing to give up.");
        return Ok(());
    }

    print!("{}", announced.announcement(volume));
    let confirmation = match confirmation {
        Some(confirmation) => confirmation.to_string(),
        None => ask_for_volume()?,
    };
    if confirmation != volume.to_string() {
        return Err(AbandonError::NotConfirmed);
    }
    // The node plugin goes on while a person reads and types. It can have repaired the volume by now.
    let found = Holdings::find(&host, &records, volume)?;
    if !found.is_part_of(&announced) {
        return Err(AbandonError::Changed);
    }

    // First the connections: without them, requests fail instead of waiting, so nothing below can hang.
    for connection in &found.connections {
        println!(
            "Deleting the connection {}. This can take a minute or two.",
            connection.controller
        );
        host.abandon_and_wait(connection, DELETE_LIMIT).await?;
        println!("Deleted the connection {}.", connection.controller);
    }
    let disks: Vec<DeviceNumber> = found.mounts.iter().map(|mount| mount.device).collect();
    let (in_pods, others) = found.mount_points();
    for mount_point in others {
        let place = mount_point.display();
        match mounts::unmount_lazily(mount_point, &disks)? {
            None => println!("Unmounted {place}."),
            Some(_) => println!("Left {place} alone, because a new disk is mounted there by now."),
        }
    }
    println!("Done. What had not reached the NAS is lost.");
    if !in_pods.is_empty() {
        println!(
            "The pods named above now get errors from the volume. Delete them, or wait until Kubernetes gives \
             them the volume again."
        );
    }
    Ok(())
}

/// What this node has of a volume at one moment.
struct Holdings {
    connections: Vec<Connection>,
    /// Every mount of the volume's disks, also of those that are gone.
    mounts: Vec<MountEntry>,
}

impl Holdings {
    fn find(host: &NvmeHost, records: &StageRecords, volume: VolumeId) -> io::Result<Self> {
        let mut disks: Vec<DeviceNumber> = Vec::new();
        for disk in host.disks_of(volume)? {
            disks.push(disk.device);
        }
        // Once a disk is gone, the kernel no longer tells to which volume its mounts belong. The record still knows
        // the staging path, and a dead disk there can only be this volume's.
        if let Some(staged) = records.staged_volume(volume) {
            for disk in mounts::disks_at(&staged.staging)? {
                if !host.is_of_others(disk, volume)? {
                    disks.push(disk);
                }
            }
        }
        Ok(Self {
            connections: host.connections_of(volume)?,
            mounts: mounts::mounts_of(&disks)?,
        })
    }

    /// The paths in directories of pods, and all others.
    fn mount_points(&self) -> (BTreeSet<&Path>, BTreeSet<&Path>) {
        let mount_points = self.mounts.iter().map(|mount| mount.mount_point.as_path());
        mount_points.partition(|mount_point| is_in_pod(mount_point))
    }

    /// Whether nothing is here that `announced` did not have, and no connection works again that did not. It does no
    /// harm if something has gone.
    fn is_part_of(&self, announced: &Self) -> bool {
        let is_connection_known = |connection: &Connection| {
            announced.connections.iter().any(|known| {
                // What a person wanted to give up can arrive now.
                let has_come_back = connection.state == ControllerState::Live
                    && known.state != ControllerState::Live;
                (&known.controller, known.export) == (&connection.controller, connection.export)
                    && !has_come_back
            })
        };
        let is_mount_known = |mount: &MountEntry| {
            announced.mounts.iter().any(|known| {
                (&known.mount_point, known.device) == (&mount.mount_point, mount.device)
            })
        };
        self.connections.iter().all(is_connection_known) && self.mounts.iter().all(is_mount_known)
    }

    /// What a person has to know before answering.
    fn announcement(&self, volume: VolumeId) -> String {
        let mut text = format!("The volume {volume} on this node:\n");
        for connection in &self.connections {
            text += &format!("  connection {connection}\n");
        }
        let (in_pods, others) = self.mount_points();
        for mount_point in others {
            text += &format!("  mounted at {}\n", mount_point.display());
        }
        for mount_point in in_pods {
            text += &format!("  used by a pod at {}\n", mount_point.display());
        }
        text += if self.connections.is_empty() {
            "\nIts connection is already gone, and everything that had not reached the NAS by then IS LOST. This takes \
             away what is left of the volume, so that the node can connect it again.\n"
        } else {
            "\nThis deletes the connection. Everything that applications have written and that has not reached the NAS \
             yet IS LOST, also if it was written long ago.\n\
             If the NAS can come back, wait for it instead: the volume then comes back by itself. If only the network \
             was interrupted, nothing gets lost then. After a restart of the NAS, what had not reached it is lost in \
             any case.\n"
        };
        text
    }
}

fn ask_for_volume() -> io::Result<String> {
    print!("To go on, type the volume's ID: ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer)?;
    Ok(answer.trim().to_string())
}

/// Whether Kubernetes has made this directory for a pod: `.../pods/<pod>/volumes/...` or, for a single directory
/// of a volume, `.../pods/<pod>/volume-subpaths/...`.
///
/// These keep their dead mounts. Without them, a restarting container would find an empty directory on the node's
/// own disk, and a database would start from nothing. Kubernetes removes them together with the pod.
fn is_in_pod(mount_point: &Path) -> bool {
    let parts: Vec<_> = mount_point.iter().collect();
    parts
        .windows(3)
        .any(|parts| parts[0] == "pods" && (parts[2] == "volumes" || parts[2] == "volume-subpaths"))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::node::fake_machine::attachment;
    use crate::node::mounts::Propagation;

    const STAGING: &str = "/kubelet/plugins/globalmount";
    const POD: &str = "/kubelet/pods/one/volumes/mount";

    fn connection(generation: u64, state: ControllerState) -> Connection {
        Connection {
            controller: "nvme0".to_string(),
            export: attachment(generation).export,
            state,
        }
    }

    fn mount(mount_point: &str, minor: u32) -> MountEntry {
        MountEntry {
            mount_point: PathBuf::from(mount_point),
            device: DeviceNumber { major: 259, minor },
            options: Vec::new(),
            propagation: Propagation::Private,
            stopped_after_error: false,
        }
    }

    /// While the command waits for an answer, the NAS can come back and the plugin can repair the volume.
    #[test]
    fn only_what_was_announced_is_given_up() {
        let holdings = |connections: &[Connection], mounts: &[MountEntry]| Holdings {
            connections: connections.to_vec(),
            mounts: mounts.to_vec(),
        };
        let old_connection = connection(1, ControllerState::Connecting);
        let old_mounts = [mount(STAGING, 1), mount(POD, 1)];
        let announced = holdings(std::slice::from_ref(&old_connection), &old_mounts);
        for unchanged in [
            holdings(std::slice::from_ref(&old_connection), &old_mounts),
            holdings(&[connection(1, ControllerState::Deleting)], &old_mounts),
            // The pod is gone, or the kernel has dropped the connection by itself.
            holdings(&[old_connection], &old_mounts[..1]),
            holdings(&[], &old_mounts),
            holdings(&[], &[]),
        ] {
            assert!(unchanged.is_part_of(&announced));
        }
        let new_connection = connection(2, ControllerState::Live);
        let new_mount = mount(STAGING, 3);
        for changed in [
            // It works again, so what is still waiting can arrive.
            holdings(&[connection(1, ControllerState::Live)], &old_mounts),
            holdings(&[new_connection], &old_mounts),
            holdings(&[], &[&old_mounts[..], &[new_mount]].concat()),
            holdings(&[], &[mount("/kubelet/pods/two/volumes/mount", 1)]),
        ] {
            assert!(!changed.is_part_of(&announced));
        }

        // After a lost write, a connection that works is given up knowingly.
        let announced = holdings(&[connection(1, ControllerState::Live)], &old_mounts);
        for state in [ControllerState::Live, ControllerState::Connecting] {
            let unchanged = holdings(&[connection(1, state)], &old_mounts);
            assert!(unchanged.is_part_of(&announced));
        }
    }

    /// After a restart of the NAS, the node drops the old disk together with everything that was still waiting for it.
    /// So waiting saves everything only if the NAS has kept running.
    #[test]
    fn announcement_does_not_promise_more_than_waiting_can_save() {
        let holdings = |connections: &[Connection]| Holdings {
            connections: connections.to_vec(),
            mounts: vec![mount(STAGING, 1), mount(POD, 1)],
        };
        let volume = attachment(1).export.volume;
        let connected =
            holdings(&[connection(1, ControllerState::Connecting)]).announcement(volume);
        let gone = holdings(&[]).announcement(volume);
        for text in [&connected, &gone] {
            assert!(text.contains(&volume.to_string()), "{text}");
            assert!(
                text.contains(&format!("  mounted at {STAGING}\n")),
                "{text}"
            );
            assert!(
                text.contains(&format!("  used by a pod at {POD}\n")),
                "{text}"
            );
            assert!(text.contains("IS LOST"), "{text}");
        }
        for promise in [
            "If only the network was interrupted, nothing gets lost then.",
            "After a restart of the NAS, what had not reached it is lost in any case.",
        ] {
            assert!(connected.contains(promise), "{connected}");
        }
        assert!(!gone.contains("nothing gets lost"), "{gone}");
    }

    #[test]
    fn mounts_of_pods_are_told_from_the_staging_mount() {
        let pod = "/var/lib/kubelet/pods/0a1b2c3d-1111-2222-3333-444455556666";
        for path in [
            format!("{pod}/volumes/kubernetes.io~csi/pvc-1/mount"),
            format!("{pod}/volume-subpaths/pvc-1/postgres/0"),
            "/data/kube let/pods/one/volumes/kubernetes.io~csi/pvc-1/mount".to_string(),
        ] {
            assert!(is_in_pod(Path::new(&path)), "{path}");
        }
        for path in [
            "/var/lib/kubelet/plugins/kubernetes.io/csi/ugreen-csi.huenix.de/0123abcd/globalmount",
            "/pods/globalmount",
            "/",
        ] {
            assert!(!is_in_pod(Path::new(path)), "{path}");
        }
    }
}
