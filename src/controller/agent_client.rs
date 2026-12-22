//! The connection to the agent on the NAS.

use std::error::Error;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use thiserror::Error;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};
use tonic::{Response, Status};

use crate::names::{AGENT_TLS_NAME, VolumeId};
use crate::proto::agent::agent_client::AgentClient as GeneratedClient;
use crate::proto::agent::{
    AttachRequest, Attachment, CreateVolumeRequest, DeleteVolumeRequest, DetachRequest,
    ExpandVolumeRequest, ListVolumesRequest, Volume,
};

/// The sidecars wait for 120 seconds. We give up a little earlier, so that they get an answer.
pub const CALL_LIMIT: Duration = Duration::from_secs(110);

/// How long to wait for the NAS to accept a connection, and again for the TLS handshake.
const CONNECT_LIMIT: Duration = Duration::from_secs(10);

/// A NAS that was switched off does not close its connections. We ask this often whether it is still there,
/// and wait this long for the answer. Without that, calls would go into the dead connection for minutes.
const KEEP_ALIVE: Duration = Duration::from_secs(10);

/// Calls the agent. Connects with the first call and again whenever the connection is lost.
#[derive(Clone)]
pub struct AgentClient {
    client: GeneratedClient<Channel>,
    call_limit: Duration,
}

/// None of these messages contains a certificate or a key.
#[derive(Debug, Error)]
pub enum AgentConfigError {
    #[error("cannot read {}: {source}", file.display())]
    Read { file: PathBuf, source: io::Error },
    #[error("{} must contain an IP address and a port, such as 192.0.2.10:7420, not {content:?}", file.display())]
    Address { file: PathBuf, content: String },
    #[error("cannot use the certificates in {}: {reason}", directory.display())]
    Certificates { directory: PathBuf, reason: String },
}

impl AgentClient {
    /// Reads the files that `agent init` wrote: `address`, `ca.crt`, `tls.crt` and `tls.key`.
    ///
    /// Must be called inside a Tokio runtime. Does not wait for the NAS.
    pub fn from_directory(directory: &Path) -> Result<Self, AgentConfigError> {
        let unusable = |error: tonic::transport::Error| AgentConfigError::Certificates {
            directory: directory.to_path_buf(),
            reason: explain(&error),
        };
        let address = read_address(&directory.join("address"))?;
        let authority = read(&directory.join("ca.crt"))?;
        let certificate = read(&directory.join("tls.crt"))?;
        let key = read(&directory.join("tls.key"))?;

        let tls = ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(authority))
            .identity(Identity::from_pem(certificate, key))
            .domain_name(AGENT_TLS_NAME)
            .timeout(CONNECT_LIMIT);
        let channel = Endpoint::from_shared(format!("https://{address}"))
            .and_then(|endpoint| endpoint.tls_config(tls))
            .map_err(unusable)?
            .connect_timeout(CONNECT_LIMIT)
            .http2_keep_alive_interval(KEEP_ALIVE)
            .keep_alive_timeout(KEEP_ALIVE)
            .keep_alive_while_idle(true)
            .connect_lazy();
        tracing::info!(%address, "using the agent");
        Ok(Self::new(channel, CALL_LIMIT))
    }

    pub fn new(channel: Channel, call_limit: Duration) -> Self {
        Self {
            client: GeneratedClient::new(channel),
            call_limit,
        }
    }

    pub async fn create_volume(&self, request: CreateVolumeRequest) -> Result<Volume, Status> {
        self.answer(self.client.clone().create_volume(request))
            .await
    }

    pub async fn delete_volume(&self, volume: VolumeId) -> Result<(), Status> {
        let request = DeleteVolumeRequest {
            volume_id: volume.to_string(),
        };
        self.answer(self.client.clone().delete_volume(request))
            .await
            .map(drop)
    }

    pub async fn expand_volume(&self, volume: VolumeId, size_bytes: u64) -> Result<Volume, Status> {
        let request = ExpandVolumeRequest {
            volume_id: volume.to_string(),
            size_bytes,
        };
        self.answer(self.client.clone().expand_volume(request))
            .await
    }

    pub async fn list_volumes(&self) -> Result<Vec<Volume>, Status> {
        self.answer(self.client.clone().list_volumes(ListVolumesRequest {}))
            .await
            .map(|response| response.volumes)
    }

    pub async fn attach(&self, volume: VolumeId, node_name: &str) -> Result<Attachment, Status> {
        let request = AttachRequest {
            volume_id: volume.to_string(),
            node_name: node_name.to_string(),
        };
        self.answer(self.client.clone().attach(request)).await
    }

    /// An empty node name means: from whichever node holds the volume.
    pub async fn detach(&self, volume: VolumeId, node_name: &str) -> Result<(), Status> {
        let request = DetachRequest {
            volume_id: volume.to_string(),
            node_name: node_name.to_string(),
        };
        self.answer(self.client.clone().detach(request))
            .await
            .map(drop)
    }

    /// Giving up does not stop the work on the NAS. A repeated call finds out how it ended.
    async fn answer<Answer>(
        &self,
        call: impl Future<Output = Result<Response<Answer>, Status>>,
    ) -> Result<Answer, Status> {
        match tokio::time::timeout(self.call_limit, call).await {
            Ok(Ok(response)) => Ok(response.into_inner()),
            Ok(Err(status)) => Err(for_the_sidecars(&status)),
            Err(_elapsed) => Err(Status::deadline_exceeded(format!(
                "the agent on the NAS has not answered within {} seconds",
                self.call_limit.as_secs()
            ))),
        }
    }
}

/// Tells an answer of the agent from a failed connection.
fn for_the_sidecars(status: &Status) -> Status {
    match status.source() {
        // Only what went wrong on this side has a cause. Whether the agent has done the work is then open,
        // and "unavailable" is the code that says so.
        Some(cause) => Status::unavailable(format!(
            "no connection to the agent on the NAS: {}",
            explain(cause)
        )),
        // A new status, because the received one also carries header lines of the agent's answer.
        None => Status::new(status.code(), status.message()),
    }
}

/// An error with everything that caused it.
fn explain(error: &dyn Error) -> String {
    let mut explanation = error.to_string();
    let mut next_cause = error.source();
    while let Some(cause) = next_cause {
        let cause_text = cause.to_string();
        // Some errors only repeat their cause.
        if !explanation.ends_with(&cause_text) {
            explanation = format!("{explanation}: {cause_text}");
        }
        next_cause = cause.source();
    }
    explanation
}

fn read(file: &Path) -> Result<String, AgentConfigError> {
    fs::read_to_string(file).map_err(|source| AgentConfigError::Read {
        file: file.to_path_buf(),
        source,
    })
}

fn read_address(file: &Path) -> Result<SocketAddr, AgentConfigError> {
    let content = read(file)?;
    content
        .trim()
        .parse()
        .map_err(|_reason| AgentConfigError::Address {
            file: file.to_path_buf(),
            content,
        })
}

#[cfg(test)]
mod tests {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
    use tempfile::TempDir;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use tonic::Code;
    use tonic::transport::{Server, ServerTlsConfig};

    use super::*;
    use crate::controller::fake_agent::{ReservedAddress, RunningAgent, client_of};

    /// A certificate authority, as `agent init` creates one.
    struct Authority {
        certificate: String,
        issuer: Issuer<'static, KeyPair>,
    }

    impl Authority {
        fn new() -> Self {
            let mut parameters = CertificateParams::default();
            parameters.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let key = KeyPair::generate().unwrap();
            Self {
                certificate: parameters.self_signed(&key).unwrap().pem(),
                issuer: Issuer::new(parameters, key),
            }
        }

        /// A certificate for the name, and its key.
        fn issue(&self, name: &str) -> (String, String) {
            let key = KeyPair::generate().unwrap();
            let parameters = CertificateParams::new([name.to_string()]).unwrap();
            let certificate = parameters.signed_by(&key, &self.issuer).unwrap();
            (certificate.pem(), key.serialize_pem())
        }

        async fn start_agent(&self, name: &str) -> RunningAgent {
            let (certificate, key) = self.issue(name);
            let tls = ServerTlsConfig::new()
                .identity(Identity::from_pem(certificate, key))
                .client_ca_root(Certificate::from_pem(&self.certificate));
            let server = Server::builder().tls_config(tls).unwrap();
            RunningAgent::start_with(server, "127.0.0.1:0".parse().unwrap()).await
        }

        /// The files of a controller that trusts this authority.
        fn controller_files(&self, address: &str, identity: (String, String)) -> TempDir {
            let directory = tempfile::tempdir().unwrap();
            for (name, content) in [
                ("address", address),
                ("ca.crt", &self.certificate),
                ("tls.crt", &identity.0),
                ("tls.key", &identity.1),
            ] {
                fs::write(directory.path().join(name), content).unwrap();
            }
            directory
        }
    }

    #[tokio::test]
    async fn agent_is_known_by_its_name_and_not_by_its_address() {
        let authority = Authority::new();
        let running = authority.start_agent(AGENT_TLS_NAME).await;
        let files = authority.controller_files(
            // As an editor leaves it.
            &format!("{}\n", running.address),
            authority.issue("controller"),
        );
        let client = AgentClient::from_directory(files.path()).unwrap();
        assert_eq!(client.list_volumes().await.unwrap(), []);
    }

    #[tokio::test]
    async fn stranger_is_not_taken_for_the_agent() {
        let authority = Authority::new();
        let wrong_name = authority.start_agent("another-server").await;
        let wrong_authority = Authority::new().start_agent(AGENT_TLS_NAME).await;
        let without_tls = RunningAgent::start().await;
        for running in [wrong_name, wrong_authority, without_tls] {
            let files = authority
                .controller_files(&running.address.to_string(), authority.issue("controller"));
            let client = AgentClient::from_directory(files.path()).unwrap();
            let status = client.list_volumes().await.unwrap_err();
            assert_eq!(status.code(), Code::Unavailable, "{status}");
        }
    }

    #[tokio::test]
    async fn refused_controller_gets_unavailable() {
        let authority = Authority::new();
        let running = authority.start_agent(AGENT_TLS_NAME).await;
        let files = authority.controller_files(
            &running.address.to_string(),
            Authority::new().issue("controller"),
        );
        let client = AgentClient::from_directory(files.path()).unwrap();
        let status = client.list_volumes().await.unwrap_err();
        assert_eq!(status.code(), Code::Unavailable, "{status}");
    }

    #[tokio::test]
    async fn unusable_configuration_is_explained_without_its_content() {
        let authority = Authority::new();
        let identity = authority.issue("controller");
        let message_with = |name: &str, content: Option<&str>| {
            let files = authority.controller_files("[2001:db8:1::10]:7420", identity.clone());
            let file = files.path().join(name);
            match content {
                Some(content) => fs::write(file, content).unwrap(),
                None => fs::remove_file(file).unwrap(),
            }
            AgentClient::from_directory(files.path())
                .map(drop)
                .map_err(|error| error.to_string())
        };
        // An IPv6 address is fine.
        assert_eq!(
            message_with("address", Some("[2001:db8:1::10]:7420")),
            Ok(())
        );
        for name in ["address", "ca.crt", "tls.crt", "tls.key"] {
            assert!(message_with(name, None).unwrap_err().contains(name));
        }
        for address in ["192.0.2.10", "nas.example.org:7420", ""] {
            let message = message_with("address", Some(address)).unwrap_err();
            assert!(message.contains("IP address and a port"), "{message}");
        }
        let broken_key = identity.1.replace("BEGIN", "START");
        let message = message_with("tls.key", Some(&broken_key)).unwrap_err();
        assert!(message.contains("certificates"), "{message}");
        assert!(!message.contains("START"), "{message}");
    }

    #[tokio::test]
    async fn client_connects_again_by_itself() {
        let nas = ReservedAddress::new();
        let client = client_of(nas.address());
        let status = client.list_volumes().await.unwrap_err();
        assert_eq!(status.code(), Code::Unavailable);
        assert!(status.message().contains("refused"), "{status}");

        let first = RunningAgent::start_with(Server::builder(), nas.address()).await;
        client.list_volumes().await.unwrap();
        first.stop().await;
        let status = client.list_volumes().await.unwrap_err();
        assert_eq!(status.code(), Code::Unavailable, "{status}");

        let _second = RunningAgent::start_with(Server::builder(), nas.address()).await;
        client.list_volumes().await.unwrap();
    }

    /// The agent may have done the work, so the sidecars must not take the call for finished.
    #[tokio::test]
    async fn connection_lost_during_a_call_is_unavailable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = client_of(listener.local_addr().unwrap());
        let agent = async {
            let (mut connection, _address) = listener.accept().await.unwrap();
            let mut received = [0; 24];
            connection.read_exact(&mut received).await.unwrap();
        };
        let (answer, ()) = tokio::join!(client.list_volumes(), agent);
        let status = answer.unwrap_err();
        assert_eq!(status.code(), Code::Unavailable, "{status}");
    }

    #[tokio::test]
    async fn silent_agent_does_not_hold_up_a_call_for_ever() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let endpoint = Endpoint::from_shared(format!("http://{address}")).unwrap();
        let client = AgentClient::new(endpoint.connect_lazy(), Duration::from_millis(50));
        let status = client.list_volumes().await.unwrap_err();
        assert_eq!(status.code(), Code::DeadlineExceeded, "{status}");
    }
}
