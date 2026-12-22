//! The node plugin's building blocks. They work on this node only, and nothing here ever formats a disk.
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
//! 5. [`filesystem::check`] makes it a [`filesystem::CheckedDisk`].
//! 6. [`mounts::mount_ext4`] stores the stage record, mounts, and gives the staging [`mounts::MountEntry`].
//! 7. [`filesystem::grow_if_smaller`] and [`filesystem::apply_group`].
//! 8. [`mounts::place_private_clone`] shows the staging mount in the pod's directory.
//!
//! Unstaging it takes these:
//!
//! 1. [`filesystem::sync`], unless the disk is dead.
//! 2. [`mounts::unmount_all`].
//! 3. [`nvme::NvmeHost::disk_use`] for every disk of the volume. If one is busy, stop here.
//! 4. [`nvme::NvmeHost::delete_and_wait`] for every connection of the volume.
//!
//! Run all steps for a volume in one spawned task that owns the volume's lock. What a step has started goes on
//! when its future is dropped, and then nobody would keep the next call away from the disk.

pub mod check;
pub mod filesystem;
pub mod helper;
pub mod mounts;
pub mod nvme;
pub mod stage_record;

use std::fmt;
use std::io;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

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
