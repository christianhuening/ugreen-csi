//! The names and identities that the agent, the controller and the nodes agree on.
//!
//! All of them are stored in volumes, in the kernel's configuration or in Kubernetes. Changing how one of
//! them is derived or written cuts existing volumes off.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// The name under which Kubernetes knows this driver.
pub const DRIVER_NAME: &str = "ugreen-csi.huenix.de";

/// Every NVMe subsystem of this driver has a name that starts with this and a colon.
pub const NQN_PREFIX: &str = "nqn.2026-12.de.huenix.ugreen-csi";

/// The agent's certificate is issued for this name, so that it stays valid when the NAS gets a new address.
pub const AGENT_TLS_NAME: &str = "ugreen-csi-agent";

/// Identifies one agent and everything that belongs to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InstanceId(pub Uuid);

/// Identifies a volume in Kubernetes, on the NAS and as a disk on the node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VolumeId(pub Uuid);

/// The text is not an identifier as this driver writes it: a UUID in lower case with hyphens.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("{0:?} is not a valid ID")]
pub struct InvalidId(pub String);

/// Reads only the spelling that `Display` writes, so that one ID never has two names.
fn parse_id(text: &str) -> Result<Uuid, InvalidId> {
    Uuid::try_parse(text)
        .ok()
        .filter(|id| id.to_string() == text)
        .ok_or_else(|| InvalidId(text.to_string()))
}

impl fmt::Display for InstanceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for InstanceId {
    type Err = InvalidId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        parse_id(text).map(Self)
    }
}

impl fmt::Display for VolumeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for VolumeId {
    type Err = InvalidId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        parse_id(text).map(Self)
    }
}

/// Counts the attachments of one volume. It only ever goes up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Generation(pub u64);

impl Generation {
    /// The generation of a volume's first attachment.
    pub const FIRST: Self = Self(1);

    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

impl fmt::Display for Generation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// The volume that belongs to the name in a `CreateVolume` request. The same name always gives the same ID.
pub fn volume_id(instance: InstanceId, csi_name: &str) -> VolumeId {
    VolumeId(derive_id(instance, "volume", csi_name))
}

fn derive_id(instance: InstanceId, kind: &str, name: &str) -> Uuid {
    Uuid::new_v5(&instance.0, format!("{kind}:{name}").as_bytes())
}

/// The NVMe subsystem name of one export: one volume, for one node, for one attachment.
///
/// Written as `<prefix>:<instance>:<volume>:<generation>:<nonce as 16 hex digits>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExportName {
    pub instance: InstanceId,
    pub volume: VolumeId,
    pub generation: Generation,
    /// Drawn at random for each attachment, so that a name never comes back, not even for a volume that is
    /// deleted and created again.
    pub nonce: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ExportNameError {
    #[error("{0:?} does not belong to this driver")]
    ForeignPrefix(String),
    #[error("{0:?} belongs to this driver but does not name the export of a volume")]
    Malformed(String),
}

impl fmt::Display for ExportName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            instance,
            volume,
            generation,
            nonce,
        } = self;
        write!(
            formatter,
            "{NQN_PREFIX}:{instance}:{volume}:{generation}:{nonce:016x}"
        )
    }
}

impl FromStr for ExportName {
    type Err = ExportNameError;

    /// Reads only the exact text that `Display` writes.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let own_part = text
            .strip_prefix(NQN_PREFIX)
            .and_then(|rest| rest.strip_prefix(':'))
            .ok_or_else(|| ExportNameError::ForeignPrefix(text.to_string()))?;
        parse_own_part(own_part)
            .filter(|export_name| export_name.to_string() == text)
            .ok_or_else(|| ExportNameError::Malformed(text.to_string()))
    }
}

fn parse_own_part(own_part: &str) -> Option<ExportName> {
    let mut parts = own_part.split(':');
    let export_name = ExportName {
        instance: parts.next()?.parse().ok()?,
        volume: parts.next()?.parse().ok()?,
        generation: Generation(parts.next()?.parse().ok()?),
        nonce: u64::from_str_radix(parts.next()?, 16).ok()?,
    };
    parts.next().is_none().then_some(export_name)
}

/// The name of the empty subsystem that keeps the storage port open while no volume is attached.
pub fn placeholder_nqn(instance: InstanceId) -> String {
    format!("{NQN_PREFIX}:{instance}:placeholder")
}

/// The name and ID with which a node connects to the NAS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostIdentity {
    pub nqn: String,
    pub id: Uuid,
}

/// Derived from the node's name, so that it survives reboots and needs no file on the node.
pub fn host_identity(instance: InstanceId, node_name: &str) -> HostIdentity {
    HostIdentity::with_id(derive_id(instance, "node", node_name))
}

impl HostIdentity {
    /// The name always follows from the ID.
    pub fn with_id(id: Uuid) -> Self {
        Self {
            nqn: format!("nqn.2014-08.org.nvmexpress:uuid:{id}"),
            id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INSTANCE: InstanceId =
        InstanceId(Uuid::from_u128(0x0123_4567_89ab_4def_8123_4567_89ab_cdef));
    const OTHER_INSTANCE: InstanceId =
        InstanceId(Uuid::from_u128(0xfedc_ba98_7654_4321_8fed_cba9_8765_4321));

    fn example_export_name() -> ExportName {
        ExportName {
            instance: INSTANCE,
            volume: volume_id(INSTANCE, "pvc-1"),
            generation: Generation::FIRST.next(),
            nonce: 0xab,
        }
    }

    #[test]
    fn export_name_round_trips() {
        let export_name = example_export_name();
        let text = export_name.to_string();
        assert_eq!(
            text,
            "nqn.2026-12.de.huenix.ugreen-csi:01234567-89ab-4def-8123-456789abcdef:\
             c49f7492-b056-5a64-bf87-0008eb674168:2:00000000000000ab"
        );
        assert_eq!(text.parse(), Ok(export_name));
    }

    #[test]
    fn export_name_rejects_foreign_prefix() {
        let own_name = example_export_name().to_string();
        let own_parts = own_name.strip_prefix(NQN_PREFIX).unwrap();
        for foreign_prefix in [
            "nqn.2014-08.org.nvmexpress",
            "nqn.2026-12.de.huenix.ugreen-csi-other",
            "NQN.2026-12.de.huenix.ugreen-csi",
            "",
        ] {
            let foreign_name = format!("{foreign_prefix}{own_parts}");
            assert_eq!(
                foreign_name.parse::<ExportName>(),
                Err(ExportNameError::ForeignPrefix(foreign_name))
            );
        }
    }

    /// The kernel knows an export only by its exact name, so every other spelling is an error.
    #[test]
    fn export_name_rejects_every_other_spelling() {
        let name = example_export_name().to_string();
        for malformed_name in [
            placeholder_nqn(INSTANCE),
            format!("{NQN_PREFIX}:"),
            format!("{name}:"),
            format!("{name}\n"),
            name.replace(":2:", ":+2:"),
            name.replace(":2:", ":02:"),
            name.replace(":2:", "::"),
            name.replace(":2:", ":18446744073709551616:"),
            name.replace("ab-4def", "AB-4def"),
            name.replace("00000000000000ab", "ab"),
            name.replace("00000000000000ab", "00000000000000AB"),
        ] {
            assert_eq!(
                malformed_name.parse::<ExportName>(),
                Err(ExportNameError::Malformed(malformed_name))
            );
        }
    }

    #[test]
    fn placeholder_nqn_is_written_as_always() {
        // An updated agent must recognise the placeholder that the old one left in the kernel.
        assert_eq!(
            placeholder_nqn(INSTANCE),
            "nqn.2026-12.de.huenix.ugreen-csi:01234567-89ab-4def-8123-456789abcdef:placeholder"
        );
    }

    #[test]
    fn export_name_fits_223_bytes() {
        let longest_name = ExportName {
            generation: Generation(u64::MAX),
            nonce: u64::MAX,
            ..example_export_name()
        };
        assert!(longest_name.to_string().len() <= 223);
    }

    #[test]
    fn same_name_same_volume_id() {
        // Written down here because a changed derivation would lose every existing volume.
        assert_eq!(
            volume_id(INSTANCE, "pvc-1").to_string(),
            "c49f7492-b056-5a64-bf87-0008eb674168"
        );
        assert_ne!(volume_id(INSTANCE, "pvc-1"), volume_id(INSTANCE, "pvc-2"));
    }

    #[test]
    fn other_instance_other_volume_id() {
        assert_ne!(
            volume_id(INSTANCE, "pvc-1"),
            volume_id(OTHER_INSTANCE, "pvc-1")
        );
    }

    #[test]
    fn volume_id_accepts_only_its_own_spelling() {
        let volume = volume_id(INSTANCE, "pvc-1");
        assert_eq!(volume.to_string().parse(), Ok(volume));
        for other_spelling in [
            volume.to_string().to_uppercase(),
            volume.to_string().replace('-', ""),
            format!("{{{volume}}}"),
            "../../etc".to_string(),
            String::new(),
        ] {
            assert_eq!(
                other_spelling.parse::<VolumeId>(),
                Err(InvalidId(other_spelling))
            );
        }
    }

    #[test]
    fn identifiers_are_stored_as_plain_values() {
        let volume = volume_id(INSTANCE, "pvc-1");
        let stored = serde_json::to_string(&(INSTANCE, volume, Generation::FIRST)).unwrap();
        assert_eq!(stored, format!(r#"["{INSTANCE}","{volume}",1]"#));
        assert_eq!(
            serde_json::from_str::<(InstanceId, VolumeId, Generation)>(&stored).unwrap(),
            (INSTANCE, volume, Generation::FIRST)
        );
    }

    #[test]
    fn host_identity_is_stable_and_valid_for_253_character_node_name() {
        let node_name = format!("{}.example.org", "a".repeat(241));
        assert_eq!(node_name.len(), 253);
        let identity = host_identity(INSTANCE, &node_name);
        assert_eq!(identity, host_identity(INSTANCE, &node_name));
        // Written down here because every node must keep its identity across versions.
        assert_eq!(
            identity.id.to_string(),
            "be35e0e9-8840-5372-b157-15b4dee5d74d"
        );
        assert_eq!(
            identity.nqn,
            format!("nqn.2014-08.org.nvmexpress:uuid:{}", identity.id)
        );
        assert!(identity.nqn.len() <= 223);
        assert_ne!(identity, host_identity(INSTANCE, "node-1.example.org"));
        assert_ne!(identity, host_identity(OTHER_INSTANCE, &node_name));
    }
}
