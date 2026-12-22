//! What a node needs so that volumes work and stay safe on it. Checked at the start and then all the time.

use std::fs;
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use tokio::sync::watch;

use super::mounts::{self, Propagation};
use crate::nft::{self, NftError, TableSpec};

/// The first kernel with everything that the plugin uses.
const OLDEST_KERNEL: (u32, u32) = (6, 10);

const FABRICS_DEVICE: &str = "/dev/nvme-fabrics";
const MULTIPATH_SETTING: &str = "/sys/module/nvme_core/parameters/multipath";

const CHECK_INTERVAL: Duration = Duration::from_secs(30);

pub struct NodeChecks {
    pub kubelet_directory: PathBuf,
    /// Keeps the pods of this node away from the NAS's storage port.
    pub firewall: TableSpec,
}

impl NodeChecks {
    /// Everything that is wrong with this node, or `None`. Puts the firewall table in place if it is missing.
    pub async fn problem(&self) -> Option<String> {
        let system = rustix::system::uname();
        let results = [
            check_kernel(&system.release().to_string_lossy()),
            check_multipath(fs::read_to_string(MULTIPATH_SETTING).ok().as_deref()),
            check_fabrics_device(),
            self.check_propagation(),
            self.check_firewall().await,
        ];
        let problems: Vec<String> = results.into_iter().filter_map(Result::err).collect();
        (!problems.is_empty()).then(|| problems.join(". "))
    }

    /// Checks again and again. Kubernetes and the owner can repair everything here while the plugin runs, and other
    /// programs can remove the firewall table at any time.
    pub async fn repeat(self, current: watch::Sender<Option<String>>) {
        loop {
            tokio::time::sleep(CHECK_INTERVAL).await;
            report(&current, self.problem().await);
        }
    }

    /// If mounts of this container do not reach the host, pods see an empty directory and write to the node's own
    /// disk, without any error.
    fn check_propagation(&self) -> Result<(), String> {
        let directory = self.kubelet_directory.display();
        let mount = mounts::mount_containing(&self.kubelet_directory)
            .map_err(|error| format!("the kubelet's directory cannot be used: {error}"))?;
        match mount.propagation {
            Propagation::Shared => Ok(()),
            Propagation::Private | Propagation::ReceivesOnly => Err(format!(
                "mounts below {directory} would not reach the pods. The node plugin's container needs this \
                 directory of the host at the same path, with mountPropagation: Bidirectional"
            )),
        }
    }

    async fn check_firewall(&self) -> Result<(), String> {
        let name = self.firewall.name;
        let put_in_place = async || -> Result<bool, NftError> {
            if nft::is_applied(&self.firewall).await? {
                return Ok(true);
            }
            nft::apply(&self.firewall).await?;
            tracing::info!(
                "the firewall table {name} was missing or different and has been applied"
            );
            nft::is_applied(&self.firewall).await
        };
        match put_in_place().await {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!(
                "the firewall table {name} does not look as it should right after it was applied"
            )),
            Err(error) => Err(format!(
                "the firewall table {name} that keeps pods away from the NAS cannot be applied: {error}"
            )),
        }
    }
}

/// Makes a result known. It goes to the log only when it changes.
pub fn report(current: &watch::Sender<Option<String>>, problem: Option<String>) {
    current.send_if_modified(|known| {
        if *known == problem {
            return false;
        }
        match &problem {
            Some(problem) => tracing::error!("this node cannot take volumes: {problem}"),
            None => tracing::info!("this node can take volumes"),
        }
        *known = problem;
        true
    });
}

fn check_kernel(release: &str) -> Result<(), String> {
    let mut numbers = release
        .split(|character: char| !character.is_ascii_digit())
        .map(str::parse::<u32>);
    match (numbers.next(), numbers.next()) {
        (Some(Ok(major)), Some(Ok(minor))) if (major, minor) >= OLDEST_KERNEL => Ok(()),
        _ => {
            let (oldest_major, oldest_minor) = OLDEST_KERNEL;
            Err(format!(
                "the kernel is {release:?}, but the node plugin needs {oldest_major}.{oldest_minor} or newer"
            ))
        }
    }
}

/// Without multipath, the kernel handles lost connections in another way, and nobody has tested this driver with it.
fn check_multipath(setting: Option<&str>) -> Result<(), String> {
    match setting.map(str::trim) {
        Some("Y") => Ok(()),
        Some(_) => Err(
            "NVMe multipath is switched off. Remove nvme_core.multipath=N from the kernel's parameters"
                .to_string(),
        ),
        None => Err(format!(
            "{MULTIPATH_SETTING} does not exist. Either the kernel module nvme_tcp is not loaded, or this \
             kernel has no NVMe multipath"
        )),
    }
}

fn check_fabrics_device() -> Result<(), String> {
    match fs::exists(FABRICS_DEVICE) {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!(
            "{FABRICS_DEVICE} does not exist. Load the kernel module nvme_tcp when the node starts"
        )),
        Err(error) => Err(format!("cannot look at {FABRICS_DEVICE}: {error}")),
    }
}

/// Reads the address of the NAS that the firewall table names. With some addresses it would protect nothing.
pub fn parse_storage_address(text: &str) -> Result<IpAddr, String> {
    let address: IpAddr = text
        .parse()
        .map_err(|_reason| format!("{text:?} is not an IP address"))?;
    if let Some(ipv4_address) = nft::ipv4_written_as_ipv6(address) {
        return Err(format!(
            "{text:?} is an IPv4 address written as IPv6. Write the plain IPv4 address {ipv4_address}"
        ));
    }
    if address.is_unspecified() || address.is_multicast() {
        return Err(format!(
            "{text:?} cannot be the address of one machine. Write the fixed IP address of the NAS"
        ));
    }
    Ok(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_must_be_at_least_6_10() {
        for release in ["6.10.0", "6.12.63-v8+", "6.18.68", "7.0-rc1"] {
            assert_eq!(check_kernel(release), Ok(()), "{release}");
        }
        for release in ["6.9.12", "5.15.0-100-generic", "6", "", "linux"] {
            let problem = check_kernel(release).unwrap_err();
            assert!(problem.contains("needs 6.10 or newer"), "{problem}");
        }
    }

    #[test]
    fn multipath_must_be_switched_on() {
        assert_eq!(check_multipath(Some("Y\n")), Ok(()));
        let switched_off = check_multipath(Some("N\n")).unwrap_err();
        assert!(switched_off.contains("switched off"), "{switched_off}");
        let missing = check_multipath(None).unwrap_err();
        assert!(missing.contains("nvme_tcp is not loaded"), "{missing}");
    }

    #[test]
    fn storage_address_must_be_the_address_of_one_machine() {
        for text in ["192.0.2.10", "2001:db8:1::10"] {
            assert_eq!(parse_storage_address(text), Ok(text.parse().unwrap()));
        }
        for (text, expected) in [
            (
                "::ffff:192.0.2.10",
                "Write the plain IPv4 address 192.0.2.10",
            ),
            ("::192.0.2.10", "Write the plain IPv4 address 192.0.2.10"),
            ("0.0.0.0", "cannot be the address of one machine"),
            ("ff02::1", "cannot be the address of one machine"),
            ("nas.example.org", "is not an IP address"),
            ("192.0.2.10:4420", "is not an IP address"),
        ] {
            let problem = parse_storage_address(text).unwrap_err();
            assert!(problem.contains(expected), "{problem}");
        }
    }

    #[test]
    fn a_problem_is_known_until_it_is_solved() {
        let (sender, receiver) = watch::channel(None);
        report(&sender, Some("no multipath".to_string()));
        assert_eq!(receiver.borrow().as_deref(), Some("no multipath"));
        report(&sender, None);
        assert_eq!(*receiver.borrow(), None);
    }
}
