//! What the controller tells the node plugin about an attachment.
//!
//! Kubernetes keeps these texts with the attachment and passes them to every stage and publish call. Changing
//! a key cuts off the volumes that are attached while the driver is updated.

use std::collections::HashMap;
use std::fmt::Display;
use std::net::IpAddr;
use std::str::FromStr;

use thiserror::Error;

use crate::names::{ExportName, Generation, HostIdentity, VolumeId};
use crate::proto::agent::{Attachment, attachment::Transport};

const GENERATION: &str = "generation";
const TRANSPORT: &str = "transport";
const ADDRESS: &str = "address";
const PORT: &str = "port";
const SUBSYSTEM_NQN: &str = "subsystemNqn";
const VOLUME_UUID: &str = "volumeUuid";
const HOST_NQN: &str = "hostNqn";
const HOST_ID: &str = "hostId";

/// The only transport of this version.
const NVME_TCP: &str = "nvme-tcp";

/// One attachment of a volume to a node, and how the node reaches it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishContext {
    /// The subsystem to connect to. It also says which volume and which generation this is.
    pub export: ExportName,
    pub address: IpAddr,
    pub port: u16,
    /// The identity with which the node has to connect.
    pub host: HostIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PublishContextError {
    #[error("the connection data has no {key}")]
    Missing { key: &'static str },
    #[error("the connection data has an invalid {key}: {value:?}")]
    Invalid { key: &'static str, value: String },
    #[error(
        "the connection data contradicts itself: {key} is {value:?}, but the subsystem says {expected:?}"
    )]
    Contradiction {
        key: &'static str,
        value: String,
        expected: String,
    },
}

impl PublishContext {
    /// Reads the agent's answer to `Attach`.
    pub fn from_attachment(attachment: &Attachment) -> Result<Self, PublishContextError> {
        let Some(Transport::NvmeTcp(connection)) = &attachment.transport else {
            return Err(PublishContextError::Missing { key: TRANSPORT });
        };
        Self::from_map(&text_map([
            (GENERATION, attachment.generation.to_string()),
            (TRANSPORT, NVME_TCP.to_string()),
            (ADDRESS, connection.address.clone()),
            (PORT, connection.port.to_string()),
            (SUBSYSTEM_NQN, connection.subsystem_nqn.clone()),
            (VOLUME_UUID, connection.volume_uuid.clone()),
            (HOST_NQN, connection.host_nqn.clone()),
            (HOST_ID, connection.host_id.clone()),
        ]))
    }

    /// Reads what `to_map` wrote. Unknown keys are ignored, so that a newer controller can add some.
    pub fn from_map(entries: &HashMap<String, String>) -> Result<Self, PublishContextError> {
        let transport: String = parse(entries, TRANSPORT)?;
        if transport != NVME_TCP {
            return Err(PublishContextError::Invalid {
                key: TRANSPORT,
                value: transport,
            });
        }
        let export: ExportName = parse(entries, SUBSYSTEM_NQN)?;
        let generation = Generation(parse(entries, GENERATION)?);
        let volume: VolumeId = parse(entries, VOLUME_UUID)?;
        must_match(GENERATION, generation, export.generation)?;
        must_match(VOLUME_UUID, volume, export.volume)?;

        // The kernel gets this name in a list of options, so nothing else may come in with it.
        let host_nqn: String = parse(entries, HOST_NQN)?;
        let host = HostIdentity::with_id(parse(entries, HOST_ID)?);
        if host_nqn != host.nqn {
            return Err(PublishContextError::Invalid {
                key: HOST_NQN,
                value: host_nqn,
            });
        }
        Ok(Self {
            export,
            address: parse(entries, ADDRESS)?,
            port: parse(entries, PORT)?,
            host,
        })
    }

    /// The `publish_context` of a CSI call.
    pub fn to_map(&self) -> HashMap<String, String> {
        text_map([
            (GENERATION, self.export.generation.to_string()),
            (TRANSPORT, NVME_TCP.to_string()),
            (ADDRESS, self.address.to_string()),
            (PORT, self.port.to_string()),
            (SUBSYSTEM_NQN, self.export.to_string()),
            (VOLUME_UUID, self.export.volume.to_string()),
            (HOST_NQN, self.host.nqn.clone()),
            (HOST_ID, self.host.id.to_string()),
        ])
    }
}

fn text_map(entries: [(&str, String); 8]) -> HashMap<String, String> {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect()
}

fn parse<Value: FromStr>(
    entries: &HashMap<String, String>,
    key: &'static str,
) -> Result<Value, PublishContextError> {
    let text = entries
        .get(key)
        .ok_or(PublishContextError::Missing { key })?;
    text.parse()
        .map_err(|_reason| PublishContextError::Invalid {
            key,
            value: text.clone(),
        })
}

fn must_match<Value: PartialEq + Display>(
    key: &'static str,
    value: Value,
    expected: Value,
) -> Result<(), PublishContextError> {
    if value == expected {
        return Ok(());
    }
    Err(PublishContextError::Contradiction {
        key,
        value: value.to_string(),
        expected: expected.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::names::{InstanceId, host_identity, volume_id};
    use crate::proto::agent::NvmeTcp;

    const INSTANCE: InstanceId =
        InstanceId(Uuid::from_u128(0x0123_4567_89ab_4def_8123_4567_89ab_cdef));

    fn example() -> PublishContext {
        PublishContext {
            export: ExportName {
                instance: INSTANCE,
                volume: volume_id(INSTANCE, "pvc-1"),
                generation: Generation(7),
                nonce: 0xab,
            },
            address: IpAddr::from([192, 0, 2, 10]),
            port: 4420,
            host: host_identity(INSTANCE, "node-1"),
        }
    }

    fn attachment_of(publish_context: &PublishContext) -> Attachment {
        Attachment {
            generation: publish_context.export.generation.0,
            transport: Some(Transport::NvmeTcp(NvmeTcp {
                address: publish_context.address.to_string(),
                port: publish_context.port.into(),
                subsystem_nqn: publish_context.export.to_string(),
                volume_uuid: publish_context.export.volume.to_string(),
                host_nqn: publish_context.host.nqn.clone(),
                host_id: publish_context.host.id.to_string(),
            })),
        }
    }

    #[test]
    fn attachment_reaches_the_node_unchanged() {
        for address in ["192.0.2.10", "2001:db8:1::10"] {
            let publish_context = PublishContext {
                address: address.parse().unwrap(),
                ..example()
            };
            let sent = PublishContext::from_attachment(&attachment_of(&publish_context)).unwrap();
            assert_eq!(sent, publish_context);
            assert_eq!(PublishContext::from_map(&sent.to_map()), Ok(sent));
        }
    }

    /// Written down here because controller and node can be of different versions during an update.
    #[test]
    fn keys_and_values_are_fixed() {
        let expected = [
            ("generation", "7"),
            ("transport", "nvme-tcp"),
            ("address", "192.0.2.10"),
            ("port", "4420"),
            (
                "subsystemNqn",
                "nqn.2026-12.de.huenix.ugreen-csi:01234567-89ab-4def-8123-456789abcdef:\
                 c49f7492-b056-5a64-bf87-0008eb674168:7:00000000000000ab",
            ),
            ("volumeUuid", "c49f7492-b056-5a64-bf87-0008eb674168"),
            (
                "hostNqn",
                "nqn.2014-08.org.nvmexpress:uuid:c234805b-4028-5763-8f59-1df05c961707",
            ),
            ("hostId", "c234805b-4028-5763-8f59-1df05c961707"),
        ]
        .map(|(key, value)| (key.to_string(), value.to_string()));
        assert_eq!(example().to_map(), HashMap::from(expected));
    }

    #[test]
    fn every_missing_or_invalid_entry_is_named() {
        let complete = example().to_map();
        for key in complete.keys() {
            let mut without_key = complete.clone();
            without_key.remove(key);
            let error = PublishContext::from_map(&without_key).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("the connection data has no {key}")
            );

            let mut with_empty_value = complete.clone();
            with_empty_value.insert(key.clone(), String::new());
            let error = PublishContext::from_map(&with_empty_value).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("the connection data has an invalid {key}: \"\"")
            );
        }
    }

    #[test]
    fn unknown_transport_is_refused() {
        let mut entries = example().to_map();
        entries.insert("transport".to_string(), "iscsi".to_string());
        assert_eq!(
            PublishContext::from_map(&entries),
            Err(PublishContextError::Invalid {
                key: "transport",
                value: "iscsi".to_string()
            })
        );
        // What a controller sees when a newer agent uses a transport that it does not know.
        assert_eq!(
            PublishContext::from_attachment(&Attachment {
                generation: 7,
                transport: None
            }),
            Err(PublishContextError::Missing { key: "transport" })
        );
    }

    #[test]
    fn port_that_does_not_exist_is_refused() {
        let mut attachment = attachment_of(&example());
        if let Some(Transport::NvmeTcp(connection)) = &mut attachment.transport {
            connection.port = 70_000;
        }
        assert_eq!(
            PublishContext::from_attachment(&attachment),
            Err(PublishContextError::Invalid {
                key: "port",
                value: "70000".to_string()
            })
        );
    }

    /// The kernel reads the name from a list of options that are separated by commas, and the last one of a kind counts.
    #[test]
    fn host_name_cannot_bring_options_of_its_own() {
        let host_nqn = example().host.nqn;
        for value in [
            format!("{host_nqn},traddr=203.0.113.5,trsvcid=4421"),
            format!("{host_nqn}\n"),
            host_identity(INSTANCE, "node-2").nqn,
        ] {
            let mut entries = example().to_map();
            entries.insert("hostNqn".to_string(), value.clone());
            assert_eq!(
                PublishContext::from_map(&entries),
                Err(PublishContextError::Invalid {
                    key: "hostNqn",
                    value
                })
            );
        }
    }

    /// The node decides by generation and volume, so both must be those of the disk that it connects.
    #[test]
    fn contradictions_are_refused() {
        let other_volume = volume_id(INSTANCE, "pvc-2").to_string();
        for (key, value) in [("generation", "8"), ("volumeUuid", other_volume.as_str())] {
            let mut entries = example().to_map();
            entries.insert(key.to_string(), value.to_string());
            let error = PublishContext::from_map(&entries).unwrap_err();
            assert!(
                matches!(error, PublishContextError::Contradiction { key: found, .. } if found == key),
                "{error}"
            );
        }
    }
}
