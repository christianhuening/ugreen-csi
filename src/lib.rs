//! A Kubernetes CSI driver that serves block volumes from a UGREEN NAS over NVMe/TCP.

pub mod agent;
pub mod call_log;
pub mod controller;
pub mod identity;
pub mod names;
pub mod nft;
pub mod node;
pub mod process;
pub mod publish_context;
mod requirements;
pub mod serve;
pub mod sys;
#[cfg(test)]
mod test_log;
pub mod volume_size;

/// Code generated from the files in `proto/`.
pub mod proto {
    /// The Container Storage Interface, between Kubernetes and the driver.
    pub mod csi {
        tonic::include_proto!("csi.v1");
    }

    /// The interface of the agent on the NAS.
    pub mod agent {
        tonic::include_proto!("ugreencsi.agent.v1");
    }
}
