//! What a CSI request may ask of this driver. Nothing here talks to the agent.

use std::collections::HashMap;

use tonic::Status;

use crate::proto::csi::volume_capability::{AccessType, access_mode::Mode};
use crate::proto::csi::{CapacityRange, VolumeCapability};
use crate::volume_size::rounded_size;

/// The provisioner adds these itself. A StorageClass has no parameters of its own.
const CLAIM_NAME: &str = "csi.storage.k8s.io/pvc/name";
const CLAIM_NAMESPACE: &str = "csi.storage.k8s.io/pvc/namespace";
const PERSISTENT_VOLUME_NAME: &str = "csi.storage.k8s.io/pv/name";

/// The PersistentVolumeClaim for which a volume is created. Empty if unknown.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Claim {
    pub namespace: String,
    pub name: String,
}

/// Reads the parameters of `CreateVolume`.
pub fn claim(parameters: &HashMap<String, String>) -> Result<Claim, Status> {
    let mut claim = Claim::default();
    for (key, value) in parameters {
        match key.as_str() {
            CLAIM_NAME => claim.name.clone_from(value),
            CLAIM_NAMESPACE => claim.namespace.clone_from(value),
            PERSISTENT_VOLUME_NAME => {}
            unknown => {
                return Err(Status::invalid_argument(format!(
                    "unknown StorageClass parameter {unknown:?}: this driver has no parameters"
                )));
            }
        }
    }
    Ok(claim)
}

/// The answer to a request without a field that CSI requires.
pub fn missing(field: &str) -> Status {
    Status::invalid_argument(format!("the {field} is missing"))
}

pub fn check_capabilities(capabilities: &[VolumeCapability]) -> Result<(), Status> {
    if capabilities.is_empty() {
        return Err(missing("volume capability"));
    }
    capabilities.iter().try_for_each(check_capability)
}

pub fn check_capability(capability: &VolumeCapability) -> Result<(), Status> {
    match &capability.access_type {
        Some(AccessType::Mount(mount)) => check_file_system(&mount.fs_type)?,
        Some(AccessType::Block(_)) => {
            return Err(Status::invalid_argument(
                "raw block volumes are not supported: use volumeMode Filesystem",
            ));
        }
        None => return Err(missing("access type")),
    }
    let mode = capability
        .access_mode
        .map_or(Mode::Unknown, |access_mode| access_mode.mode());
    match mode {
        Mode::SingleNodeWriter | Mode::SingleNodeSingleWriter | Mode::SingleNodeMultiWriter => {
            Ok(())
        }
        Mode::SingleNodeReaderOnly
        | Mode::MultiNodeReaderOnly
        | Mode::MultiNodeSingleWriter
        | Mode::MultiNodeMultiWriter => Err(Status::invalid_argument(format!(
            "access mode {} is not supported: use ReadWriteOncePod or ReadWriteOnce",
            mode.as_str_name()
        ))),
        Mode::Unknown => Err(Status::invalid_argument(
            "the access mode is missing or unknown",
        )),
    }
}

fn check_file_system(fs_type: &str) -> Result<(), Status> {
    match fs_type {
        "" | "ext4" => Ok(()),
        other => Err(Status::invalid_argument(format!(
            "file system {other:?} is not supported: use ext4"
        ))),
    }
}

/// The size of the volume that fulfils the request: at least the required bytes, rounded up as the agent does.
pub fn size_to_request(range: &CapacityRange) -> Result<u64, Status> {
    let (Ok(required), Ok(_limit)) = (
        u64::try_from(range.required_bytes),
        u64::try_from(range.limit_bytes),
    ) else {
        return Err(Status::invalid_argument("a size cannot be negative"));
    };
    let size = rounded_size(required)
        .ok_or_else(|| Status::out_of_range(format!("a volume cannot have {required} bytes")))?;
    capacity(size, range)?;
    Ok(size)
}

/// The size as CSI reports it, if it fulfils the request.
pub fn capacity(size_bytes: u64, range: &CapacityRange) -> Result<i64, Status> {
    let CapacityRange {
        required_bytes,
        limit_bytes,
    } = *range;
    i64::try_from(size_bytes)
        .ok()
        .filter(|size| *size >= required_bytes && (limit_bytes == 0 || *size <= limit_bytes))
        .ok_or_else(|| {
            Status::out_of_range(format!(
                "the volume would have {size_bytes} bytes, which does not fit the request \
                 (required: {required_bytes}, limit: {limit_bytes}; 0 means none)"
            ))
        })
}
