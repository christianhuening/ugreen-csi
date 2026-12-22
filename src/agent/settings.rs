//! The settings of the agent, from the file `agent.toml` in its volume directory.

use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use ipnet::IpNet;
use serde::{Deserialize, Deserializer, de};
use thiserror::Error;

/// The name of the settings file in the volume directory.
pub const SETTINGS_FILE: &str = "agent.toml";

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSettings {
    /// The volume directory, from which these settings were loaded. The file itself does not name it.
    #[serde(skip)]
    pub directory: PathBuf,
    /// The fixed address of the NAS under which the nodes reach their volumes.
    pub storage_address: IpAddr,
    #[serde(default = "default_nvme_port")]
    pub nvme_port: u16,
    #[serde(default = "default_agent_port")]
    pub agent_port: u16,
    /// Who may reach the two ports. In the file, each entry is an address or a network.
    #[serde(default, deserialize_with = "deserialize_clients")]
    pub allowed_clients: Vec<IpNet>,
    #[serde(default)]
    pub firewall: Firewall,
}

/// Who keeps strangers away from the two ports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Firewall {
    /// The agent, with its own nftables table.
    #[default]
    Managed,
    /// The owner, for example with a separate storage network.
    External,
}

#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("cannot read {}: {source}", file.display())]
    Read { file: PathBuf, source: io::Error },
    #[error("{}: {source}", file.display())]
    Parse {
        file: PathBuf,
        source: toml::de::Error,
    },
    #[error("{}: {problem}", file.display())]
    Invalid { file: PathBuf, problem: String },
}

impl AgentSettings {
    pub fn load(directory: &Path) -> Result<Self, SettingsError> {
        let file = directory.join(SETTINGS_FILE);
        let text = match fs::read_to_string(&file) {
            Ok(text) => text,
            Err(source) => return Err(SettingsError::Read { file, source }),
        };
        let settings = match toml::from_str::<Self>(&text) {
            Ok(settings) => Self {
                directory: directory.to_path_buf(),
                ..settings
            },
            Err(source) => return Err(SettingsError::Parse { file, source }),
        };
        match settings.problem() {
            Some(problem) => Err(SettingsError::Invalid { file, problem }),
            None => Ok(settings),
        }
    }

    /// What is wrong with values that are readable one by one.
    fn problem(&self) -> Option<String> {
        let Self {
            directory: _,
            storage_address,
            nvme_port,
            agent_port,
            allowed_clients,
            firewall,
        } = self;
        if let Some(ipv4_address) = ipv4_written_as_ipv6(*storage_address) {
            return Some(format!(
                "storage_address = \"{storage_address}\" is an IPv4 address written as IPv6. Write the \
                 plain IPv4 address {ipv4_address}"
            ));
        }
        // The firewall rules name this address. With one of these, they would protect nothing.
        if storage_address.is_unspecified() || storage_address.is_multicast() {
            return Some(format!(
                "storage_address = \"{storage_address}\" cannot be the address of one machine. \
                 Write the fixed IP address of the NAS"
            ));
        }
        for (key, port) in [("nvme_port", nvme_port), ("agent_port", agent_port)] {
            if *port == 0 {
                return Some(format!("{key} must not be 0"));
            }
        }
        if nvme_port == agent_port {
            return Some(format!(
                "nvme_port and agent_port are both {nvme_port}. They must differ"
            ));
        }
        match firewall {
            Firewall::External => None,
            Firewall::Managed if allowed_clients.is_empty() => Some(
                "allowed_clients is empty, so no node could reach its volumes. List the addresses \
                 or networks of the cluster nodes"
                    .to_string(),
            ),
            Firewall::Managed => {
                (self.ignored_clients().len() == allowed_clients.len()).then(|| {
                    format!(
                        "no entry of allowed_clients has the same IP version as storage_address = \
                         \"{storage_address}\", so no node could reach its volumes"
                    )
                })
            }
        }
    }

    /// The entries of `allowed_clients` that the firewall leaves out. They have another IP version than the
    /// storage address, so nobody can reach it from there.
    pub fn ignored_clients(&self) -> Vec<IpNet> {
        self.allowed_clients
            .iter()
            .filter(|client| client.addr().is_ipv4() != self.storage_address.is_ipv4())
            .copied()
            .collect()
    }
}

fn default_nvme_port() -> u16 {
    4420
}

fn default_agent_port() -> u16 {
    7420
}

fn deserialize_clients<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<IpNet>, D::Error> {
    Vec::<String>::deserialize(deserializer)?
        .iter()
        .map(|text| parse_client(text).map_err(de::Error::custom))
        .collect()
}

fn parse_client(text: &str) -> Result<IpNet, String> {
    let network = parse_address_or_network(text).ok_or_else(|| {
        format!("{text:?} is neither an IP address nor a network such as \"192.0.2.0/24\"")
    })?;
    if let Some(ipv4_address) = ipv4_written_as_ipv6(network.addr()) {
        return Err(format!(
            "{text:?} is IPv4 written as IPv6. Write the plain IPv4 address {ipv4_address}, for a network \
             with its IPv4 prefix length"
        ));
    }
    // Somebody who means one machine and copies its address with the prefix length would let in all others.
    if network != network.trunc() {
        return Err(format!(
            "{text:?} can mean two things. Write \"{}\" for the whole network or \"{}\" for one machine",
            network.trunc(),
            network.addr()
        ));
    }
    Ok(network)
}

fn parse_address_or_network(text: &str) -> Option<IpNet> {
    match text.parse::<IpAddr>() {
        Ok(address) => Some(address.into()),
        Err(_) => text.parse().ok(),
    }
}

/// The IPv4 address in `::ffff:192.0.2.11` or in the outdated form `::192.0.2.11`.
///
/// No machine in a network has such an address, so firewall rules with it would protect nothing and let nobody
/// in. Besides, nft may list the outdated form differently from how Rust writes it, and then
/// `nft::is_applied` never recognises the table.
fn ipv4_written_as_ipv6(address: IpAddr) -> Option<Ipv4Addr> {
    match address {
        IpAddr::V4(_) => None,
        IpAddr::V6(address) => address.to_ipv4_mapped().or_else(|| {
            // `::`, `::1` and the other very small numbers are ordinary IPv6 addresses.
            address
                .to_ipv4()
                .filter(|ipv4_address| u32::from(*ipv4_address) > 0xffff)
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: &str) -> Result<AgentSettings, SettingsError> {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("agent.toml"), text).unwrap();
        AgentSettings::load(directory.path())
    }

    fn networks(texts: &[&str]) -> Vec<IpNet> {
        texts.iter().map(|text| text.parse().unwrap()).collect()
    }

    #[test]
    fn reads_every_setting() {
        let directory = tempfile::tempdir().unwrap();
        let text = r#"
            storage_address = "2001:db8:1::10"
            nvme_port = 14420
            agent_port = 17420
            allowed_clients = ["192.0.2.11", "192.0.2.128/25", "2001:db8:1::11", "2001:db8:2::/64"]
            firewall = "external"
        "#;
        std::fs::write(directory.path().join("agent.toml"), text).unwrap();
        assert_eq!(
            AgentSettings::load(directory.path()).unwrap(),
            AgentSettings {
                directory: directory.path().to_path_buf(),
                storage_address: "2001:db8:1::10".parse().unwrap(),
                nvme_port: 14420,
                agent_port: 17420,
                allowed_clients: networks(&[
                    "192.0.2.11/32",
                    "192.0.2.128/25",
                    "2001:db8:1::11/128",
                    "2001:db8:2::/64",
                ]),
                firewall: Firewall::External,
            }
        );
    }

    #[test]
    fn ports_and_firewall_have_defaults() {
        let settings =
            load("storage_address = \"192.0.2.10\"\nallowed_clients = [\"192.0.2.11\"]").unwrap();
        assert_eq!(settings.nvme_port, 4420);
        assert_eq!(settings.agent_port, 7420);
        assert_eq!(settings.firewall, Firewall::Managed);
    }

    #[test]
    fn unknown_key_is_refused_with_key_and_file() {
        for key in ["allowed_client", "directory"] {
            let error = load(&format!(
                "storage_address = \"192.0.2.10\"\nallowed_clients = [\"192.0.2.11\"]\n{key} = \"x\""
            ))
            .unwrap_err()
            .to_string();
            assert!(error.contains(&format!("unknown field `{key}`")), "{error}");
            assert!(error.contains("agent.toml"), "{error}");
        }
    }

    #[test]
    fn managed_firewall_needs_a_client() {
        for clients in ["", "allowed_clients = []"] {
            let error = load(&format!("storage_address = \"192.0.2.10\"\n{clients}"))
                .unwrap_err()
                .to_string();
            assert!(error.contains("allowed_clients is empty"), "{error}");
            assert!(error.contains("agent.toml"), "{error}");
        }
        load("storage_address = \"192.0.2.10\"\nfirewall = \"external\"").unwrap();
    }

    /// An IPv6 client can never open a connection to an IPv4 address.
    #[test]
    fn managed_firewall_needs_a_client_that_can_reach_the_storage_address() {
        for (storage_address, client) in [
            ("192.0.2.10", "2001:db8:1::11"),
            ("2001:db8:1::10", "192.0.2.0/24"),
        ] {
            let error = load(&format!(
                "storage_address = \"{storage_address}\"\nallowed_clients = [\"{client}\"]"
            ))
            .unwrap_err()
            .to_string();
            assert!(error.contains("same IP version"), "{error}");
        }
    }

    #[test]
    fn wrong_values_are_refused_and_named() {
        let valid_address = "storage_address = \"192.0.2.10\"";
        let valid_clients = "allowed_clients = [\"192.0.2.11\"]";
        for (text, expected) in [
            (valid_clients.to_string(), "storage_address"),
            (
                format!("storage_address = \"nas\"\n{valid_clients}"),
                "storage_address",
            ),
            (
                format!("storage_address = \"0.0.0.0\"\n{valid_clients}"),
                "0.0.0.0",
            ),
            (
                format!("storage_address = \"::\"\n{valid_clients}"),
                "storage_address = \"::\"",
            ),
            (
                format!("storage_address = \"224.0.0.1\"\n{valid_clients}"),
                "224.0.0.1",
            ),
            (
                format!("storage_address = \"::ffff:192.0.2.10\"\n{valid_clients}"),
                "plain IPv4 address 192.0.2.10",
            ),
            (
                "storage_address = \"::192.0.2.10\"\nallowed_clients = [\"2001:db8:1::11\"]"
                    .to_string(),
                "plain IPv4 address 192.0.2.10",
            ),
            (
                format!("{valid_address}\nallowed_clients = [\"::ffff:192.0.2.11\"]"),
                "plain IPv4 address 192.0.2.11",
            ),
            (
                format!("{valid_address}\nallowed_clients = [\"::192.0.2.11\"]"),
                "plain IPv4 address 192.0.2.11",
            ),
            (
                format!("{valid_address}\nallowed_clients = [\"::192.0.2.0/120\"]"),
                "plain IPv4 address 192.0.2.0",
            ),
            (
                format!("{valid_address}\nallowed_clients = [\"node-1\"]"),
                "\"node-1\"",
            ),
            (
                format!("{valid_address}\nallowed_clients = [\"192.0.2.0/33\"]"),
                "\"192.0.2.0/33\"",
            ),
            (
                format!("{valid_address}\nallowed_clients = [\"192.0.2.11/24\"]"),
                "192.0.2.0/24",
            ),
            (
                format!("{valid_address}\n{valid_clients}\nfirewall = \"off\""),
                "`off`",
            ),
            (
                format!("{valid_address}\n{valid_clients}\nnvme_port = 0"),
                "nvme_port",
            ),
            (
                format!("{valid_address}\n{valid_clients}\nagent_port = 0"),
                "agent_port",
            ),
            (
                format!("{valid_address}\n{valid_clients}\nagent_port = 4420"),
                "agent_port",
            ),
            (
                format!("{valid_address}\n{valid_clients}\nnvme_port = 65536"),
                "nvme_port",
            ),
        ] {
            let error = load(&text).unwrap_err().to_string();
            assert!(error.contains(expected), "{text}\n{error}");
            assert!(error.contains("agent.toml"), "{error}");
        }
    }

    #[test]
    fn missing_file_is_named() {
        let directory = tempfile::tempdir().unwrap();
        let error = AgentSettings::load(directory.path()).unwrap_err();
        assert!(matches!(error, SettingsError::Read { .. }));
        assert!(error.to_string().contains("agent.toml"));
    }
}
