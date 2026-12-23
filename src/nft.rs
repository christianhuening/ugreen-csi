//! The firewall: applies one nftables table and reads it back. The agent and the node plugin each have
//! their own table. The tables of others are never changed.
//!
//! Both tables follow the same rules:
//!
//! - They only ever drop. In nftables, "accept" ends one chain and the packet still visits the chains of all
//!   other tables at the same hook. "drop" is final. So no other table can let in what ours drops, whatever
//!   its priority is, and ours never lets in what another table drops.
//! - They look at every packet and make no exception for established connections. A client that is taken off
//!   the list is therefore cut off in the middle of a connection as well.
//! - They run after address translation (DNAT), which happens in the prerouting hook. So they see the address
//!   and port at which the packet really arrives, also when it was sent to another one.
//! - Their priority only decides the order: just before the usual filter chains at `filter`, which then need
//!   not look at packets that are dropped anyway.

use std::ffi::OsStr;
use std::net::{IpAddr, Ipv4Addr};
use std::process::Output;
use std::time::Duration;

use ipnet::IpNet;
use thiserror::Error;

use crate::process::{self, Limit, ProcessError};

/// nft only talks to the kernel, so it either answers soon or something is badly wrong.
const TIME_LIMIT: Limit = Limit::Within(Duration::from_secs(30));

/// One table of the family `inet`, which sees both IPv4 and IPv6.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableSpec {
    pub name: &'static str,
    /// Everything between the braces of the table, written exactly as `nft list table` shows it. Only spaces
    /// and line breaks may differ. `is_applied` relies on that.
    pub rules: String,
}

#[derive(Debug, Error)]
pub enum NftError {
    #[error(transparent)]
    Process(#[from] ProcessError),
    /// nft ran and refused.
    #[error("nft {arguments} failed: {message}")]
    Failed { arguments: String, message: String },
}

/// The table on the NAS: only `clients` reach the two ports of the storage address.
///
/// It uses the input hook, which all traffic to this machine passes, wherever it comes from: the network, a
/// container on the NAS or the NAS itself.
pub fn agent_table(
    storage: IpAddr,
    nvme_port: u16,
    agent_port: u16,
    clients: &[IpNet],
) -> TableSpec {
    let protocol = protocol(storage);
    let address_type = match storage {
        IpAddr::V4(_) => "ipv4_addr",
        IpAddr::V6(_) => "ipv6_addr",
    };
    // Clients of the other IP version cannot send anything to the storage address.
    let same_version: Vec<IpNet> = clients
        .iter()
        .filter(|client| client.addr().is_ipv4() == storage.is_ipv4())
        .copied()
        .collect();
    // nft refuses overlapping networks and lists the others in this order.
    let mut networks = IpNet::aggregate(&same_version);
    networks.sort();
    let elements: Vec<String> = networks.iter().map(address_or_network).collect();
    let elements_line = if elements.is_empty() {
        String::new()
    } else {
        format!("\t\telements = {{ {} }}\n", elements.join(", "))
    };
    let rules = format!(
        "\tset allowed_clients {{
\t\ttype {address_type}
\t\tflags interval
{elements_line}\t}}

\tchain input {{
\t\ttype filter hook input priority filter - 10; policy accept;
\t\t{protocol} daddr {storage} tcp dport {nvme_port} {protocol} saddr != @allowed_clients drop
\t\t{protocol} daddr {storage} tcp dport {agent_port} {protocol} saddr != @allowed_clients drop
\t}}
"
    );
    TableSpec {
        name: "ugreen_csi_agent",
        rules,
    }
}

/// One machine is written as its address alone, by nft as well as by people.
pub(crate) fn address_or_network(network: &IpNet) -> String {
    if network.prefix_len() == network.max_prefix_len() {
        network.addr().to_string()
    } else {
        network.to_string()
    }
}

/// The table on a cluster node: pods do not reach the storage port of the NAS. Their traffic would leave with
/// the node's address, so the NAS could not tell the difference.
///
/// It uses the forward hook. Traffic from a pod's own network namespace is routed through the node and passes
/// it, also when it arrives through the node's bridge and when a Kubernetes Service leads to the NAS. What the
/// node itself sends, which includes the kernel's NVMe connections, never passes it.
pub fn node_table(storage: IpAddr, nvme_port: u16) -> TableSpec {
    let protocol = protocol(storage);
    let rules = format!(
        "\tchain forward {{
\t\ttype filter hook forward priority filter - 10; policy accept;
\t\t{protocol} daddr {storage} tcp dport {nvme_port} drop
\t}}
"
    );
    TableSpec {
        name: "ugreen_csi_node",
        rules,
    }
}

/// The IPv4 address in `::ffff:192.0.2.11` or in the outdated form `::192.0.2.11`.
///
/// No machine in a network has such an address, so firewall rules with it would protect nothing and let nobody
/// in. Besides, nft may list the outdated form differently from how Rust writes it, and then
/// `is_applied` never recognises the table.
pub fn ipv4_written_as_ipv6(address: IpAddr) -> Option<Ipv4Addr> {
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

/// Why an address cannot be that of the NAS. With such an address, both tables would protect nothing. The caller puts the
/// address in front of the text.
pub fn problem_of_storage_address(address: IpAddr) -> Option<String> {
    if let Some(ipv4_address) = ipv4_written_as_ipv6(address) {
        Some(format!(
            "is an IPv4 address written as IPv6. Write the plain IPv4 address {ipv4_address}"
        ))
    } else if address.is_unspecified() || address.is_multicast() {
        Some(
            "cannot be the address of one machine. Write the fixed IP address of the NAS"
                .to_string(),
        )
    } else {
        None
    }
}

fn protocol(address: IpAddr) -> &'static str {
    match address {
        IpAddr::V4(_) => "ip",
        IpAddr::V6(_) => "ip6",
    }
}

/// Puts the table in place, whether it is missing, outdated or changed. nft hands the whole input to the
/// kernel as one transaction, so there is no moment without rules, and after an error the old ones stay.
pub async fn apply(table: &TableSpec) -> Result<(), NftError> {
    run_nft(&["--file", "-"], table.transaction()).await?;
    Ok(())
}

/// Asks the kernel whether it would take the table, and changes nothing.
pub async fn check(table: &TableSpec) -> Result<(), NftError> {
    run_nft(&["--check", "--file", "-"], table.transaction()).await?;
    Ok(())
}

/// Removes the table, whatever is in it. Returns whether there was one.
pub async fn remove(table: &TableSpec) -> Result<bool, NftError> {
    if !exists(table).await? {
        return Ok(false);
    }
    run_nft(&["delete", "table", "inet", table.name], String::new()).await?;
    Ok(true)
}

/// Whether the table is in place exactly as described, without anything missing, changed or added.
pub async fn is_applied(table: &TableSpec) -> Result<bool, NftError> {
    let arguments = ["--stateless", "list", "table", "inet", table.name];
    let error = match run_nft(&arguments, String::new()).await {
        Ok(output) => return Ok(table.is_listed_as(&String::from_utf8_lossy(&output.stdout))),
        Err(error) => error,
    };
    // A missing table is an error for nft like any other. The list of tables tells them apart.
    if exists(table).await? {
        Err(error)
    } else {
        Ok(false)
    }
}

/// Whether there is a table with this name.
async fn exists(table: &TableSpec) -> Result<bool, NftError> {
    let output = run_nft(&["list", "tables", "inet"], String::new()).await?;
    let heading = format!("table inet {}", table.name);
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line.trim() == heading))
}

impl TableSpec {
    fn definition(&self) -> String {
        format!("table inet {} {{\n{}}}\n", self.name, self.rules)
    }

    fn transaction(&self) -> String {
        let name = self.name;
        // Deleting a table that does not exist is an error, so the first line creates it if necessary.
        format!(
            "table inet {name}\ndelete table inet {name}\n{}",
            self.definition()
        )
    }

    fn is_listed_as(&self, listing: &str) -> bool {
        self.definition()
            .split_whitespace()
            .eq(listing.split_whitespace())
    }
}

async fn run_nft(arguments: &[&str], input: String) -> Result<Output, NftError> {
    let program_arguments: Vec<&OsStr> = arguments.iter().map(OsStr::new).collect();
    let output =
        process::run_with_input("nft", &program_arguments, input.into_bytes(), TIME_LIMIT).await?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(NftError::Failed {
            arguments: arguments.join(" "),
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn networks(texts: &[&str]) -> Vec<IpNet> {
        texts.iter().map(|text| text.parse().unwrap()).collect()
    }

    #[test]
    fn agent_table_for_an_ipv4_storage_address() {
        let clients = networks(&[
            "192.0.2.12/32",
            "198.51.100.0/24",
            "192.0.2.11/32",
            "2001:db8:1::11/128",
        ]);
        let table = agent_table(address("192.0.2.10"), 4420, 7420, &clients);
        assert_eq!(table.name, "ugreen_csi_agent");
        assert_eq!(
            table.rules,
            "\tset allowed_clients {
\t\ttype ipv4_addr
\t\tflags interval
\t\telements = { 192.0.2.11, 192.0.2.12, 198.51.100.0/24 }
\t}

\tchain input {
\t\ttype filter hook input priority filter - 10; policy accept;
\t\tip daddr 192.0.2.10 tcp dport 4420 ip saddr != @allowed_clients drop
\t\tip daddr 192.0.2.10 tcp dport 7420 ip saddr != @allowed_clients drop
\t}
"
        );
    }

    #[test]
    fn agent_table_for_an_ipv6_storage_address() {
        let clients = networks(&["192.0.2.11/32", "2001:db8:2::/64", "2001:db8:1::11/128"]);
        let table = agent_table(address("2001:db8:1::10"), 14420, 17420, &clients);
        assert_eq!(
            table.rules,
            "\tset allowed_clients {
\t\ttype ipv6_addr
\t\tflags interval
\t\telements = { 2001:db8:1::11, 2001:db8:2::/64 }
\t}

\tchain input {
\t\ttype filter hook input priority filter - 10; policy accept;
\t\tip6 daddr 2001:db8:1::10 tcp dport 14420 ip6 saddr != @allowed_clients drop
\t\tip6 daddr 2001:db8:1::10 tcp dport 17420 ip6 saddr != @allowed_clients drop
\t}
"
        );
    }

    /// nft refuses overlapping networks in one set.
    #[test]
    fn agent_table_joins_overlapping_clients() {
        let clients = networks(&[
            "192.0.2.11/32",
            "192.0.2.0/24",
            "192.0.2.11/32",
            "192.0.2.128/25",
        ]);
        let table = agent_table(address("192.0.2.10"), 4420, 7420, &clients);
        assert!(table.rules.contains("elements = { 192.0.2.0/24 }"));
    }

    /// The settings refuse an empty list. If one gets here anyway, nobody is let in.
    #[test]
    fn agent_table_without_clients_admits_nobody() {
        let table = agent_table(address("192.0.2.10"), 4420, 7420, &[]);
        assert!(!table.rules.contains("elements"));
        assert_eq!(
            table
                .rules
                .matches("ip saddr != @allowed_clients drop")
                .count(),
            2
        );
    }

    #[test]
    fn node_table_drops_forwarded_traffic_to_the_storage_port() {
        let table = node_table(address("192.0.2.10"), 4420);
        assert_eq!(table.name, "ugreen_csi_node");
        assert_eq!(
            table.rules,
            "\tchain forward {
\t\ttype filter hook forward priority filter - 10; policy accept;
\t\tip daddr 192.0.2.10 tcp dport 4420 drop
\t}
"
        );
        let table = node_table(address("2001:db8:1::10"), 14420);
        assert!(
            table
                .rules
                .contains("\t\tip6 daddr 2001:db8:1::10 tcp dport 14420 drop\n")
        );
    }

    #[test]
    fn transaction_replaces_only_our_table() {
        let table = node_table(address("192.0.2.10"), 4420);
        assert_eq!(
            table.transaction(),
            format!(
                "table inet ugreen_csi_node\ndelete table inet ugreen_csi_node\n\
                 table inet ugreen_csi_node {{\n{}}}\n",
                table.rules
            )
        );
    }

    #[test]
    fn listing_matches_only_the_same_rules() {
        let clients = networks(&["192.0.2.11/32", "192.0.2.12/32", "192.0.2.20/32"]);
        let table = agent_table(address("192.0.2.10"), 4420, 7420, &clients);
        // nft breaks long lists into lines.
        let listing = table
            .definition()
            .replace("192.0.2.12, ", "192.0.2.12,\n\t\t\t     ");
        assert!(table.is_listed_as(&listing));

        let rule = "\t\tip daddr 192.0.2.10 tcp dport 7420 ip saddr != @allowed_clients drop\n";
        for changed_listing in [
            listing.replace(rule, ""),
            listing.replace(rule, &format!("{rule}{rule}")),
            listing.replace(rule, &rule.replace("drop", "accept")),
            listing.replace("192.0.2.20", "192.0.2.21"),
            listing.replace("192.0.2.20 }", "192.0.2.20, 192.0.2.21 }"),
            listing.replace("filter - 10;", "filter;"),
            listing.replace("\tset ", "\tflags dormant\n\n\tset "),
            String::new(),
        ] {
            assert_ne!(changed_listing, listing);
            assert!(!table.is_listed_as(&changed_listing), "{changed_listing}");
        }
    }
}
