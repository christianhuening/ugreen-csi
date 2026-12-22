//! A Kubernetes CSI driver that serves block volumes from a UGREEN NAS over NVMe/TCP.

pub mod agent;
pub mod names;
pub mod nft;
pub mod process;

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
