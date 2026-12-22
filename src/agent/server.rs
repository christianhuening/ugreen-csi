//! The two services of the running agent: `Agent` for the controller, over TLS on the storage address, and
//! `AgentAdmin` for the owner's commands, on a unix socket.
//!
//! Both need the loaded volumes, so nobody can ask for a list before it is complete: until then nobody listens, and
//! the controller takes that for "unavailable". A list with volumes missing would look to Kubernetes as if their
//! nodes were cut off.
//!
//! An operation goes on when its caller has gone. Every answer comes after 60 seconds at the latest, see
//! [`Volumes`]. The controller waits for 110 seconds and the sidecars for 120, so that "not fenced" reaches the user.

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use thiserror::Error;
use tokio::runtime::Handle;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tonic::service::Routes;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};
use tonic::{Request, Response, Status};

use super::connections::Connections;
use super::files::{FreeSpaceMargin, Space};
use super::preflight::{Finding, Level, check_nas};
use super::record::{ClaimReference, VolumeState};
use super::settings::{AgentSettings, SETTINGS_FILE};
use super::setup::{
    AGENT_CERTIFICATE, AGENT_KEY, AUTHORITY_CERTIFICATE, CONTROLLER_CERTIFICATE, TLS_DIRECTORY,
};
use super::target::{Fencer, Target};
use super::volumes::{AgentError, AttachmentView, CreateRequest, VolumeView, Volumes};
use crate::names::{InstanceId, VolumeId};
use crate::proto::agent as proto;
use crate::proto::agent::agent_admin_server::{AgentAdmin, AgentAdminServer};
use crate::proto::agent::agent_server::{Agent, AgentServer};
use crate::proto::agent::attachment::Transport;
use crate::volume_size::rounded_size;

/// For the TLS handshake of a caller.
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(10);

/// How often to ask a silent caller whether it is still there. A node that was switched off never says goodbye.
const KEEP_ALIVE: Duration = Duration::from_secs(30);

/// For everything that `agent status` looks at. A disk of the NAS that does not answer must not hold it up.
const STATUS_LIMIT: Duration = Duration::from_secs(60);

#[derive(Debug, Error)]
pub enum ServerError {
    #[error("cannot read {}: {source}", file.display())]
    Read { file: PathBuf, source: io::Error },
    #[error("{} does not contain a certificate: {source}", file.display())]
    Certificate {
        file: PathBuf,
        source: rustls_pki_types::pem::Error,
    },
    #[error("cannot listen on {address} for the controller: {source}")]
    Listen {
        address: SocketAddr,
        source: io::Error,
    },
    #[error("cannot serve the controller: {0:?}")]
    Serve(#[from] tonic::transport::Error),
}

/// The certificates that `agent init` has created, as far as the running agent needs them.
#[derive(Debug)]
pub(super) struct Certificates {
    tls: ServerTlsConfig,
    /// Not everybody whose certificate comes from the same authority may use the agent, but only the owner of this one.
    controller: CertificateDer<'static>,
}

impl Certificates {
    pub(super) fn load(directory: &Path) -> Result<Self, ServerError> {
        let tls_directory = directory.join(TLS_DIRECTORY);
        let read = |name| {
            let file = tls_directory.join(name);
            fs::read(&file).map_err(|source| ServerError::Read { file, source })
        };
        let controller = CertificateDer::from_pem_slice(&read(CONTROLLER_CERTIFICATE)?);
        Ok(Self {
            tls: ServerTlsConfig::new()
                .identity(Identity::from_pem(
                    read(AGENT_CERTIFICATE)?,
                    read(AGENT_KEY)?,
                ))
                .client_ca_root(Certificate::from_pem(read(AUTHORITY_CERTIFICATE)?))
                .timeout(HANDSHAKE_LIMIT),
            controller: controller.map_err(|source| ServerError::Certificate {
                file: tls_directory.join(CONTROLLER_CERTIFICATE),
                source,
            })?,
        })
    }

    /// The certificate is the first one that the caller has sent. TLS has made sure that the caller has its key.
    fn is_controller(controller: &CertificateDer<'_>, request: &Request<()>) -> bool {
        request
            .peer_certs()
            .is_some_and(|certificates| certificates.first() == Some(controller))
    }
}

/// Listens for the controller on one address only: the firewall protects no other.
pub(super) fn listen(address: SocketAddr) -> Result<TcpIncoming, ServerError> {
    let incoming =
        TcpIncoming::bind(address).map_err(|source| ServerError::Listen { address, source })?;
    Ok(incoming.with_nodelay(Some(true)))
}

pub(super) async fn serve_controller<T: Target, F: Fencer>(
    incoming: TcpIncoming,
    certificates: Certificates,
    service: AgentService<T, F>,
) -> Result<(), ServerError> {
    let Certificates { tls, controller } = certificates;
    let only_the_controller = move |request: Request<()>| {
        if Certificates::is_controller(&controller, &request) {
            return Ok(request);
        }
        tracing::warn!(caller = ?request.remote_addr(), "refused a call with another certificate");
        Err(Status::unauthenticated(
            "this is not the certificate that `agent init` has created for the controller",
        ))
    };
    Server::builder()
        .tls_config(tls)?
        .http2_keepalive_interval(Some(KEEP_ALIVE))
        .add_service(InterceptedService::new(
            AgentServer::new(service),
            only_the_controller,
        ))
        .serve_with_incoming(Connections::new(incoming))
        .await?;
    Ok(())
}

/// What the controller can ask for.
pub(super) struct AgentService<T, F> {
    pub(super) volumes: Arc<Volumes<T, F>>,
    pub(super) instance: InstanceId,
    /// Where the nodes reach their volumes.
    pub(super) storage: SocketAddr,
}

#[tonic::async_trait]
impl<T: Target, F: Fencer> Agent for AgentService<T, F> {
    async fn get_info(
        &self,
        _request: Request<proto::GetInfoRequest>,
    ) -> Result<Response<proto::GetInfoResponse>, Status> {
        Ok(Response::new(proto::GetInfoResponse {
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            instance_id: self.instance.to_string(),
        }))
    }

    async fn create_volume(
        &self,
        request: Request<proto::CreateVolumeRequest>,
    ) -> Result<Response<proto::Volume>, Status> {
        let request = create_request(request.into_inner())?;
        let created = self.volumes.create(request).await.map_err(refusal)?;
        tracing::info!("volume {}: created or found", created.id);
        Ok(Response::new(volume_message(created)))
    }

    async fn delete_volume(
        &self,
        request: Request<proto::DeleteVolumeRequest>,
    ) -> Result<Response<proto::DeleteVolumeResponse>, Status> {
        delete(&self.volumes, &request.into_inner()).await
    }

    async fn expand_volume(
        &self,
        request: Request<proto::ExpandVolumeRequest>,
    ) -> Result<Response<proto::Volume>, Status> {
        let request = request.into_inner();
        let id = volume_id(&request.volume_id)?;
        check_size(request.size_bytes)?;
        let expanded = self.volumes.expand(id, request.size_bytes).await;
        let expanded = expanded.map_err(refusal)?;
        tracing::info!("volume {id}: large enough for {} bytes", request.size_bytes);
        Ok(Response::new(volume_message(expanded)))
    }

    async fn list_volumes(
        &self,
        _request: Request<proto::ListVolumesRequest>,
    ) -> Result<Response<proto::ListVolumesResponse>, Status> {
        list(&self.volumes).await
    }

    async fn attach(
        &self,
        request: Request<proto::AttachRequest>,
    ) -> Result<Response<proto::Attachment>, Status> {
        let request = request.into_inner();
        let id = volume_id(&request.volume_id)?;
        let node = &request.node_name;
        check_node_name(node)?;
        let attachment = self.volumes.attach(id, node).await.map_err(refusal)?;
        tracing::info!("volume {id}: attached to {node}");
        Ok(Response::new(attachment_message(attachment, self.storage)))
    }

    async fn detach(
        &self,
        request: Request<proto::DetachRequest>,
    ) -> Result<Response<proto::DetachResponse>, Status> {
        let request = request.into_inner();
        let id = volume_id(&request.volume_id)?;
        let node = Some(request.node_name).filter(|node| !node.is_empty());
        // A success would say that the node is cut off, although only its name was wrong.
        node.as_deref().map(check_node_name).transpose()?;
        detach(&self.volumes, id, node.as_deref()).await?;
        Ok(Response::new(proto::DetachResponse {}))
    }
}

/// What the owner can ask for with the commands in `admin.rs`.
pub(super) struct AdminService<T, F> {
    volumes: Arc<Volumes<T, F>>,
    instance: InstanceId,
    settings: AgentSettings,
    /// Held while somebody looks at the NAS, until that has really ended.
    looking: Arc<Mutex<()>>,
}

impl<T: Target, F: Fencer> AdminService<T, F> {
    pub(super) fn new(
        volumes: Arc<Volumes<T, F>>,
        instance: InstanceId,
        settings: AgentSettings,
    ) -> Self {
        Self {
            volumes,
            instance,
            settings,
            looking: Arc::default(),
        }
    }

    pub(super) fn into_routes(self) -> Routes {
        Routes::new(AgentAdminServer::new(self))
    }

    /// Repeats the start checks and looks at the port and the space. Returns `None` if that takes too long.
    async fn look_at_nas(&self) -> Option<(Vec<Finding>, Option<Space>)> {
        let deadline = Instant::now() + STATUS_LIMIT;
        // One at a time, because each of them keeps a thread for as long as a disk hangs.
        let looking = tokio::time::timeout_at(deadline, self.looking.clone().lock_owned())
            .await
            .ok()?;
        let settings = self.settings.clone();
        let volumes = self.volumes.clone();
        let runtime = Handle::current();
        let looked = tokio::task::spawn_blocking(move || {
            let _looking = looking;
            let mut findings = runtime.block_on(check_nas(&settings));
            findings.push(check_settings(&settings));
            findings.push(check_port(&settings, volumes.target()));
            let space = volumes.space();
            findings.push(judge_space(&space));
            (findings, space.ok())
        });
        tokio::time::timeout_at(deadline, looked).await.ok()?.ok()
    }
}

#[tonic::async_trait]
impl<T: Target, F: Fencer> AgentAdmin for AdminService<T, F> {
    async fn get_status(
        &self,
        _request: Request<proto::GetStatusRequest>,
    ) -> Result<Response<proto::GetStatusResponse>, Status> {
        // Side by side, because each of them may take up to the limit.
        let (nas, spare) = tokio::join!(self.look_at_nas(), self.volumes.check_spare());
        let (mut findings, space) = nas.unwrap_or_else(|| {
            let problem =
                "the checks have not finished in time. Probably a disk of the NAS does not answer";
            (vec![Finding::fail("NAS", problem)], None)
        });
        findings.push(judge_spare(spare));
        Ok(Response::new(proto::GetStatusResponse {
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            instance_id: self.instance.to_string(),
            checks: findings.into_iter().map(check_message).collect(),
            total_bytes: space.map_or(0, |space| space.total_bytes),
            free_bytes: space.map_or(0, |space| space.free_bytes),
        }))
    }

    async fn list_volumes(
        &self,
        _request: Request<proto::ListVolumesRequest>,
    ) -> Result<Response<proto::ListVolumesResponse>, Status> {
        list(&self.volumes).await
    }

    async fn detach_volume(
        &self,
        request: Request<proto::DetachVolumeRequest>,
    ) -> Result<Response<proto::DetachVolumeResponse>, Status> {
        let id = volume_id(&request.into_inner().volume_id)?;
        detach(&self.volumes, id, None).await?;
        Ok(Response::new(proto::DetachVolumeResponse {}))
    }

    async fn delete_volume(
        &self,
        request: Request<proto::DeleteVolumeRequest>,
    ) -> Result<Response<proto::DeleteVolumeResponse>, Status> {
        delete(&self.volumes, &request.into_inner()).await
    }

    async fn accept_write_loss(
        &self,
        request: Request<proto::AcceptWriteLossRequest>,
    ) -> Result<Response<proto::AcceptWriteLossResponse>, Status> {
        let id = volume_id(&request.into_inner().volume_id)?;
        let accepted = self.volumes.accept_write_loss(id).await;
        accepted.map_err(refusal)?;
        tracing::warn!("volume {id}: the owner has accepted that writes may be lost");
        Ok(Response::new(proto::AcceptWriteLossResponse {}))
    }
}

async fn list<T: Target, F: Fencer>(
    volumes: &Arc<Volumes<T, F>>,
) -> Result<Response<proto::ListVolumesResponse>, Status> {
    let views = volumes.list().await.map_err(refusal)?;
    Ok(Response::new(proto::ListVolumesResponse {
        volumes: views.into_iter().map(volume_message).collect(),
    }))
}

async fn delete<T: Target, F: Fencer>(
    volumes: &Arc<Volumes<T, F>>,
    request: &proto::DeleteVolumeRequest,
) -> Result<Response<proto::DeleteVolumeResponse>, Status> {
    let id = volume_id(&request.volume_id)?;
    volumes.delete(id).await.map_err(refusal)?;
    tracing::info!("volume {id}: deleted");
    Ok(Response::new(proto::DeleteVolumeResponse {}))
}

/// Without a node, whichever node holds the volume loses it.
async fn detach<T: Target, F: Fencer>(
    volumes: &Arc<Volumes<T, F>>,
    id: VolumeId,
    node: Option<&str>,
) -> Result<(), Status> {
    volumes.detach(id, node).await.map_err(refusal)?;
    tracing::info!(
        "volume {id}: not attached to {}",
        node.unwrap_or("any node")
    );
    Ok(())
}

/// The code tells the sidecars what to do next, see `controller/service.rs`. The message is for people.
fn refusal(error: AgentError) -> Status {
    let message = error.to_string();
    match error {
        AgentError::NotFound => Status::not_found(message),
        AgentError::AlreadyExists => Status::already_exists(message),
        AgentError::AttachedElsewhere { .. }
        | AgentError::InUse { .. }
        | AgentError::WriteBackFailed(_)
        | AgentError::NotLocked(_) => Status::failed_precondition(message),
        AgentError::Busy => Status::aborted(message),
        AgentError::NoSpace { .. } | AgentError::NoSpaceForRecord(_) => {
            Status::resource_exhausted(message)
        }
        AgentError::Obstacle(_) => Status::unavailable(message),
        AgentError::NotFenced => Status::deadline_exceeded(message),
        AgentError::BackingFile(_)
        | AgentError::DamagedRecord(_)
        | AgentError::ForeignInstance(_)
        | AgentError::Internal(_) => Status::internal(message),
    }
}

/// Not "not found" for a text that is no ID: Kubernetes would take that for a finished deletion.
fn volume_id(text: &str) -> Result<VolumeId, Status> {
    text.parse()
        .map_err(|error| Status::invalid_argument(format!("volume {error}")))
}

fn create_request(request: proto::CreateVolumeRequest) -> Result<CreateRequest, Status> {
    let proto::CreateVolumeRequest {
        name,
        size_bytes,
        claim_namespace,
        claim_name,
    } = request;
    if name.is_empty() {
        return Err(Status::invalid_argument("the name is missing"));
    }
    check_size(size_bytes)?;
    let claim_is_known = !claim_namespace.is_empty() && !claim_name.is_empty();
    Ok(CreateRequest {
        csi_name: name,
        size_bytes,
        claim: claim_is_known.then_some(ClaimReference {
            namespace: claim_namespace,
            name: claim_name,
        }),
    })
}

fn check_size(size_bytes: u64) -> Result<(), Status> {
    match rounded_size(size_bytes) {
        Some(_) => Ok(()),
        None => Err(Status::invalid_argument(format!(
            "{size_bytes} bytes is not a possible volume size"
        ))),
    }
}

/// Accepts what Kubernetes accepts as the name of a node: a DNS name in lower case.
fn check_node_name(name: &str) -> Result<(), Status> {
    let is_label = |label: &str| {
        let is_allowed = |character: char| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        };
        !label.is_empty()
            && label.chars().all(is_allowed)
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    if name.len() <= 253 && name.split('.').all(is_label) {
        return Ok(());
    }
    Err(Status::invalid_argument(format!(
        "{name:?} is not the name of a Kubernetes node"
    )))
}

fn attachment_message(attachment: AttachmentView, storage: SocketAddr) -> proto::Attachment {
    let AttachmentView { export, host } = attachment;
    proto::Attachment {
        generation: export.generation.0,
        transport: Some(Transport::NvmeTcp(proto::NvmeTcp {
            address: storage.ip().to_string(),
            port: storage.port().into(),
            subsystem_nqn: export.to_string(),
            volume_uuid: export.volume.to_string(),
            host_nqn: host.nqn,
            host_id: host.id.to_string(),
        })),
    }
}

fn volume_message(view: VolumeView) -> proto::Volume {
    let common = proto::Volume {
        volume_id: view.id.to_string(),
        attached_node: view.attached_node().unwrap_or_default().to_string(),
        reported_node: view.reported_node().unwrap_or_default().to_string(),
        write_back_failed: view.write_back_failed,
        ..proto::Volume::default()
    };
    let record = match view.record {
        Ok(record) => record,
        Err(error) => return proto::Volume { error, ..common },
    };
    let state = match record.state {
        VolumeState::Detached => proto::VolumeState::Detached,
        VolumeState::Attaching(_) => proto::VolumeState::Attaching,
        VolumeState::Attached { .. } => proto::VolumeState::Attached,
        VolumeState::Detaching(_) => proto::VolumeState::Detaching,
        VolumeState::Deleting => proto::VolumeState::Deleting,
    };
    let (claim_namespace, claim_name) = record
        .claim
        .map(|claim| (claim.namespace, claim.name))
        .unwrap_or_default();
    proto::Volume {
        name: record.csi_name,
        size_bytes: record.size_bytes,
        claim_namespace,
        claim_name,
        // Only shown to the owner, so an unreadable time is no reason to hide the volume.
        created_at: record.created_at.parse().ok(),
        state: state.into(),
        interrupted_node: record.interrupted.map_or(String::new(), |note| note.node),
        ..common
    }
}

fn check_message(finding: Finding) -> proto::Check {
    proto::Check {
        name: finding.name.to_string(),
        passed: finding.level != Level::Fail,
        message: finding.message,
        warning: finding.level == Level::Warn,
    }
}

/// All other checks look at the settings in use, which the agent has read when it started.
fn check_settings(in_use: &AgentSettings) -> Finding {
    const NAME: &str = "settings";
    match AgentSettings::load(&in_use.directory) {
        Ok(found) if found == *in_use => {
            Finding::pass(NAME, format!("the agent uses what is in {SETTINGS_FILE}"))
        }
        Ok(_) => Finding::warn(
            NAME,
            format!(
                "{SETTINGS_FILE} has changed since the agent started, and the agent still uses the old settings. \
                 Restart its container"
            ),
        ),
        Err(error) => Finding::warn(
            NAME,
            format!(
                "the agent still uses the settings from its start, but it could not start again: {error}"
            ),
        ),
    }
}

fn check_port(settings: &AgentSettings, target: &impl Target) -> Finding {
    const NAME: &str = "storage port";
    let storage = SocketAddr::new(settings.storage_address, settings.nvme_port);
    match target.port_is_open() {
        Ok(true) => Finding::pass(NAME, format!("open at {storage}")),
        Ok(false) => Finding::fail(
            NAME,
            format!(
                "{storage} is closed, so no node reaches its volumes. The agent opens it again when it finds that"
            ),
        ),
        Err(error) => Finding::fail(NAME, error.to_string()),
    }
}

fn judge_space(space: &Result<Space, AgentError>) -> Finding {
    const NAME: &str = "free space";
    match space {
        Ok(Space {
            available_bytes: 0, ..
        }) => Finding::warn(
            NAME,
            format!(
                "the NAS volume is too full to create or grow volumes, because {} have to stay free. Existing \
                 volumes have their space reserved",
                FreeSpaceMargin::STANDARD
            ),
        ),
        Ok(Space {
            available_bytes, ..
        }) => Finding::pass(
            NAME,
            format!("volumes can take {} GiB more", available_bytes >> 30),
        ),
        Err(error) => Finding::fail(NAME, error.to_string()),
    }
}

fn judge_spare(spare: Result<(), AgentError>) -> Finding {
    const NAME: &str = "spare file";
    match spare {
        Ok(()) => Finding::pass(
            NAME,
            "volumes can be attached and detached even when the NAS volume is full",
        ),
        // The volumes work without it, as long as the NAS volume is not completely full.
        Err(error) => Finding::warn(
            NAME,
            format!(
                "{error}. Without this file, volumes cannot be attached or detached when the NAS volume is full"
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tempfile::TempDir;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpStream;
    use tokio::sync::watch;
    use tonic::Code;
    use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
    use uuid::Uuid;

    use super::*;
    use crate::agent::connections::MOST_CONNECTIONS;
    use crate::agent::files::{VolumeFiles, store_error, write_file};
    use crate::agent::settings::parse_client;
    use crate::agent::setup::{Authority, Identity as NewIdentity, init, tests::secret_fields};
    use crate::agent::target::{ExportStatus, FakeFencer, FakeTarget, WriteBackFailure};
    use crate::agent::volumes::VolumesSettings;
    use crate::controller::agent_client::AgentClient as ControllerClient;
    use crate::names::{AGENT_TLS_NAME, host_identity};
    use crate::proto::agent::agent_client::AgentClient;
    use crate::test_log;

    const MEBIBYTE: u64 = 1 << 20;

    type FakeVolumes = Arc<Volumes<FakeTarget, FakeFencer>>;

    /// An agent with a kernel and disks in memory. Only the network and the files are real.
    struct TestAgent {
        directory: TempDir,
        target: FakeTarget,
        fencer: FakeFencer,
        volumes: FakeVolumes,
        instance: InstanceId,
        obstacle: watch::Sender<Option<String>>,
        boot_id: Uuid,
    }

    impl TestAgent {
        async fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let target = FakeTarget::default();
            target.open_port().unwrap();
            let fencer = FakeFencer::new(target.clone());
            let clients = ["192.0.2.11/32".parse().unwrap()];
            init(directory.path(), "192.0.2.10".parse().unwrap(), &clients).unwrap();
            let boot_id = Uuid::new_v4();
            let obstacle = watch::Sender::new(None);
            let (volumes, instance) =
                Self::start(&directory, &target, &fencer, boot_id, &obstacle).await;
            Self {
                directory,
                target,
                fencer,
                volumes,
                instance,
                obstacle,
                boot_id,
            }
        }

        async fn start(
            directory: &TempDir,
            target: &FakeTarget,
            fencer: &FakeFencer,
            boot_id: Uuid,
            obstacle: &watch::Sender<Option<String>>,
        ) -> (FakeVolumes, InstanceId) {
            test_log::start();
            let (mut files, instance) = VolumeFiles::open(directory.path()).unwrap();
            files.margin = FreeSpaceMargin {
                percent: 0,
                bytes: 0,
            };
            let settings = VolumesSettings::new(
                files,
                instance,
                target.clone(),
                fencer.clone(),
                boot_id,
                obstacle.subscribe(),
            );
            (Volumes::start(settings).await.unwrap(), instance)
        }

        /// A new agent on the same NAS.
        async fn restart(&mut self) {
            let started = Self::start(
                &self.directory,
                &self.target,
                &self.fencer,
                self.boot_id,
                &self.obstacle,
            );
            (self.volumes, _) = started.await;
        }

        /// The kernel forgets every export, then a new agent starts.
        async fn restart_nas(&mut self) {
            self.target.reboot();
            self.target.open_port().unwrap();
            self.boot_id = Uuid::new_v4();
            self.restart().await;
        }

        fn service(&self) -> AgentService<FakeTarget, FakeFencer> {
            AgentService {
                volumes: self.volumes.clone(),
                instance: self.instance,
                storage: "192.0.2.10:4420".parse().unwrap(),
            }
        }

        fn admin(&self) -> AdminService<FakeTarget, FakeFencer> {
            let settings = AgentSettings::load(self.directory.path()).unwrap();
            AdminService::new(self.volumes.clone(), self.instance, settings)
        }

        async fn created(&self, name: &str) -> proto::Volume {
            let request = Request::new(proto::CreateVolumeRequest {
                name: name.to_string(),
                size_bytes: 16 * MEBIBYTE,
                claim_namespace: "databases".to_string(),
                claim_name: "postgres".to_string(),
            });
            let created = self.service().create_volume(request).await;
            created.unwrap().into_inner()
        }

        async fn attach(&self, volume_id: &str, node: &str) -> Result<proto::Attachment, Status> {
            let request = Request::new(proto::AttachRequest {
                volume_id: volume_id.to_string(),
                node_name: node.to_string(),
            });
            self.service()
                .attach(request)
                .await
                .map(Response::into_inner)
        }

        async fn detach(&self, volume_id: &str, node: &str) -> Result<(), Status> {
            let request = Request::new(proto::DetachRequest {
                volume_id: volume_id.to_string(),
                node_name: node.to_string(),
            });
            self.service().detach(request).await.map(drop)
        }

        async fn delete(&self, volume_id: &str) -> Result<(), Status> {
            let request = Request::new(proto::DeleteVolumeRequest {
                volume_id: volume_id.to_string(),
            });
            self.service().delete_volume(request).await.map(drop)
        }

        async fn expand(&self, volume_id: &str, size_bytes: u64) -> Result<proto::Volume, Status> {
            let request = Request::new(proto::ExpandVolumeRequest {
                volume_id: volume_id.to_string(),
                size_bytes,
            });
            self.service()
                .expand_volume(request)
                .await
                .map(Response::into_inner)
        }

        async fn listed(&self) -> Vec<proto::Volume> {
            let listed = self
                .service()
                .list_volumes(Request::new(proto::ListVolumesRequest {}))
                .await;
            listed.unwrap().into_inner().volumes
        }

        fn write_tls_files(&self, authority: &Authority, controller: &NewIdentity) {
            let agent = authority.issue_for_agent().unwrap();
            let directory = self.directory.path().join(TLS_DIRECTORY);
            for (name, content) in [
                (AUTHORITY_CERTIFICATE, &authority.identity.certificate),
                (AGENT_CERTIFICATE, &agent.certificate),
                (AGENT_KEY, &agent.key),
                (CONTROLLER_CERTIFICATE, &controller.certificate),
            ] {
                write_file(&directory, name, content.as_bytes()).unwrap();
            }
        }

        /// Serves the controller on an address of this machine as long as `calls` runs.
        async fn serve<Calls: Future<Output = ()>>(&self, calls: impl FnOnce(SocketAddr) -> Calls) {
            let incoming = listen("127.0.0.1:0".parse().unwrap()).unwrap();
            let address = incoming.local_addr().unwrap();
            let certificates = Certificates::load(self.directory.path()).unwrap();
            tokio::select! {
                served = serve_controller(incoming, certificates, self.service()) => {
                    panic!("the agent has stopped: {served:?}");
                }
                () = calls(address) => {}
            }
        }
    }

    /// Asks the agent who it is, as somebody with this identity.
    async fn get_info(
        address: SocketAddr,
        authority: &Authority,
        identity: Option<&NewIdentity>,
    ) -> Result<proto::GetInfoResponse, Status> {
        ask(channel(address, authority, identity)).await
    }

    /// Connects with the first call.
    fn channel(
        address: SocketAddr,
        authority: &Authority,
        identity: Option<&NewIdentity>,
    ) -> Channel {
        let mut tls = ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(&authority.identity.certificate))
            .domain_name(AGENT_TLS_NAME);
        if let Some(identity) = identity {
            tls = tls.identity(Identity::from_pem(&identity.certificate, &identity.key));
        }
        let endpoint = Endpoint::from_shared(format!("https://{address}")).unwrap();
        endpoint.tls_config(tls).unwrap().connect_lazy()
    }

    async fn ask(channel: Channel) -> Result<proto::GetInfoResponse, Status> {
        let mut client = AgentClient::new(channel);
        let answer = client.get_info(proto::GetInfoRequest {}).await;
        answer.map(Response::into_inner)
    }

    #[tokio::test]
    async fn only_the_certificate_of_the_controller_is_accepted() {
        let agent = TestAgent::new().await;
        let authority = Authority::create().unwrap();
        let controller = authority.issue_for_controller().unwrap();
        agent.write_tls_files(&authority, &controller);
        agent
            .serve(async |address| {
                let info = get_info(address, &authority, Some(&controller)).await;
                let info = info.unwrap();
                assert_eq!(info.agent_version, env!("CARGO_PKG_VERSION"));
                assert_eq!(info.instance_id, agent.instance.to_string());

                // Same authority, same name, same kind of certificate.
                let sibling = authority.issue_for_controller().unwrap();
                let refused = get_info(address, &authority, Some(&sibling)).await;
                assert_eq!(refused.unwrap_err().code(), Code::Unauthenticated);

                // The TLS handshake fails before anybody reads their request.
                let stranger = Authority::create().unwrap();
                let stranger = stranger.issue_for_controller().unwrap();
                for identity in [Some(&stranger), None] {
                    let refused = get_info(address, &authority, identity).await.unwrap_err();
                    assert_eq!(refused.message(), "transport error");
                }
                let plain = Endpoint::from_shared(format!("http://{address}")).unwrap();
                ask(plain.connect_lazy()).await.unwrap_err();
            })
            .await;
    }

    /// Somebody who connects and says nothing must not keep the controller out.
    #[tokio::test]
    async fn silent_caller_does_not_hold_up_the_controller() {
        let agent = TestAgent::new().await;
        let authority = Authority::create().unwrap();
        let controller = authority.issue_for_controller().unwrap();
        agent.write_tls_files(&authority, &controller);
        agent
            .serve(async |address| {
                let _silent = TcpStream::connect(address).await.unwrap();
                get_info(address, &authority, Some(&controller))
                    .await
                    .unwrap();
            })
            .await;
    }

    /// Every connection costs the agent a file descriptor. Without a free one it could neither store a record nor start
    /// a fence worker.
    #[tokio::test]
    async fn crowd_of_silent_callers_is_limited_and_does_not_keep_the_controller_out() {
        let agent = TestAgent::new().await;
        let authority = Authority::create().unwrap();
        let controller = authority.issue_for_controller().unwrap();
        agent.write_tls_files(&authority, &controller);
        let volume = agent.created("pvc-1").await.volume_id;
        agent.attach(&volume, "node-1").await.unwrap();
        agent
            .serve(async |address| {
                let connected_before = channel(address, &authority, Some(&controller));
                ask(connected_before.clone()).await.unwrap();

                let mut silent_callers = Vec::new();
                for _ in 0..2 * MOST_CONNECTIONS {
                    silent_callers.push(TcpStream::connect(address).await.unwrap());
                }
                // Long before the time for their handshake is over, the first ones are gone.
                let deadline = Instant::now() + HANDSHAKE_LIMIT / 2;
                for caller in &mut silent_callers[..MOST_CONNECTIONS] {
                    let read = tokio::time::timeout_at(deadline, caller.read_u8()).await;
                    read.expect("the connection is still open").unwrap_err();
                }

                for channel in [
                    connected_before,
                    channel(address, &authority, Some(&controller)),
                ] {
                    ask(channel.clone()).await.unwrap();
                    let request = proto::DetachRequest {
                        volume_id: volume.clone(),
                        node_name: "node-1".to_string(),
                    };
                    AgentClient::new(channel).detach(request).await.unwrap();
                }
            })
            .await;
        assert_eq!(agent.target.exports(), []);
    }

    /// The whole way: `agent init`, the Secret, the driver's own controller.
    #[tokio::test]
    async fn controller_can_use_the_agent_with_the_secret_of_init() {
        let agent = TestAgent::new().await;
        let secret = fs::read_to_string(agent.directory.path().join("kubernetes-secret.yaml"));
        let fields: BTreeMap<String, String> = secret_fields(&secret.unwrap());
        assert_eq!(fields["address"], "192.0.2.10:7420");
        let mounted_secret = tempfile::tempdir().unwrap();
        for (name, content) in &fields {
            fs::write(mounted_secret.path().join(name), content).unwrap();
        }
        agent
            .serve(async |address| {
                fs::write(mounted_secret.path().join("address"), address.to_string()).unwrap();
                let controller = ControllerClient::from_directory(mounted_secret.path()).unwrap();
                assert_eq!(controller.list_volumes().await.unwrap(), []);
            })
            .await;
    }

    #[test]
    fn unusable_certificate_files_are_named() {
        let directory = tempfile::tempdir().unwrap();
        let clients = ["192.0.2.11/32".parse().unwrap()];
        init(directory.path(), "192.0.2.10".parse().unwrap(), &clients).unwrap();
        Certificates::load(directory.path()).unwrap();
        let controller = directory.path().join("tls/controller.crt");
        fs::write(&controller, "nothing").unwrap();
        let error = Certificates::load(directory.path()).unwrap_err();
        assert!(matches!(error, ServerError::Certificate { .. }), "{error}");
        fs::remove_file(&controller).unwrap();
        let error = Certificates::load(directory.path()).unwrap_err();
        assert!(error.to_string().contains("tls/controller.crt"), "{error}");
    }

    #[test]
    fn every_error_has_the_code_that_the_sidecars_need() {
        let node = || "node-1".to_string();
        let id = VolumeId(Uuid::from_u128(1));
        for (error, code) in [
            (
                AgentError::AttachedElsewhere { node: node() },
                Code::FailedPrecondition,
            ),
            (AgentError::InUse { node: node() }, Code::FailedPrecondition),
            (AgentError::WriteBackFailed(id), Code::FailedPrecondition),
            (AgentError::Busy, Code::Aborted),
            (
                AgentError::NoSpace { available: 0 },
                Code::ResourceExhausted,
            ),
            (
                AgentError::NoSpaceForRecord(String::new()),
                Code::ResourceExhausted,
            ),
            (AgentError::NotLocked(id), Code::FailedPrecondition),
            (AgentError::Obstacle(String::new()), Code::Unavailable),
            (AgentError::NotFenced, Code::DeadlineExceeded),
            (AgentError::AlreadyExists, Code::AlreadyExists),
            (AgentError::NotFound, Code::NotFound),
            (AgentError::BackingFile(String::new()), Code::Internal),
            (AgentError::DamagedRecord(String::new()), Code::Internal),
            (
                AgentError::ForeignInstance(InstanceId(Uuid::from_u128(2))),
                Code::Internal,
            ),
            (AgentError::Internal(String::new()), Code::Internal),
        ] {
            let status = refusal(error.clone());
            assert_eq!(status.code(), code, "{error}");
            assert_eq!(status.message(), error.to_string());
        }
    }

    /// Whoever reads them has only this text.
    #[test]
    fn errors_name_the_remedy() {
        let full = io::ErrorKind::StorageFull.into();
        let no_space_for_record = store_error(Path::new("/volume1/x"))(full);
        for (error, expected) in [
            (
                AgentError::from(no_space_for_record),
                "cannot store the record in /volume1/x: the NAS volume is completely full. Free some space on it",
            ),
            (
                AgentError::NoSpace { available: 0 },
                "the NAS volume is too full: volumes can take only 0 more bytes, because 5 percent of it or 50 GiB, \
                 whichever is larger, have to stay free",
            ),
            (
                AgentError::ForeignInstance(InstanceId(Uuid::from_u128(2))),
                "the kernel exports volumes of another agent, with the instance ID \
                 00000000-0000-0000-0000-000000000002. Only one agent can run on a NAS. Remove this one to keep the \
                 other one. Or stop the other one and restart the NAS, which ends its exports",
            ),
        ] {
            assert_eq!(refusal(error).message(), expected);
        }
    }

    #[tokio::test]
    async fn attachment_has_everything_that_the_node_needs() {
        let agent = TestAgent::new().await;
        let volume = agent.created("pvc-1").await;
        let attachment = agent.attach(&volume.volume_id, "node-1").await.unwrap();
        let [(export, ExportStatus::Complete)] = &agent.target.exports()[..] else {
            panic!("there is not exactly one export");
        };
        let host = host_identity(agent.instance, "node-1");
        assert_eq!(attachment.generation, 1);
        assert_eq!(
            attachment.transport,
            Some(Transport::NvmeTcp(proto::NvmeTcp {
                address: "192.0.2.10".to_string(),
                port: 4420,
                subsystem_nqn: export.name.to_string(),
                volume_uuid: volume.volume_id.clone(),
                host_nqn: host.nqn,
                host_id: host.id.to_string(),
            }))
        );
        assert_eq!(
            agent.attach(&volume.volume_id, "node-1").await.unwrap(),
            attachment
        );

        let refused = agent.attach(&volume.volume_id, "node-2").await.unwrap_err();
        assert_eq!(refused.code(), Code::FailedPrecondition);
        assert!(refused.message().contains("node-1"));
        agent.detach(&volume.volume_id, "node-2").await.unwrap();
        assert_eq!(agent.listed().await[0].attached_node, "node-1");
        agent.detach(&volume.volume_id, "node-1").await.unwrap();
        assert_eq!(agent.target.exports(), []);
        let moved = agent.attach(&volume.volume_id, "node-2").await.unwrap();
        assert_eq!(moved.generation, 2);
    }

    #[tokio::test]
    async fn nothing_is_attached_while_something_speaks_against_it() {
        let agent = TestAgent::new().await;
        let volume = agent.created("pvc-1").await.volume_id;
        let obstacle = "the firewall table is not in place".to_string();
        agent.obstacle.send_replace(Some(obstacle.clone()));
        let refused = agent.attach(&volume, "node-1").await.unwrap_err();
        assert_eq!(refused.code(), Code::Unavailable);
        assert!(refused.message().contains(&obstacle), "{refused}");
        assert_eq!(agent.target.exports(), []);
        // Everything else works.
        agent.created("pvc-2").await;
        agent.detach(&volume, "node-1").await.unwrap();

        agent.obstacle.send_replace(None);
        agent.attach(&volume, "node-1").await.unwrap();
    }

    #[tokio::test]
    async fn malformed_requests_are_refused() {
        let agent = TestAgent::new().await;
        let volume = agent.created("pvc-1").await.volume_id;
        agent.attach(&volume, "node-1").await.unwrap();

        let too_long = "a".repeat(254);
        for node in [
            "Node-1", "node_1", "node 1", "-node", "node-", "node..1", ".node", "node.", "nöde",
            "node\n", &too_long,
        ] {
            let refused = agent.attach(&volume, node).await.unwrap_err();
            assert_eq!(refused.code(), Code::InvalidArgument, "{node:?}");
            let refused = agent.detach(&volume, node).await.unwrap_err();
            assert_eq!(refused.code(), Code::InvalidArgument, "{node:?}");
        }
        let refused = agent.attach(&volume, "").await.unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument);
        assert_eq!(agent.listed().await[0].attached_node, "node-1");

        for id in ["", "pvc-1", &volume.to_uppercase(), &format!("{volume}/..")] {
            for refused in [
                agent.attach(id, "node-1").await.map(drop),
                agent.detach(id, "node-1").await,
                agent.delete(id).await,
                agent.expand(id, 16 * MEBIBYTE).await.map(drop),
            ] {
                assert_eq!(refused.unwrap_err().code(), Code::InvalidArgument, "{id:?}");
            }
        }

        let service = agent.service();
        let create = |name: &str, size_bytes| {
            service.create_volume(Request::new(proto::CreateVolumeRequest {
                name: name.to_string(),
                size_bytes,
                claim_namespace: String::new(),
                claim_name: String::new(),
            }))
        };
        for (name, size_bytes) in [("", MEBIBYTE), ("pvc-2", u64::MAX)] {
            let refused = create(name, size_bytes).await.unwrap_err();
            assert_eq!(refused.code(), Code::InvalidArgument);
        }
        let refused = agent.expand(&volume, u64::MAX).await.unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument);
        // An empty node means whichever node holds the volume.
        agent.detach(&volume, "").await.unwrap();
        assert_eq!(agent.listed().await[0].attached_node, "");
    }

    #[test]
    fn names_that_kubernetes_accepts_are_accepted() {
        let longest = format!("{}.{}", "a".repeat(63), "b.".repeat(94) + "c");
        assert_eq!(longest.len(), 253);
        for name in [
            "n",
            "node-1",
            "worker-1.example.org",
            "192.0.2.11",
            "0",
            &longest,
        ] {
            check_node_name(name).unwrap();
        }
    }

    #[tokio::test]
    async fn expanding_answers_with_the_real_size() {
        let agent = TestAgent::new().await;
        let volume = agent.created("pvc-1").await.volume_id;
        for (requested, real) in [
            (20 * MEBIBYTE, 20 * MEBIBYTE),
            (20 * MEBIBYTE, 20 * MEBIBYTE),
            (16 * MEBIBYTE, 20 * MEBIBYTE),
            (0, 20 * MEBIBYTE),
            (20 * MEBIBYTE + 1, 21 * MEBIBYTE),
        ] {
            let expanded = agent.expand(&volume, requested).await.unwrap();
            assert_eq!(expanded.size_bytes, real, "{requested}");
        }
    }

    #[tokio::test]
    async fn listed_volumes_show_their_state() {
        let mut agent = TestAgent::new().await;
        let id = agent.created("pvc-1").await.volume_id;
        let [detached] = &agent.listed().await[..] else {
            panic!("there is not exactly one volume");
        };
        assert!(detached.created_at.is_some());
        assert_eq!(
            *detached,
            proto::Volume {
                volume_id: id.clone(),
                name: "pvc-1".to_string(),
                size_bytes: 16 * MEBIBYTE,
                claim_namespace: "databases".to_string(),
                claim_name: "postgres".to_string(),
                created_at: detached.created_at,
                state: proto::VolumeState::Detached.into(),
                ..proto::Volume::default()
            }
        );

        for reported_node in ["", "", "node-1"] {
            agent.attach(&id, "node-1").await.unwrap();
            let [attached] = &agent.listed().await[..] else {
                panic!("there is not exactly one volume");
            };
            assert_eq!(attached.state(), proto::VolumeState::Attached);
            assert_eq!(attached.attached_node, "node-1");
            assert_eq!(attached.reported_node, reported_node);
        }

        agent.restart_nas().await;
        let [interrupted] = &agent.listed().await[..] else {
            panic!("there is not exactly one volume");
        };
        assert_eq!(interrupted.state(), proto::VolumeState::Detached);
        assert_eq!(interrupted.interrupted_node, "node-1");
        assert_eq!(interrupted.attached_node, "");
        assert_eq!(
            agent.delete(&id).await.unwrap_err().code(),
            Code::FailedPrecondition
        );
        agent.detach(&id, "").await.unwrap();
        agent.delete(&id).await.unwrap();
        assert_eq!(agent.listed().await, []);
        assert_eq!(agent.delete(&id).await.unwrap_err().code(), Code::NotFound);
    }

    #[tokio::test]
    async fn damaged_record_leaves_only_the_id_and_the_reason() {
        let mut agent = TestAgent::new().await;
        let damaged = agent.created("pvc-1").await.volume_id;
        let healthy = agent.created("pvc-2").await.volume_id;
        let record = format!("volumes/{damaged}/volume.json");
        fs::write(agent.directory.path().join(record), "{").unwrap();
        agent.restart().await;

        let mut listed = agent.listed().await;
        listed.sort_by_key(|volume| volume.volume_id == healthy);
        let error = listed[0].error.clone();
        assert!(error.contains("volume.json is damaged"), "{error}");
        assert_eq!(
            listed[0],
            proto::Volume {
                volume_id: damaged.clone(),
                error,
                ..proto::Volume::default()
            }
        );
        assert_eq!(listed[0].state(), proto::VolumeState::Unspecified);
        assert_eq!(listed[1].error, "");
        // Never "not found", which would be a success for Kubernetes.
        assert_eq!(
            agent.delete(&damaged).await.unwrap_err().code(),
            Code::Internal
        );
    }

    #[tokio::test]
    async fn volume_that_was_not_written_back_waits_for_the_owner() {
        let mut agent = TestAgent::new().await;
        let volume = agent.created("pvc-1").await.volume_id;
        agent.attach(&volume, "node-1").await.unwrap();
        agent.target.fail_next_write_back(WriteBackFailure::Noted);
        // The node is cut off, so this is a success.
        agent.detach(&volume, "node-1").await.unwrap();

        for _agent in 0..2 {
            assert!(agent.listed().await[0].write_back_failed);
            let refused = agent.attach(&volume, "node-1").await.unwrap_err();
            assert_eq!(refused.code(), Code::FailedPrecondition);
            assert!(refused.message().contains("writes may be lost"));
            let command = format!("ugreen-csi agent accept-write-loss {volume}");
            assert!(refused.message().contains(&command), "{refused}");
            agent.restart().await;
        }

        let request = |volume_id: &str| {
            Request::new(proto::AcceptWriteLossRequest {
                volume_id: volume_id.to_string(),
            })
        };
        let unknown = Uuid::from_u128(9).to_string();
        let refused = agent.admin().accept_write_loss(request(&unknown)).await;
        assert_eq!(refused.unwrap_err().code(), Code::NotFound);
        agent
            .admin()
            .accept_write_loss(request(&volume))
            .await
            .unwrap();
        assert!(!agent.listed().await[0].write_back_failed);
        agent.attach(&volume, "node-1").await.unwrap();
    }

    /// The owner may have taken the wrong line of the table, and must not believe that the locked volume is free now.
    #[tokio::test]
    async fn volume_that_is_not_locked_is_not_unlocked() {
        let agent = TestAgent::new().await;
        let detached = agent.created("pvc-1").await.volume_id;
        let attached = agent.created("pvc-2").await.volume_id;
        agent.attach(&attached, "node-1").await.unwrap();
        for volume_id in [detached, attached] {
            let request = proto::AcceptWriteLossRequest {
                volume_id: volume_id.clone(),
            };
            let admin = agent.admin();
            let refused = admin.accept_write_loss(Request::new(request)).await;
            let refused = refused.unwrap_err();
            assert_eq!(refused.code(), Code::FailedPrecondition);
            assert_eq!(
                refused.message(),
                format!("volume {volume_id} is not locked, so nothing was changed")
            );
        }
        assert_eq!(agent.target.exports().len(), 1);
    }

    #[tokio::test]
    async fn owner_can_detach_and_delete() {
        let agent = TestAgent::new().await;
        let volume = agent.created("pvc-1").await.volume_id;
        agent.attach(&volume, "node-1").await.unwrap();
        let delete = || {
            Request::new(proto::DeleteVolumeRequest {
                volume_id: volume.clone(),
            })
        };
        let admin = agent.admin();
        let refused = admin.delete_volume(delete()).await.unwrap_err();
        assert_eq!(refused.code(), Code::FailedPrecondition);
        let detach = proto::DetachVolumeRequest {
            volume_id: volume.clone(),
        };
        admin.detach_volume(Request::new(detach)).await.unwrap();
        assert_eq!(agent.target.exports(), []);
        admin.delete_volume(delete()).await.unwrap();
        let listed = admin
            .list_volumes(Request::new(proto::ListVolumesRequest {}))
            .await
            .unwrap();
        assert_eq!(listed.into_inner().volumes, []);
    }

    #[test]
    fn levels_of_the_checks_can_be_told_apart() {
        for (finding, passed, warning) in [
            (Finding::pass("kernel", "6.18.15"), true, false),
            (Finding::warn("kernel", "6.18.15"), true, true),
            (Finding::fail("kernel", "6.18.15"), false, false),
        ] {
            let expected = proto::Check {
                name: "kernel".to_string(),
                passed,
                message: "6.18.15".to_string(),
                warning,
            };
            assert_eq!(check_message(finding), expected);
        }
    }

    #[test]
    fn full_nas_volume_is_a_warning() {
        let space = |available_bytes| {
            judge_space(&Ok(Space {
                total_bytes: 1000 << 30,
                free_bytes: 50 << 30,
                available_bytes,
            }))
        };
        assert_eq!(space(0).level, Level::Warn);
        // The owner sees 50 GiB free in UGOS.
        assert!(space(0).message.contains("5 percent of it or 50 GiB"));
        assert_eq!(space(7 << 30).level, Level::Pass);
        assert!(space(7 << 30).message.contains("7 GiB"));
        let unreadable = judge_space(&Err(AgentError::Busy));
        assert_eq!(unreadable.level, Level::Fail);
    }

    #[test]
    fn changed_settings_need_a_restart() {
        let directory = tempfile::tempdir().unwrap();
        let clients = ["192.0.2.11", "192.0.2.12"].map(|client| parse_client(client).unwrap());
        init(directory.path(), "192.0.2.10".parse().unwrap(), &clients).unwrap();
        let in_use = AgentSettings::load(directory.path()).unwrap();
        let file = directory.path().join("agent.toml");
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, format!("{text}# Only a comment.\n")).unwrap();
        assert_eq!(check_settings(&in_use).level, Level::Pass);

        fs::write(&file, text.replace(", \"192.0.2.12\"", "")).unwrap();
        let finding = check_settings(&in_use);
        assert_eq!(finding.level, Level::Warn);
        assert!(finding.message.contains("Restart its container"));

        fs::write(&file, text.replace("nvme_port", "nvme_prot")).unwrap();
        let finding = check_settings(&in_use);
        assert_eq!(finding.level, Level::Warn);
        assert!(finding.message.contains("nvme_prot"), "{finding:?}");
    }

    #[test]
    fn closed_port_is_a_failure() {
        let directory = tempfile::tempdir().unwrap();
        let clients = ["192.0.2.11/32".parse().unwrap()];
        init(directory.path(), "192.0.2.10".parse().unwrap(), &clients).unwrap();
        let settings = AgentSettings::load(directory.path()).unwrap();
        let target = FakeTarget::default();
        assert_eq!(check_port(&settings, &target).level, Level::Fail);
        target.open_port().unwrap();
        let finding = check_port(&settings, &target);
        assert_eq!(finding.level, Level::Pass);
        assert!(finding.message.contains("192.0.2.10:4420"));
    }
}
