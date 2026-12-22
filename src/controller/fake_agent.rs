//! An agent that keeps its volumes in memory, for the controller's tests.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::{Endpoint, Server};
use tonic::{Request, Response, Status};
use uuid::Uuid;

use super::agent_client::{AgentClient, CALL_LIMIT};
use super::test_log;
use crate::names::{ExportName, Generation, InstanceId, host_identity, volume_id};
use crate::proto::agent::agent_server::{Agent, AgentServer};
use crate::proto::agent::{
    AttachRequest, Attachment, CreateVolumeRequest, DeleteVolumeRequest, DeleteVolumeResponse,
    DetachRequest, DetachResponse, ExpandVolumeRequest, GetInfoRequest, GetInfoResponse,
    ListVolumesRequest, ListVolumesResponse, NvmeTcp, Volume, VolumeState, attachment::Transport,
};
use crate::volume_size::rounded_size;

pub const INSTANCE: InstanceId =
    InstanceId(Uuid::from_u128(0x0123_4567_89ab_4def_8123_4567_89ab_cdef));

#[derive(Default)]
pub struct FakeAgent {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    volumes: BTreeMap<String, Volume>,
    attachments: BTreeMap<String, Attachment>,
    /// The number of attachments so far, of all volumes together.
    generation: u64,
    refusal: Option<Status>,
    last_creation: Option<CreateVolumeRequest>,
}

/// A fake agent that listens on an address of this machine.
pub struct RunningAgent {
    pub agent: Arc<FakeAgent>,
    pub address: SocketAddr,
    stop: oneshot::Sender<()>,
    server: JoinHandle<()>,
}

impl RunningAgent {
    pub async fn start() -> Self {
        Self::start_with(Server::builder(), "127.0.0.1:0".parse().unwrap()).await
    }

    pub async fn start_with(mut server: Server, address: SocketAddr) -> Self {
        let agent = Arc::new(FakeAgent::default());
        let listener = TcpListener::bind(address).await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let running = server
            .add_service(AgentServer::from_arc(agent.clone()))
            .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                stopped.await.unwrap_or_default();
            });
        let server = tokio::spawn(async { running.await.unwrap() });
        Self {
            agent,
            address,
            stop,
            server,
        }
    }

    /// Without TLS, which only the tests of the connection itself need.
    pub fn client(&self) -> AgentClient {
        client_of(self.address)
    }

    /// Returns when the address no longer answers and every connection is closed.
    pub async fn stop(self) {
        self.stop.send(()).unwrap();
        self.server.await.unwrap();
    }
}

pub fn client_of(address: SocketAddr) -> AgentClient {
    // Every test of the controller service gets its client here, before the service can log anything.
    test_log::start();
    let endpoint = Endpoint::from_shared(format!("http://{address}")).unwrap();
    AgentClient::new(endpoint.connect_lazy(), CALL_LIMIT)
}

/// An address of this machine that refuses every connection, unless an agent is started on it.
///
/// Keep this value as long as the address is in use. A port that is merely free soon belongs to the server of
/// another test, because all tests run at the same time.
pub struct ReservedAddress(TcpSocket);

impl ReservedAddress {
    pub fn new() -> Self {
        let socket = TcpSocket::new_v4().unwrap();
        // Lets an agent use the port as well. The kernel still gives it to nobody who asks for any free port.
        socket.set_reuseaddr(true).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        Self(socket)
    }

    pub fn address(&self) -> SocketAddr {
        self.0.local_addr().unwrap()
    }
}

impl FakeAgent {
    /// From now on every call gets this answer.
    pub fn refuse(&self, status: Status) {
        self.lock().refusal = Some(status);
    }

    pub fn last_creation(&self) -> CreateVolumeRequest {
        self.lock().last_creation.clone().unwrap()
    }

    pub fn change_volume(&self, volume_id: &str, change: impl FnOnce(&mut Volume)) {
        change(self.lock().volumes.get_mut(volume_id).unwrap());
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// The state, unless the agent is to refuse the call.
    fn answer(&self) -> Result<MutexGuard<'_, State>, Status> {
        let state = self.lock();
        match &state.refusal {
            Some(status) => Err(status.clone()),
            None => Ok(state),
        }
    }
}

fn existing<'state>(
    state: &'state mut State,
    volume_id: &str,
) -> Result<&'state mut Volume, Status> {
    state
        .volumes
        .get_mut(volume_id)
        .ok_or_else(|| Status::not_found("no such volume"))
}

fn attachment_of(request: &AttachRequest, generation: Generation) -> Attachment {
    let export = ExportName {
        instance: INSTANCE,
        volume: request.volume_id.parse().unwrap(),
        generation,
        nonce: 0xab,
    };
    let host = host_identity(INSTANCE, &request.node_name);
    Attachment {
        generation: generation.0,
        transport: Some(Transport::NvmeTcp(NvmeTcp {
            address: "192.0.2.10".to_string(),
            port: 4420,
            subsystem_nqn: export.to_string(),
            volume_uuid: request.volume_id.clone(),
            host_nqn: host.nqn,
            host_id: host.id.to_string(),
        })),
    }
}

#[tonic::async_trait]
impl Agent for FakeAgent {
    async fn get_info(
        &self,
        _request: Request<GetInfoRequest>,
    ) -> Result<Response<GetInfoResponse>, Status> {
        Err(Status::unimplemented("the controller does not need it"))
    }

    async fn create_volume(
        &self,
        request: Request<CreateVolumeRequest>,
    ) -> Result<Response<Volume>, Status> {
        let request = request.into_inner();
        let mut state = self.answer()?;
        state.last_creation = Some(request.clone());
        let size_bytes = rounded_size(request.size_bytes).unwrap();
        let volume = Volume {
            volume_id: volume_id(INSTANCE, &request.name).to_string(),
            name: request.name,
            size_bytes,
            claim_namespace: request.claim_namespace,
            claim_name: request.claim_name,
            state: VolumeState::Detached.into(),
            ..Volume::default()
        };
        let stored = state
            .volumes
            .entry(volume.volume_id.clone())
            .or_insert(volume);
        if stored.size_bytes != size_bytes {
            return Err(Status::already_exists("the volume has another size"));
        }
        Ok(Response::new(stored.clone()))
    }

    async fn delete_volume(
        &self,
        request: Request<DeleteVolumeRequest>,
    ) -> Result<Response<DeleteVolumeResponse>, Status> {
        let request = request.into_inner();
        let mut state = self.answer()?;
        let volume = existing(&mut state, &request.volume_id)?;
        if !volume.attached_node.is_empty() {
            return Err(Status::failed_precondition("the volume is attached"));
        }
        state.volumes.remove(&request.volume_id);
        Ok(Response::new(DeleteVolumeResponse {}))
    }

    async fn expand_volume(
        &self,
        request: Request<ExpandVolumeRequest>,
    ) -> Result<Response<Volume>, Status> {
        let request = request.into_inner();
        let mut state = self.answer()?;
        let volume = existing(&mut state, &request.volume_id)?;
        let new_size = rounded_size(request.size_bytes).unwrap();
        volume.size_bytes = volume.size_bytes.max(new_size);
        Ok(Response::new(volume.clone()))
    }

    async fn list_volumes(
        &self,
        _request: Request<ListVolumesRequest>,
    ) -> Result<Response<ListVolumesResponse>, Status> {
        let state = self.answer()?;
        // In another order than that of the IDs, because the interface promises none.
        let volumes = state.volumes.values().rev().cloned().collect();
        Ok(Response::new(ListVolumesResponse { volumes }))
    }

    async fn attach(
        &self,
        request: Request<AttachRequest>,
    ) -> Result<Response<Attachment>, Status> {
        let request = request.into_inner();
        let mut state = self.answer()?;
        let volume = existing(&mut state, &request.volume_id)?;
        if volume.attached_node.is_empty() {
            volume.attached_node = request.node_name.clone();
            volume.state = VolumeState::Attached.into();
            state.generation += 1;
            let generation = Generation(state.generation);
            let attachment = attachment_of(&request, generation);
            state
                .attachments
                .insert(request.volume_id, attachment.clone());
            return Ok(Response::new(attachment));
        }
        if volume.attached_node != request.node_name {
            return Err(Status::failed_precondition(format!(
                "the volume is attached to {}",
                volume.attached_node
            )));
        }
        Ok(Response::new(state.attachments[&request.volume_id].clone()))
    }

    async fn detach(
        &self,
        request: Request<DetachRequest>,
    ) -> Result<Response<DetachResponse>, Status> {
        let request = request.into_inner();
        let mut state = self.answer()?;
        let volume = existing(&mut state, &request.volume_id)?;
        if request.node_name.is_empty() || request.node_name == volume.attached_node {
            volume.attached_node.clear();
            volume.reported_node.clear();
            volume.state = VolumeState::Detached.into();
        }
        Ok(Response::new(DetachResponse {}))
    }
}
