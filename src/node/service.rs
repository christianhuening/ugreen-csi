//! The CSI node service: reads requests, keeps two calls for one volume apart, and chooses the error codes. The
//! work itself is in [`super::volume`].

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;

use rustix::fs::StatVfs;
use tokio::sync::watch;
use tonic::{Request, Response, Status};

use super::machine::Machine;
use super::mounts::MountOptions;
use super::volume::{self, PublishCall, StageCall, VolumeError};
use crate::call_log::CallLog;
use crate::names::VolumeId;
use crate::proto::csi::node_server::Node;
use crate::proto::csi::node_service_capability::{Rpc, Type, rpc};
use crate::proto::csi::volume_capability::{AccessType, MountVolume, access_mode::Mode};
use crate::proto::csi::volume_usage::Unit;
use crate::proto::csi::{
    CapacityRange, NodeExpandVolumeRequest, NodeExpandVolumeResponse, NodeGetCapabilitiesRequest,
    NodeGetCapabilitiesResponse, NodeGetInfoRequest, NodeGetInfoResponse,
    NodeGetVolumeStatsRequest, NodeGetVolumeStatsResponse, NodePublishVolumeRequest,
    NodePublishVolumeResponse, NodeServiceCapability, NodeStageVolumeRequest,
    NodeStageVolumeResponse, NodeUnpublishVolumeRequest, NodeUnpublishVolumeResponse,
    NodeUnstageVolumeRequest, NodeUnstageVolumeResponse, VolumeCapability, VolumeUsage,
};
use crate::publish_context::PublishContext;
use crate::requirements::{capacity, check_capability, missing};

const CAPABILITIES: [rpc::Type; 5] = [
    rpc::Type::StageUnstageVolume,
    rpc::Type::GetVolumeStats,
    rpc::Type::ExpandVolume,
    rpc::Type::SingleNodeMultiWriter,
    rpc::Type::VolumeMountGroup,
];

const MOST_VOLUMES_PER_NODE: i64 = 64;

pub struct NodeService<ThisMachine> {
    machine: Arc<ThisMachine>,
    node_name: String,
    /// Where the NAS answers. The firewall protects only this address and port.
    storage: (IpAddr, u16),
    busy_volumes: BusyVolumes,
}

#[tonic::async_trait]
impl<ThisMachine: Machine> Node for NodeService<ThisMachine> {
    async fn node_stage_volume(
        &self,
        request: Request<NodeStageVolumeRequest>,
    ) -> Result<Response<NodeStageVolumeResponse>, Status> {
        let request = request.into_inner();
        let log = CallLog::for_volume("NodeStageVolume", &request.volume_id);
        let call = match self.stage_call(&request) {
            Ok(call) => call,
            Err(status) => return log.finish(Err(status)),
        };
        let machine = self.machine.clone();
        self.change(log, call.volume(), async move {
            volume::stage(&*machine, &call).await?;
            Ok(NodeStageVolumeResponse {})
        })
        .await
    }

    async fn node_unstage_volume(
        &self,
        request: Request<NodeUnstageVolumeRequest>,
    ) -> Result<Response<NodeUnstageVolumeResponse>, Status> {
        let request = request.into_inner();
        let log = CallLog::for_volume("NodeUnstageVolume", &request.volume_id);
        // The path first: a missing one makes the request invalid, also if the ID is not one of ours.
        let staging = absolute_path(&request.staging_target_path, "staging target path");
        let (staging, volume) = match both(staging, volume_id(&request.volume_id)) {
            Ok(parsed) => parsed,
            Err(status) => return log.finish(Err(status)),
        };
        let machine = self.machine.clone();
        self.change(log, volume, async move {
            volume::unstage(&*machine, volume, &staging).await?;
            Ok(NodeUnstageVolumeResponse {})
        })
        .await
    }

    async fn node_publish_volume(
        &self,
        request: Request<NodePublishVolumeRequest>,
    ) -> Result<Response<NodePublishVolumeResponse>, Status> {
        let request = request.into_inner();
        let log = CallLog::for_volume("NodePublishVolume", &request.volume_id);
        let call = match self.publish_call(&request) {
            Ok(call) => call,
            Err(status) => return log.finish(Err(status)),
        };
        let machine = self.machine.clone();
        self.change(log, call.stage.volume(), async move {
            volume::publish(&*machine, &call).await?;
            Ok(NodePublishVolumeResponse {})
        })
        .await
    }

    async fn node_unpublish_volume(
        &self,
        request: Request<NodeUnpublishVolumeRequest>,
    ) -> Result<Response<NodeUnpublishVolumeResponse>, Status> {
        let request = request.into_inner();
        let log = CallLog::for_volume("NodeUnpublishVolume", &request.volume_id);
        let target = absolute_path(&request.target_path, "target path");
        let (target, volume) = match both(target, volume_id(&request.volume_id)) {
            Ok(parsed) => parsed,
            Err(status) => return log.finish(Err(status)),
        };
        let machine = self.machine.clone();
        self.change(log, volume, async move {
            volume::unpublish(&*machine, volume, &target).await?;
            Ok(NodeUnpublishVolumeResponse {})
        })
        .await
    }

    async fn node_get_volume_stats(
        &self,
        request: Request<NodeGetVolumeStatsRequest>,
    ) -> Result<Response<NodeGetVolumeStatsResponse>, Status> {
        let request = request.into_inner();
        let log = CallLog::for_volume("NodeGetVolumeStats", &request.volume_id);
        log.finish(self.statistics(&request).await)
    }

    async fn node_expand_volume(
        &self,
        request: Request<NodeExpandVolumeRequest>,
    ) -> Result<Response<NodeExpandVolumeResponse>, Status> {
        let request = request.into_inner();
        let log = CallLog::for_volume("NodeExpandVolume", &request.volume_id);
        let call = match ExpandCall::parse(&request) {
            Ok(call) => call,
            Err(status) => return log.finish(Err(status)),
        };
        let machine = self.machine.clone();
        self.change(log, call.volume, async move {
            let size = volume::expand(&*machine, call.volume, &call.path, call.required_bytes)
                .await
                .map_err(growth_error)?;
            Ok(NodeExpandVolumeResponse {
                capacity_bytes: capacity(size, &call.range)?,
            })
        })
        .await
    }

    async fn node_get_capabilities(
        &self,
        _request: Request<NodeGetCapabilitiesRequest>,
    ) -> Result<Response<NodeGetCapabilitiesResponse>, Status> {
        let capabilities = CAPABILITIES
            .map(|capability| NodeServiceCapability {
                r#type: Some(Type::Rpc(Rpc {
                    r#type: capability.into(),
                })),
            })
            .to_vec();
        Ok(Response::new(NodeGetCapabilitiesResponse { capabilities }))
    }

    async fn node_get_info(
        &self,
        _request: Request<NodeGetInfoRequest>,
    ) -> Result<Response<NodeGetInfoResponse>, Status> {
        Ok(Response::new(NodeGetInfoResponse {
            node_id: self.node_name.clone(),
            max_volumes_per_node: MOST_VOLUMES_PER_NODE,
            accessible_topology: None,
        }))
    }
}

impl<ThisMachine: Machine> NodeService<ThisMachine> {
    pub fn new(machine: ThisMachine, node_name: String, storage: (IpAddr, u16)) -> Self {
        Self {
            machine: Arc::new(machine),
            node_name,
            storage,
            busy_volumes: BusyVolumes::default(),
        }
    }

    /// The work that is going on, also that of requests that Kubernetes has cancelled.
    pub fn busy_volumes(&self) -> BusyVolumes {
        self.busy_volumes.clone()
    }

    /// Does work that changes something. Once begun, it runs to its end together with the volume's lock and the
    /// line in the log, even if Kubernetes cancels the request.
    async fn change<Answer: Send + 'static>(
        &self,
        log: CallLog,
        volume: VolumeId,
        work: impl Future<Output = Result<Answer, Status>> + Send + 'static,
    ) -> Result<Response<Answer>, Status> {
        let Some(turn) = self.busy_volumes.begin(volume) else {
            return log.finish(Err(Status::aborted(format!(
                "another call for the volume {volume} is still running"
            ))));
        };
        let task = tokio::spawn(async move {
            let answer = log.finish(work.await);
            drop(turn);
            answer
        });
        task.await.unwrap_or_else(|error| {
            Err(Status::unavailable(format!(
                "the work was broken off: {error}"
            )))
        })
    }

    fn stage_call(&self, request: &NodeStageVolumeRequest) -> Result<StageCall, Status> {
        let staging = absolute_path(&request.staging_target_path, "staging target path")?;
        let mount = requested_mount(request.volume_capability.as_ref())?;
        self.call_for_disk(&request.volume_id, &request.publish_context, staging, mount)
    }

    fn publish_call(&self, request: &NodePublishVolumeRequest) -> Result<PublishCall, Status> {
        let target = absolute_path(&request.target_path, "target path")?;
        let staging = absolute_path(&request.staging_target_path, "staging target path")?;
        let mount = requested_mount(request.volume_capability.as_ref())?;
        let access_mode = request
            .volume_capability
            .as_ref()
            .and_then(|capability| capability.access_mode)
            .map(|access_mode| access_mode.mode());
        Ok(PublishCall {
            group: requested_group(&mount.volume_mount_group)?,
            stage: self.call_for_disk(
                &request.volume_id,
                &request.publish_context,
                staging,
                mount,
            )?,
            target,
            read_only: request.readonly,
            single_target: access_mode == Some(Mode::SingleNodeSingleWriter),
        })
    }

    /// What stage and publish calls have in common.
    fn call_for_disk(
        &self,
        volume_id: &str,
        publish_context: &HashMap<String, String>,
        staging: PathBuf,
        mount: &MountVolume,
    ) -> Result<StageCall, Status> {
        if volume_id.is_empty() {
            return Err(missing("volume ID"));
        }
        let attachment = PublishContext::from_map(publish_context)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        if attachment.export.volume.to_string() != volume_id {
            return Err(Status::invalid_argument(format!(
                "the connection data belongs to the volume {} and not to {volume_id:?}",
                attachment.export.volume
            )));
        }
        let options = MountOptions::parse(&mount.mount_flags)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let (address, port) = self.storage;
        if (attachment.address, attachment.port) != self.storage {
            return Err(Status::unavailable(format!(
                "the volume is attached at {} port {}, but the node plugin was started for a NAS at {address} \
                 port {port}. Its firewall rules protect only that one. Use the same address on the NAS and in \
                 the Helm chart",
                attachment.address, attachment.port
            )));
        }
        Ok(StageCall {
            attachment,
            staging,
            options,
        })
    }

    async fn statistics(
        &self,
        request: &NodeGetVolumeStatsRequest,
    ) -> Result<NodeGetVolumeStatsResponse, Status> {
        let (volume, path) = mounted_volume(&request.volume_id, &request.volume_path)?;
        let statistics = volume::statistics(&*self.machine, volume, &path).await?;
        Ok(NodeGetVolumeStatsResponse {
            usage: usage(&statistics),
        })
    }
}

struct ExpandCall {
    volume: VolumeId,
    path: PathBuf,
    range: CapacityRange,
    /// `None` if the request names no size.
    required_bytes: Option<u64>,
}

impl ExpandCall {
    fn parse(request: &NodeExpandVolumeRequest) -> Result<Self, Status> {
        let (volume, mut path) = mounted_volume(&request.volume_id, &request.volume_path)?;
        // The pod's directory can be read-only although the volume is not.
        if !request.staging_target_path.is_empty() {
            path = path_of_mounted_volume(&request.staging_target_path)?;
        }
        let range = request.capacity_range.unwrap_or_default();
        let required_bytes = u64::try_from(range.required_bytes)
            .map_err(|_negative| Status::invalid_argument("a size cannot be negative"))?;
        Ok(Self {
            volume,
            path,
            range,
            required_bytes: Some(required_bytes).filter(|bytes| *bytes != 0),
        })
    }
}

/// The code for a failed `NodeExpandVolume`, after which the kubelet has to ask again.
///
/// After `NOT_FOUND`, it takes the growth for impossible, although `node abandon` may just have taken the volume away
/// from a running pod. The next `NodePublishVolume` brings it back.
fn growth_error(error: VolumeError) -> Status {
    if matches!(error, VolumeError::NotMounted(_)) {
        return Status::unavailable(error.to_string());
    }
    error.into()
}

/// The codes that tell Kubernetes what to do next.
///
/// After `UNAVAILABLE`, it assumes that something may be mounted, asks again and cleans up later. After most other
/// codes, it can forget a mount that is still there. So this is the code for every failure, except where nothing
/// has been changed and asking again does not help. `NodeExpandVolume` never answers `FAILED_PRECONDITION`,
/// because Kubernetes would not ask again. For the same reason, `growth_error` changes its `NOT_FOUND`.
impl From<VolumeError> for Status {
    fn from(error: VolumeError) -> Self {
        let message = error.to_string();
        match error {
            VolumeError::SecondTarget { .. } => Self::failed_precondition(message),
            // Only for calls that expect a mounted volume.
            VolumeError::NotMounted(_) => Self::not_found(message),
            VolumeError::NodeNotReady(_)
            | VolumeError::LateCall(_)
            | VolumeError::DiskGone
            | VolumeError::ForeignDisk(_)
            | VolumeError::NoFileSystem
            | VolumeError::Damaged(_)
            | VolumeError::FileSystemStopped(_)
            | VolumeError::ReadOnly
            | VolumeError::NotWrittenBack { .. }
            | VolumeError::WriteLost { .. }
            | VolumeError::StillInUse { .. }
            | VolumeError::Connect(_)
            | VolumeError::FindDisk(_)
            | VolumeError::Delete(_)
            | VolumeError::Check(_)
            | VolumeError::Grow(_)
            | VolumeError::Helper(_)
            | VolumeError::Io(_) => Self::unavailable(message),
        }
    }
}

/// An ID that this driver would not write belongs to no volume.
fn volume_id(text: &str) -> Result<VolumeId, Status> {
    if text.is_empty() {
        return Err(missing("volume ID"));
    }
    text.parse()
        .map_err(|_invalid| Status::not_found(format!("there is no volume {text:?}")))
}

fn absolute_path(text: &str, field: &str) -> Result<PathBuf, Status> {
    if text.is_empty() {
        return Err(missing(field));
    }
    let path = PathBuf::from(text);
    if !path.is_absolute() {
        return Err(Status::invalid_argument(format!(
            "the {field} {text:?} is not an absolute path"
        )));
    }
    Ok(path)
}

/// For calls that ask about a volume that is already mounted. If one of the fields is missing, the request is invalid,
/// whatever the other one says.
fn mounted_volume(volume_id_text: &str, path: &str) -> Result<(VolumeId, PathBuf), Status> {
    if path.is_empty() {
        return Err(missing("volume path"));
    }
    Ok((volume_id(volume_id_text)?, path_of_mounted_volume(path)?))
}

/// Nothing is ever mounted at a relative path.
fn path_of_mounted_volume(text: &str) -> Result<PathBuf, Status> {
    let path = PathBuf::from(text);
    if !path.is_absolute() {
        return Err(VolumeError::NotMounted(path).into());
    }
    Ok(path)
}

fn both<First, Second>(
    first: Result<First, Status>,
    second: Result<Second, Status>,
) -> Result<(First, Second), Status> {
    Ok((first?, second?))
}

fn requested_mount(capability: Option<&VolumeCapability>) -> Result<&MountVolume, Status> {
    let capability = capability.ok_or_else(|| missing("volume capability"))?;
    check_capability(capability)?;
    match &capability.access_type {
        Some(AccessType::Mount(mount)) => Ok(mount),
        Some(AccessType::Block(_)) | None => Err(missing("access type")),
    }
}

fn requested_group(text: &str) -> Result<Option<u32>, Status> {
    /// For the kernel, this number means "do not change the group".
    const NO_GROUP: u32 = u32::MAX;
    if text.is_empty() {
        return Ok(None);
    }
    match text.parse() {
        Ok(group) if group != NO_GROUP => Ok(Some(group)),
        Ok(_) | Err(_) => Err(Status::invalid_argument(format!(
            "the volume mount group {text:?} is not the number of a group"
        ))),
    }
}

fn usage(statistics: &StatVfs) -> Vec<VolumeUsage> {
    let number = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
    let bytes = |blocks: u64| number(blocks.saturating_mul(statistics.f_frsize));
    vec![
        VolumeUsage {
            unit: Unit::Bytes.into(),
            total: bytes(statistics.f_blocks),
            used: bytes(statistics.f_blocks.saturating_sub(statistics.f_bfree)),
            // Some blocks are free but reserved for root.
            available: bytes(statistics.f_bavail),
        },
        VolumeUsage {
            unit: Unit::Inodes.into(),
            total: number(statistics.f_files),
            used: number(statistics.f_files.saturating_sub(statistics.f_ffree)),
            available: number(statistics.f_favail),
        },
    ]
}

/// The volumes on which a call is working at the moment.
#[derive(Clone, Default)]
pub struct BusyVolumes(Arc<watch::Sender<HashSet<VolumeId>>>);

/// The right to change a volume, until it is dropped.
struct Turn {
    volume: VolumeId,
    busy_volumes: BusyVolumes,
}

impl BusyVolumes {
    /// `None` if another call is working on the volume.
    fn begin(&self, volume: VolumeId) -> Option<Turn> {
        let has_begun = self.0.send_if_modified(|volumes| volumes.insert(volume));
        has_begun.then(|| Turn {
            volume,
            busy_volumes: self.clone(),
        })
    }

    /// For the end of the program: work that is broken off in the middle can leave a check of a file system
    /// unfinished. Call it when no new work can begin any more.
    pub async fn wait_until_done(&self) {
        let mut volumes = self.0.subscribe();
        for volume in volumes.borrow().iter() {
            tracing::info!(%volume, "waiting for the work on this volume before the end");
        }
        // It could only fail if the sender were gone, and that is in `self`.
        if let Err(error) = volumes.wait_for(HashSet::is_empty).await {
            tracing::error!("cannot wait for the running work: {error}");
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let busy_volumes = &self.busy_volumes.0;
        busy_volumes.send_if_modified(|volumes| volumes.remove(&self.volume));
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tonic::Code;

    use super::*;
    use crate::node::fake_machine::{FakeMachine, GIBIBYTE, STAGING, VOLUME, attachment};
    use crate::proto::csi::volume_capability::{AccessMode, BlockVolume};

    const POD: &str = "/kubelet/pods/one";
    const OTHER_POD: &str = "/kubelet/pods/two";

    fn service_on(machine: FakeMachine) -> NodeService<FakeMachine> {
        let storage = (IpAddr::from([192, 0, 2, 10]), 4420);
        NodeService::new(machine, "node-1".to_string(), storage)
    }

    fn capability(mode: Mode) -> Option<VolumeCapability> {
        Some(VolumeCapability {
            access_mode: Some(AccessMode { mode: mode.into() }),
            access_type: Some(AccessType::Mount(MountVolume::default())),
        })
    }

    fn with_mount(change: impl FnOnce(&mut MountVolume)) -> Option<VolumeCapability> {
        let mut mount = MountVolume::default();
        change(&mut mount);
        Some(VolumeCapability {
            access_type: Some(AccessType::Mount(mount)),
            ..capability(Mode::SingleNodeWriter).unwrap()
        })
    }

    fn stage_request(generation: u64) -> NodeStageVolumeRequest {
        NodeStageVolumeRequest {
            volume_id: VOLUME.to_string(),
            publish_context: attachment(generation).to_map(),
            staging_target_path: STAGING.to_string(),
            volume_capability: capability(Mode::SingleNodeWriter),
            ..NodeStageVolumeRequest::default()
        }
    }

    fn publish_request(generation: u64, target: &str) -> NodePublishVolumeRequest {
        NodePublishVolumeRequest {
            volume_id: VOLUME.to_string(),
            publish_context: attachment(generation).to_map(),
            staging_target_path: STAGING.to_string(),
            target_path: target.to_string(),
            volume_capability: capability(Mode::SingleNodeWriter),
            ..NodePublishVolumeRequest::default()
        }
    }

    fn unstage_request() -> NodeUnstageVolumeRequest {
        NodeUnstageVolumeRequest {
            volume_id: VOLUME.to_string(),
            staging_target_path: STAGING.to_string(),
        }
    }

    fn expand_request(required_bytes: i64) -> NodeExpandVolumeRequest {
        NodeExpandVolumeRequest {
            volume_id: VOLUME.to_string(),
            volume_path: POD.to_string(),
            staging_target_path: STAGING.to_string(),
            capacity_range: Some(CapacityRange {
                required_bytes,
                limit_bytes: 0,
            }),
            ..NodeExpandVolumeRequest::default()
        }
    }

    async fn stage(
        service: &NodeService<FakeMachine>,
        request: NodeStageVolumeRequest,
    ) -> Result<(), Status> {
        let answer = service.node_stage_volume(Request::new(request)).await;
        answer.map(drop)
    }

    async fn publish(
        service: &NodeService<FakeMachine>,
        request: NodePublishVolumeRequest,
    ) -> Result<(), Status> {
        let answer = service.node_publish_volume(Request::new(request)).await;
        answer.map(drop)
    }

    #[tokio::test]
    async fn every_failure_of_stage_and_publish_is_unavailable() {
        for step in [
            "connect",
            "find-disk",
            "tune",
            "check",
            "mount",
            "grow",
            "group",
            "show",
        ] {
            let service = service_on(FakeMachine::default());
            service.machine.state().fails_at = Some(step);
            let mut request = publish_request(1, POD);
            request.volume_capability =
                with_mount(|mount| mount.volume_mount_group = "2000".to_string());
            let status = publish(&service, request).await.unwrap_err();
            assert_eq!(status.code(), Code::Unavailable, "{step}: {status}");
        }
        // A late call, and a dead disk without a new attachment.
        let service = service_on(FakeMachine::with_volume(2, &[POD]));
        service.machine.state().connections.clear();
        for generation in [1, 2] {
            for status in [
                stage(&service, stage_request(generation)).await,
                publish(&service, publish_request(generation, POD)).await,
            ] {
                assert_eq!(status.unwrap_err().code(), Code::Unavailable);
            }
        }
    }

    #[tokio::test]
    async fn second_pod_is_a_failed_precondition() {
        let service = service_on(FakeMachine::with_volume(1, &[POD]));
        let request = |mode| NodePublishVolumeRequest {
            volume_capability: capability(mode),
            ..publish_request(1, OTHER_POD)
        };
        let status = publish(&service, request(Mode::SingleNodeSingleWriter))
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::FailedPrecondition);
        assert!(status.message().contains(POD), "{status}");
        assert_eq!(service.machine.done(), [""; 0]);
        publish(&service, request(Mode::SingleNodeMultiWriter))
            .await
            .unwrap();
    }

    /// What is wrong with a request, and what the answer has to mention.
    type WrongRequest = (fn(&mut NodePublishVolumeRequest), &'static str);

    #[tokio::test]
    async fn invalid_requests_change_nothing() {
        let wrong_requests: [WrongRequest; 14] = [
            (|request| request.volume_id.clear(), "volume ID"),
            (
                |request| request.volume_id = "pvc-1".to_string(),
                "belongs to the volume",
            ),
            (|request| request.target_path.clear(), "target path"),
            (
                |request| request.target_path = "pods/one".to_string(),
                "not an absolute path",
            ),
            (
                |request| request.staging_target_path.clear(),
                "staging target path",
            ),
            (
                |request| request.publish_context.clear(),
                "has no transport",
            ),
            (
                |request| request.volume_capability = None,
                "volume capability",
            ),
            (
                |request| request.volume_capability = capability(Mode::MultiNodeMultiWriter),
                "MULTI_NODE_MULTI_WRITER is not supported",
            ),
            (
                |request| {
                    let block = AccessType::Block(BlockVolume {});
                    let capability = request.volume_capability.as_mut();
                    capability.unwrap().access_type = Some(block);
                },
                "raw block volumes",
            ),
            (
                |request| {
                    request.volume_capability =
                        with_mount(|mount| mount.fs_type = "xfs".to_string());
                },
                "\"xfs\" is not supported",
            ),
            (
                |request| {
                    request.volume_capability =
                        with_mount(|mount| mount.mount_flags = vec!["nobarrier".to_string()]);
                },
                "\"nobarrier\" is not supported",
            ),
            (
                |request| {
                    request.volume_capability =
                        with_mount(|mount| mount.volume_mount_group = "postgres".to_string());
                },
                "\"postgres\" is not the number of a group",
            ),
            (
                |request| {
                    request.volume_capability =
                        with_mount(|mount| mount.volume_mount_group = "4294967295".to_string());
                },
                "is not the number of a group",
            ),
            (
                |request| {
                    let context = &mut request.publish_context;
                    context.insert("generation".to_string(), "9".to_string());
                },
                "contradicts itself",
            ),
        ];
        let service = service_on(FakeMachine::default());
        for (make_wrong, expected) in wrong_requests {
            let mut request = publish_request(1, POD);
            make_wrong(&mut request);
            let status = publish(&service, request).await.unwrap_err();
            assert_eq!(status.code(), Code::InvalidArgument, "{status}");
            assert!(status.message().contains(expected), "{status}");
        }
        assert_eq!(service.machine.done(), [""; 0]);
    }

    #[tokio::test]
    async fn another_nas_than_that_of_the_firewall_is_refused() {
        let service = service_on(FakeMachine::default());
        for (key, value) in [("address", "192.0.2.99"), ("port", "14420")] {
            let mut request = stage_request(1);
            let context = &mut request.publish_context;
            context.insert(key.to_string(), value.to_string());
            let status = stage(&service, request).await.unwrap_err();
            assert_eq!(status.code(), Code::Unavailable);
            for expected in ["192.0.2.10 port 4420", value] {
                assert!(status.message().contains(expected), "{status}");
            }
        }
        assert_eq!(service.machine.done(), [""; 0]);
    }

    /// Waits until the fake has begun an operation.
    async fn wait_for(machine: &FakeMachine, operation: &str) {
        for _attempt in 0..1000 {
            if machine.state().done.iter().any(|done| done == operation) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("{operation} has not begun");
    }

    #[tokio::test]
    async fn work_goes_on_after_a_cancelled_request_and_keeps_others_away() {
        let service = service_on(FakeMachine::default());
        let machine = service.machine.clone();
        machine.state().waits_at = Some("check");
        {
            let call = stage(&service, stage_request(1));
            tokio::select! {
                result = call => panic!("the call has ended: {result:?}"),
                () = wait_for(&machine, "check") => {}
            }
            // Here the request is dropped, as when Kubernetes gives up.
        }
        machine.state().waits_at = None;
        for status in [
            stage(&service, stage_request(1)).await,
            publish(&service, publish_request(1, POD)).await,
            service
                .node_unstage_volume(Request::new(unstage_request()))
                .await
                .map(drop),
            service
                .node_expand_volume(Request::new(expand_request(1)))
                .await
                .map(drop),
        ] {
            assert_eq!(status.unwrap_err().code(), Code::Aborted);
        }
        assert_eq!(machine.done(), ["connect 1", "find-disk", "tune", "check"]);

        machine.go_on.notify_one();
        wait_for(&machine, "grow").await;
        assert_eq!(machine.shown_at(STAGING), Some((1, true)));
        // The volume is free again as soon as the work is done.
        for _attempt in 0..1000 {
            match stage(&service, stage_request(1)).await {
                Ok(()) => return,
                Err(status) => assert_eq!(status.code(), Code::Aborted),
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the volume is still locked");
    }

    #[tokio::test]
    async fn the_end_waits_for_the_work_of_a_cancelled_request() {
        let service = service_on(FakeMachine::default());
        let machine = service.machine.clone();
        let busy_volumes = service.busy_volumes();
        busy_volumes.wait_until_done().await;

        machine.state().waits_at = Some("check");
        tokio::select! {
            result = stage(&service, stage_request(1)) => panic!("the call has ended: {result:?}"),
            () = wait_for(&machine, "check") => {}
        }
        drop(service);
        let too_early =
            tokio::time::timeout(Duration::from_millis(100), busy_volumes.wait_until_done());
        too_early.await.unwrap_err();
        machine.go_on.notify_one();
        busy_volumes.wait_until_done().await;
        assert_eq!(machine.done().last().unwrap(), "grow");
    }

    #[tokio::test]
    async fn volume_is_free_again_after_an_error() {
        let service = service_on(FakeMachine::default());
        service.machine.state().fails_at = Some("connect");
        stage(&service, stage_request(1)).await.unwrap_err();
        service.machine.state().fails_at = None;
        stage(&service, stage_request(1)).await.unwrap();
    }

    #[tokio::test]
    async fn expanding_never_ends_with_a_code_that_stops_kubernetes() {
        let service = service_on(FakeMachine::with_volume(1, &[POD]));
        let expand = |required_bytes| {
            service.node_expand_volume(Request::new(expand_request(required_bytes)))
        };
        let new_size = i64::try_from(2 * GIBIBYTE).unwrap();
        let status = expand(new_size).await.unwrap_err();
        assert_eq!(status.code(), Code::Unavailable, "{status}");
        service.machine.state().mounted_read_only = true;
        let status = expand(new_size).await.unwrap_err();
        assert_eq!(status.code(), Code::Unavailable, "{status}");

        service.machine.state().mounted_read_only = false;
        service.machine.state().disk_bytes = 2 * GIBIBYTE;
        let answer = expand(new_size).await.unwrap().into_inner();
        assert_eq!(answer.capacity_bytes, new_size);
        assert_eq!(expand(-1).await.unwrap_err().code(), Code::InvalidArgument);

        // Somebody has given the volume up with `node abandon`, and a pod still runs.
        let service = service_on(FakeMachine::default());
        let request = Request::new(expand_request(new_size));
        let status = service.node_expand_volume(request).await.unwrap_err();
        assert_eq!(status.code(), Code::Unavailable, "{status}");
    }

    #[tokio::test]
    async fn statistics_and_growth_need_a_mounted_volume() {
        let service = service_on(FakeMachine::with_volume(1, &[POD]));
        let volume = VOLUME.to_string();
        for (volume_id, path, code) in [
            ("", POD, Code::InvalidArgument),
            (volume.as_str(), "", Code::InvalidArgument),
            // csi-sanity asks with these three.
            (volume.as_str(), "some/path", Code::NotFound),
            ("fake-vol-id", "some/path", Code::NotFound),
            ("fake-vol-id", "", Code::InvalidArgument),
        ] {
            let statistics = NodeGetVolumeStatsRequest {
                volume_id: volume_id.to_string(),
                volume_path: path.to_string(),
                ..NodeGetVolumeStatsRequest::default()
            };
            let status = service
                .node_get_volume_stats(Request::new(statistics))
                .await;
            assert_eq!(status.unwrap_err().code(), code, "{volume_id} {path}");
            let growth = NodeExpandVolumeRequest {
                volume_id: volume_id.to_string(),
                volume_path: path.to_string(),
                ..NodeExpandVolumeRequest::default()
            };
            let status = service.node_expand_volume(Request::new(growth)).await;
            assert_eq!(status.unwrap_err().code(), code, "{volume_id} {path}");
        }

        let statistics = |path: &str| {
            service.node_get_volume_stats(Request::new(NodeGetVolumeStatsRequest {
                volume_id: volume.clone(),
                volume_path: path.to_string(),
                ..NodeGetVolumeStatsRequest::default()
            }))
        };
        let status = statistics(OTHER_POD).await.unwrap_err();
        assert_eq!(status.code(), Code::NotFound, "{status}");
        let answer = statistics(POD).await;
        let usage = answer.unwrap().into_inner().usage;
        let units: Vec<Unit> = usage.iter().map(VolumeUsage::unit).collect();
        assert_eq!(units, [Unit::Bytes, Unit::Inodes]);
        assert!(usage[0].total > 0 && usage[0].used + usage[0].available <= usage[0].total);
    }

    /// Also if the other field names no volume of this driver, as in csi-sanity.
    #[tokio::test]
    async fn taking_a_volume_away_needs_its_id_and_its_path() {
        let service = service_on(FakeMachine::with_volume(1, &[POD]));
        let volume = VOLUME.to_string();
        for (volume_id, path, code) in [
            ("", POD, Code::InvalidArgument),
            (volume.as_str(), "", Code::InvalidArgument),
            ("fake-vol-id", "", Code::InvalidArgument),
            ("fake-vol-id", POD, Code::NotFound),
        ] {
            let unpublish = NodeUnpublishVolumeRequest {
                volume_id: volume_id.to_string(),
                target_path: path.to_string(),
            };
            let status = service.node_unpublish_volume(Request::new(unpublish)).await;
            assert_eq!(status.unwrap_err().code(), code, "{volume_id} {path}");
            let unstage = NodeUnstageVolumeRequest {
                volume_id: volume_id.to_string(),
                staging_target_path: path.to_string(),
            };
            let status = service.node_unstage_volume(Request::new(unstage)).await;
            assert_eq!(status.unwrap_err().code(), code, "{volume_id} {path}");
        }
        assert_eq!(service.machine.done(), [""; 0]);
    }

    #[tokio::test]
    async fn node_says_who_it_is_and_what_it_can_do() {
        let service = service_on(FakeMachine::default());
        let info = service
            .node_get_info(Request::new(NodeGetInfoRequest {}))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(info.node_id, "node-1");
        assert_eq!(info.max_volumes_per_node, 64);
        let capabilities = service
            .node_get_capabilities(Request::new(NodeGetCapabilitiesRequest {}))
            .await
            .unwrap()
            .into_inner()
            .capabilities;
        let names: Vec<&str> = capabilities
            .iter()
            .map(|capability| match &capability.r#type {
                Some(Type::Rpc(rpc)) => rpc.r#type().as_str_name(),
                None => "",
            })
            .collect();
        assert_eq!(
            names,
            [
                "STAGE_UNSTAGE_VOLUME",
                "GET_VOLUME_STATS",
                "EXPAND_VOLUME",
                "SINGLE_NODE_MULTI_WRITER",
                "VOLUME_MOUNT_GROUP"
            ]
        );
    }
}
