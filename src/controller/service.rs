//! The CSI controller service.

use std::time::Instant;

use tonic::{Code, Request, Response, Status};

use super::agent_client::AgentClient;
use super::requirements::{
    capacity, check_capabilities, check_capability, claim, missing, size_to_request,
};
use crate::names::VolumeId;
use crate::proto::agent;
use crate::proto::csi::controller_server::Controller;
use crate::proto::csi::controller_service_capability::{Rpc, Type, rpc};
use crate::proto::csi::list_volumes_response::{Entry, VolumeStatus};
use crate::proto::csi::validate_volume_capabilities_response::Confirmed;
use crate::proto::csi::{
    CapacityRange, ControllerExpandVolumeRequest, ControllerExpandVolumeResponse,
    ControllerGetCapabilitiesRequest, ControllerGetCapabilitiesResponse,
    ControllerPublishVolumeRequest, ControllerPublishVolumeResponse, ControllerServiceCapability,
    ControllerUnpublishVolumeRequest, ControllerUnpublishVolumeResponse, CreateVolumeRequest,
    CreateVolumeResponse, DeleteVolumeRequest, DeleteVolumeResponse, ListVolumesRequest,
    ListVolumesResponse, ValidateVolumeCapabilitiesRequest, ValidateVolumeCapabilitiesResponse,
    Volume,
};
use crate::publish_context::PublishContext;

const CAPABILITIES: [rpc::Type; 6] = [
    rpc::Type::CreateDeleteVolume,
    rpc::Type::PublishUnpublishVolume,
    rpc::Type::ListVolumes,
    rpc::Type::ListVolumesPublishedNodes,
    rpc::Type::ExpandVolume,
    rpc::Type::SingleNodeMultiWriter,
];

pub struct ControllerService {
    agent: AgentClient,
}

#[tonic::async_trait]
impl Controller for ControllerService {
    async fn create_volume(
        &self,
        request: Request<CreateVolumeRequest>,
    ) -> Result<Response<CreateVolumeResponse>, Status> {
        let request = request.into_inner();
        let mut call = CallLog::start("CreateVolume");
        call.name.clone_from(&request.name);
        let result = self.create(request).await;
        if let Ok(volume) = &result {
            call.volume.clone_from(&volume.volume_id);
        }
        call.finish(result.map(|volume| CreateVolumeResponse {
            volume: Some(volume),
        }))
    }

    async fn delete_volume(
        &self,
        request: Request<DeleteVolumeRequest>,
    ) -> Result<Response<DeleteVolumeResponse>, Status> {
        let request = request.into_inner();
        let mut call = CallLog::start("DeleteVolume");
        call.volume.clone_from(&request.volume_id);
        let result = self.delete(&request).await;
        call.finish(unknown_is_done(result).map(|()| DeleteVolumeResponse {}))
    }

    async fn controller_publish_volume(
        &self,
        request: Request<ControllerPublishVolumeRequest>,
    ) -> Result<Response<ControllerPublishVolumeResponse>, Status> {
        let request = request.into_inner();
        let mut call = CallLog::start("ControllerPublishVolume");
        call.volume.clone_from(&request.volume_id);
        call.node.clone_from(&request.node_id);
        call.finish(self.publish(&request).await)
    }

    async fn controller_unpublish_volume(
        &self,
        request: Request<ControllerUnpublishVolumeRequest>,
    ) -> Result<Response<ControllerUnpublishVolumeResponse>, Status> {
        let request = request.into_inner();
        let mut call = CallLog::start("ControllerUnpublishVolume");
        call.volume.clone_from(&request.volume_id);
        call.node.clone_from(&request.node_id);
        let result = self.unpublish(&request).await;
        call.finish(unknown_is_done(result).map(|()| ControllerUnpublishVolumeResponse {}))
    }

    async fn validate_volume_capabilities(
        &self,
        request: Request<ValidateVolumeCapabilitiesRequest>,
    ) -> Result<Response<ValidateVolumeCapabilitiesResponse>, Status> {
        let request = request.into_inner();
        let mut call = CallLog::start("ValidateVolumeCapabilities");
        call.volume.clone_from(&request.volume_id);
        call.finish(self.validate(request).await)
    }

    async fn list_volumes(
        &self,
        request: Request<ListVolumesRequest>,
    ) -> Result<Response<ListVolumesResponse>, Status> {
        let call = CallLog::start("ListVolumes");
        call.finish(self.list(&request.into_inner()).await)
    }

    async fn controller_get_capabilities(
        &self,
        _request: Request<ControllerGetCapabilitiesRequest>,
    ) -> Result<Response<ControllerGetCapabilitiesResponse>, Status> {
        let capabilities = CAPABILITIES
            .map(|capability| ControllerServiceCapability {
                r#type: Some(Type::Rpc(Rpc {
                    r#type: capability.into(),
                })),
            })
            .to_vec();
        Ok(Response::new(ControllerGetCapabilitiesResponse {
            capabilities,
        }))
    }

    async fn controller_expand_volume(
        &self,
        request: Request<ControllerExpandVolumeRequest>,
    ) -> Result<Response<ControllerExpandVolumeResponse>, Status> {
        let request = request.into_inner();
        let mut call = CallLog::start("ControllerExpandVolume");
        call.volume.clone_from(&request.volume_id);
        call.finish(self.expand(&request).await)
    }
}

impl ControllerService {
    pub fn new(agent: AgentClient) -> Self {
        Self { agent }
    }

    async fn create(&self, request: CreateVolumeRequest) -> Result<Volume, Status> {
        require(&request.name, "name")?;
        check_capabilities(&request.volume_capabilities)?;
        let claim = claim(&request.parameters)?;
        if !request.mutable_parameters.is_empty() {
            return Err(Status::invalid_argument(
                "VolumeAttributesClass parameters are not supported",
            ));
        }
        if request.volume_content_source.is_some() {
            return Err(Status::invalid_argument(
                "a volume cannot be created from a snapshot or from another volume",
            ));
        }
        if request.accessibility_requirements.is_some() {
            return Err(Status::invalid_argument("topology is not supported"));
        }
        // Without a wish we create the smallest volume, because the agent reserves all of its space.
        let range = request.capacity_range.unwrap_or_default();
        let volume = self
            .agent
            .create_volume(agent::CreateVolumeRequest {
                name: request.name,
                size_bytes: size_to_request(&range)?,
                claim_namespace: claim.namespace,
                claim_name: claim.name,
            })
            .await?;
        csi_volume(volume, &range)
    }

    async fn delete(&self, request: &DeleteVolumeRequest) -> Result<(), Status> {
        let volume = volume_id(&request.volume_id)?;
        self.agent.delete_volume(volume).await
    }

    async fn publish(
        &self,
        request: &ControllerPublishVolumeRequest,
    ) -> Result<ControllerPublishVolumeResponse, Status> {
        require(&request.node_id, "node ID")?;
        let capability = request.volume_capability.as_ref();
        check_capability(capability.ok_or_else(|| missing("volume capability"))?)?;
        if request.readonly {
            return Err(Status::invalid_argument(
                "read-only attachments are not supported",
            ));
        }
        let volume = volume_id(&request.volume_id)?;
        let attachment = self
            .agent
            .attach(volume, &request.node_id)
            .await
            // Here, CSI's "resource exhausted" means that the node cannot take another volume, and the kubelet
            // rejects the pod.
            .map_err(|status| replace_code(status, Code::ResourceExhausted, Code::Internal))?;
        let publish_context = PublishContext::from_attachment(&attachment)
            .map_err(|error| Status::internal(format!("cannot use the agent's answer: {error}")))?;
        Ok(ControllerPublishVolumeResponse {
            publish_context: publish_context.to_map(),
        })
    }

    async fn unpublish(&self, request: &ControllerUnpublishVolumeRequest) -> Result<(), Status> {
        let volume = volume_id(&request.volume_id)?;
        self.agent.detach(volume, &request.node_id).await
    }

    async fn validate(
        &self,
        request: ValidateVolumeCapabilitiesRequest,
    ) -> Result<ValidateVolumeCapabilitiesResponse, Status> {
        let volume = volume_id(&request.volume_id)?.to_string();
        if request.volume_capabilities.is_empty() {
            return Err(missing("volume capability"));
        }
        let volumes = self.agent.list_volumes().await?;
        if !volumes.iter().any(|existing| existing.volume_id == volume) {
            return Err(no_such_volume(&volume));
        }
        let supported = check_capabilities(&request.volume_capabilities)
            .and_then(|()| claim(&request.parameters).map(drop));
        Ok(match supported {
            Ok(()) => ValidateVolumeCapabilitiesResponse {
                confirmed: Some(Confirmed {
                    volume_context: request.volume_context,
                    volume_capabilities: request.volume_capabilities,
                    parameters: request.parameters,
                    // Not confirmed, because this driver knows none.
                    mutable_parameters: Default::default(),
                }),
                message: String::new(),
            },
            Err(status) => ValidateVolumeCapabilitiesResponse {
                confirmed: None,
                message: status.message().to_string(),
            },
        })
    }

    /// Fails while the agent does not know its volumes, because Kubernetes takes a volume that is missing in the
    /// answer for detached.
    ///
    /// The pages are sorted by volume ID. A token is the ID of the last volume of the page before.
    async fn list(&self, request: &ListVolumesRequest) -> Result<ListVolumesResponse, Status> {
        let page_size = match usize::try_from(request.max_entries) {
            Ok(0) => usize::MAX,
            Ok(max_entries) => max_entries,
            Err(_negative) => {
                return Err(Status::invalid_argument(
                    "the number of entries cannot be negative",
                ));
            }
        };
        let token = &request.starting_token;
        if !token.is_empty() && token.parse::<VolumeId>().is_err() {
            return Err(Status::aborted(format!(
                "{token:?} is not a token of this driver: start again without one"
            )));
        }

        let mut volumes = self.agent.list_volumes().await?;
        volumes.retain(|volume| volume.volume_id > *token);
        volumes.sort_by(|left, right| left.volume_id.cmp(&right.volume_id));
        let has_more = volumes.len() > page_size;
        volumes.truncate(page_size);
        let next_token = match volumes.last() {
            Some(last) if has_more => last.volume_id.clone(),
            Some(_) | None => String::new(),
        };
        Ok(ListVolumesResponse {
            entries: volumes.into_iter().map(entry).collect(),
            next_token,
        })
    }

    async fn expand(
        &self,
        request: &ControllerExpandVolumeRequest,
    ) -> Result<ControllerExpandVolumeResponse, Status> {
        let volume = volume_id(&request.volume_id)?;
        let range = request
            .capacity_range
            .filter(|range| *range != CapacityRange::default())
            .ok_or_else(|| missing("capacity range"))?;
        if let Some(capability) = &request.volume_capability {
            check_capability(capability)?;
        }
        let expanded = self
            .agent
            .expand_volume(volume, size_to_request(&range)?)
            .await
            // After "resource exhausted", the resizer takes the operation for still running and no longer lets
            // the user ask for less. The agent has undone it, and "out of range" says so.
            .map_err(|status| replace_code(status, Code::ResourceExhausted, Code::OutOfRange))
            // Here, CSI's "failed precondition" means that the driver cannot expand a volume in use, and the
            // resizer does not call again while a pod uses the claim. "Internal" is final too, but repeated.
            .map_err(|status| replace_code(status, Code::FailedPrecondition, Code::Internal))?;
        Ok(ControllerExpandVolumeResponse {
            capacity_bytes: capacity(expanded.size_bytes, &range)?,
            // The node has to grow the file system.
            node_expansion_required: true,
        })
    }
}

fn require(value: &str, name: &str) -> Result<(), Status> {
    if value.is_empty() {
        return Err(missing(name));
    }
    Ok(())
}

/// An ID that this driver would not write belongs to no volume.
fn volume_id(text: &str) -> Result<VolumeId, Status> {
    require(text, "volume ID")?;
    text.parse().map_err(|_invalid| no_such_volume(text))
}

fn no_such_volume(volume_id: &str) -> Status {
    Status::not_found(format!("there is no volume {volume_id:?}"))
}

/// Nothing is left to do for a volume that does not exist.
fn unknown_is_done(result: Result<(), Status>) -> Result<(), Status> {
    match result {
        Err(status) if status.code() == Code::NotFound => Ok(()),
        Ok(()) | Err(_) => result,
    }
}

fn replace_code(status: Status, code: Code, replacement: Code) -> Status {
    if status.code() == code {
        return Status::new(replacement, status.message());
    }
    status
}

fn csi_volume(volume: agent::Volume, range: &CapacityRange) -> Result<Volume, Status> {
    Ok(Volume {
        capacity_bytes: capacity(volume.size_bytes, range)?,
        volume_id: volume.volume_id,
        ..Volume::default()
    })
}

/// Never an error: one volume must not keep Kubernetes from attaching all others again after a NAS restart.
fn entry(volume: agent::Volume) -> Entry {
    let damaged = !volume.error.is_empty();
    if damaged {
        // Kubernetes then asks to attach the volume, and shows the agent's refusal to the user.
        tracing::warn!(
            volume = volume.volume_id,
            reason = volume.error,
            "the agent cannot read the record of a volume, so it is listed without a node"
        );
    }
    let published_node = Some(volume.reported_node).filter(|node| !damaged && !node.is_empty());
    Entry {
        volume: Some(Volume {
            volume_id: volume.volume_id,
            // 0 means unknown.
            capacity_bytes: i64::try_from(volume.size_bytes).unwrap_or(0),
            ..Volume::default()
        }),
        // Always present, also without a node: the attacher skips volumes that have no status.
        status: Some(VolumeStatus {
            published_node_ids: published_node.into_iter().collect(),
        }),
    }
}

/// Writes one line to the log when a call ends. Never give it a whole request, because of the secrets in it.
struct CallLog {
    call: &'static str,
    /// Only for `CreateVolume`, which has no ID before it succeeds.
    name: String,
    volume: String,
    node: String,
    started: Instant,
}

impl CallLog {
    fn start(call: &'static str) -> Self {
        Self {
            call,
            name: String::new(),
            volume: String::new(),
            node: String::new(),
            started: Instant::now(),
        }
    }

    fn finish<Answer>(self, result: Result<Answer, Status>) -> Result<Response<Answer>, Status> {
        let known = |text: String| Some(text).filter(|text| !text.is_empty());
        let (name, volume, node) = (known(self.name), known(self.volume), known(self.node));
        let duration_ms = self.started.elapsed().as_millis();
        match &result {
            Ok(_) => tracing::info!(name, volume, node, duration_ms, "{} succeeded", self.call),
            Err(status) => tracing::warn!(
                name,
                volume,
                node,
                duration_ms,
                code = ?status.code(),
                reason = status.message(),
                "{} failed",
                self.call
            ),
        }
        result.map(Response::new)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use super::*;
    use crate::controller::fake_agent::{INSTANCE, ReservedAddress, RunningAgent, client_of};
    use crate::controller::test_log;
    use crate::names;
    use crate::proto::csi::volume_capability::{
        AccessMode, AccessType, BlockVolume, MountVolume, access_mode::Mode,
    };
    use crate::proto::csi::{TopologyRequirement, VolumeCapability, VolumeContentSource};

    const MEBIBYTE: i64 = 1024 * 1024;

    /// Calls the controller as the Kubernetes sidecars do.
    struct Sidecars(ControllerService);

    impl Sidecars {
        async fn create(&self, request: CreateVolumeRequest) -> Result<Volume, Status> {
            let response = self.0.create_volume(Request::new(request)).await?;
            Ok(response.into_inner().volume.unwrap())
        }

        /// Creates a volume of 100 MiB and returns its ID.
        async fn create_example(&self, name: &str) -> String {
            self.create(creation(name)).await.unwrap().volume_id
        }

        async fn delete(&self, volume_id: &str) -> Result<(), Status> {
            let request = DeleteVolumeRequest {
                volume_id: volume_id.to_string(),
                ..DeleteVolumeRequest::default()
            };
            self.0.delete_volume(Request::new(request)).await.map(drop)
        }

        async fn publish(
            &self,
            request: ControllerPublishVolumeRequest,
        ) -> Result<HashMap<String, String>, Status> {
            let request = Request::new(request);
            let response = self.0.controller_publish_volume(request).await?;
            Ok(response.into_inner().publish_context)
        }

        async fn unpublish(&self, volume_id: &str, node_id: &str) -> Result<(), Status> {
            let request = Request::new(ControllerUnpublishVolumeRequest {
                volume_id: volume_id.to_string(),
                node_id: node_id.to_string(),
                ..ControllerUnpublishVolumeRequest::default()
            });
            let response = self.0.controller_unpublish_volume(request).await;
            response.map(drop)
        }

        async fn expand(
            &self,
            request: ControllerExpandVolumeRequest,
        ) -> Result<ControllerExpandVolumeResponse, Status> {
            let request = Request::new(request);
            let response = self.0.controller_expand_volume(request).await;
            response.map(Response::into_inner)
        }

        async fn validate(
            &self,
            request: ValidateVolumeCapabilitiesRequest,
        ) -> Result<ValidateVolumeCapabilitiesResponse, Status> {
            let request = Request::new(request);
            let response = self.0.validate_volume_capabilities(request).await;
            response.map(Response::into_inner)
        }

        async fn list(&self, max_entries: i32, token: &str) -> Result<ListVolumesResponse, Status> {
            let request = Request::new(ListVolumesRequest {
                max_entries,
                starting_token: token.to_string(),
            });
            self.0.list_volumes(request).await.map(Response::into_inner)
        }

        /// What the four calls that name a capability answer to this one.
        async fn answers_to(&self, capability: VolumeCapability) -> [Result<(), Status>; 4] {
            let volume = self.create_example("capabilities").await;
            let create = CreateVolumeRequest {
                volume_capabilities: vec![usual_capability(), capability.clone()],
                ..creation("capabilities")
            };
            let publish = ControllerPublishVolumeRequest {
                volume_capability: Some(capability.clone()),
                ..publication(&volume, "node-1")
            };
            let expand = ControllerExpandVolumeRequest {
                volume_capability: Some(capability.clone()),
                ..expansion(&volume, range(MEBIBYTE, 0))
            };
            let validate = validation(&volume, vec![usual_capability(), capability]);
            let validated = self.validate(validate).await.unwrap();
            [
                self.create(create).await.map(drop),
                self.publish(publish).await.map(drop),
                self.expand(expand).await.map(drop),
                match validated.confirmed {
                    Some(_) => Ok(()),
                    None => Err(Status::invalid_argument(validated.message)),
                },
            ]
        }

        async fn assert_refused(&self, capability: VolumeCapability, expected_text: &str) {
            for answer in self.answers_to(capability).await {
                let status = assert_code(answer, Code::InvalidArgument);
                assert!(status.message().contains(expected_text), "{status}");
            }
        }
    }

    async fn start() -> (RunningAgent, Sidecars) {
        let running = RunningAgent::start().await;
        let sidecars = Sidecars(ControllerService::new(running.client()));
        (running, sidecars)
    }

    fn assert_code<Answer>(answer: Result<Answer, Status>, expected: Code) -> Status {
        let status = answer.map(drop).unwrap_err();
        assert_eq!(status.code(), expected, "{status}");
        assert!(!status.message().is_empty());
        status
    }

    fn text_map(entries: &[(&str, &str)]) -> HashMap<String, String> {
        let entries = entries.iter();
        entries
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    fn capability(access_type: AccessType, mode: Mode) -> VolumeCapability {
        VolumeCapability {
            access_mode: Some(AccessMode { mode: mode.into() }),
            access_type: Some(access_type),
        }
    }

    fn mounted_as(fs_type: &str) -> AccessType {
        AccessType::Mount(MountVolume {
            fs_type: fs_type.to_string(),
            ..MountVolume::default()
        })
    }

    fn usual_capability() -> VolumeCapability {
        capability(mounted_as("ext4"), Mode::SingleNodeWriter)
    }

    fn range(required_bytes: i64, limit_bytes: i64) -> Option<CapacityRange> {
        Some(CapacityRange {
            required_bytes,
            limit_bytes,
        })
    }

    fn creation(name: &str) -> CreateVolumeRequest {
        CreateVolumeRequest {
            name: name.to_string(),
            capacity_range: range(100 * MEBIBYTE, 0),
            volume_capabilities: vec![usual_capability()],
            ..CreateVolumeRequest::default()
        }
    }

    fn publication(volume_id: &str, node_id: &str) -> ControllerPublishVolumeRequest {
        ControllerPublishVolumeRequest {
            volume_id: volume_id.to_string(),
            node_id: node_id.to_string(),
            volume_capability: Some(usual_capability()),
            ..ControllerPublishVolumeRequest::default()
        }
    }

    fn expansion(
        volume_id: &str,
        capacity_range: Option<CapacityRange>,
    ) -> ControllerExpandVolumeRequest {
        ControllerExpandVolumeRequest {
            volume_id: volume_id.to_string(),
            capacity_range,
            ..ControllerExpandVolumeRequest::default()
        }
    }

    fn validation(
        volume_id: &str,
        volume_capabilities: Vec<VolumeCapability>,
    ) -> ValidateVolumeCapabilitiesRequest {
        ValidateVolumeCapabilitiesRequest {
            volume_id: volume_id.to_string(),
            volume_capabilities,
            ..ValidateVolumeCapabilitiesRequest::default()
        }
    }

    fn nodes_by_volume(entries: Vec<Entry>) -> BTreeMap<String, Vec<String>> {
        let nodes = entries.into_iter().map(|entry| {
            // Always there: the attacher skips volumes that have no status.
            let status = entry.status.unwrap();
            (entry.volume.unwrap().volume_id, status.published_node_ids)
        });
        nodes.collect()
    }

    /// The ID of a volume that nobody has created, and a text that is no ID of this driver.
    fn unknown_volumes() -> [String; 2] {
        let never_created = names::volume_id(INSTANCE, "never created");
        [never_created.to_string(), "not-one-of-our-ids".to_string()]
    }

    #[tokio::test]
    async fn capabilities_are_those_of_the_design() {
        let (_running, sidecars) = start().await;
        let request = Request::new(ControllerGetCapabilitiesRequest {});
        let response = sidecars.0.controller_get_capabilities(request).await;
        let offered = response.unwrap().into_inner().capabilities;
        let offered = offered.iter().map(|capability| match &capability.r#type {
            Some(Type::Rpc(rpc)) => rpc.r#type(),
            None => panic!("a capability without a type"),
        });
        assert_eq!(
            offered.collect::<Vec<_>>(),
            [
                rpc::Type::CreateDeleteVolume,
                rpc::Type::PublishUnpublishVolume,
                rpc::Type::ListVolumes,
                rpc::Type::ListVolumesPublishedNodes,
                rpc::Type::ExpandVolume,
                rpc::Type::SingleNodeMultiWriter,
            ]
        );
    }

    #[tokio::test]
    async fn raw_block_and_unknown_fs_are_refused_clearly() {
        let (_running, sidecars) = start().await;
        let raw_block = capability(AccessType::Block(BlockVolume {}), Mode::SingleNodeWriter);
        sidecars.assert_refused(raw_block, "raw block").await;
        let xfs = capability(mounted_as("xfs"), Mode::SingleNodeWriter);
        sidecars.assert_refused(xfs, "\"xfs\"").await;
        let neither = VolumeCapability {
            access_type: None,
            ..usual_capability()
        };
        sidecars.assert_refused(neither, "access type").await;
    }

    #[tokio::test]
    async fn multi_node_modes_are_refused() {
        let (_running, sidecars) = start().await;
        for mode in [
            Mode::MultiNodeReaderOnly,
            Mode::MultiNodeSingleWriter,
            Mode::MultiNodeMultiWriter,
            Mode::SingleNodeReaderOnly,
        ] {
            let refused = capability(mounted_as("ext4"), mode);
            sidecars.assert_refused(refused, mode.as_str_name()).await;
        }
        let without_mode = VolumeCapability {
            access_mode: None,
            ..usual_capability()
        };
        sidecars.assert_refused(without_mode, "access mode").await;
    }

    #[tokio::test]
    async fn single_node_modes_with_ext4_are_accepted() {
        let (_running, sidecars) = start().await;
        for mode in [
            Mode::SingleNodeWriter,
            Mode::SingleNodeSingleWriter,
            Mode::SingleNodeMultiWriter,
        ] {
            for fs_type in ["", "ext4"] {
                let accepted = capability(mounted_as(fs_type), mode);
                for answer in sidecars.answers_to(accepted).await {
                    answer.unwrap();
                }
            }
        }
    }

    /// Kubernetes would take every volume that is missing in the answer for detached.
    #[tokio::test]
    async fn list_volumes_fails_when_the_agent_is_unreachable_or_loading() {
        let nas = ReservedAddress::new();
        let unreachable = Sidecars(ControllerService::new(client_of(nas.address())));
        assert_code(unreachable.list(0, "").await, Code::Unavailable);

        let (running, sidecars) = start().await;
        sidecars.create_example("pvc-1").await;
        let loading = Status::unavailable("the agent is still loading");
        running.agent.refuse(loading.clone());
        let status = assert_code(sidecars.list(0, "").await, Code::Unavailable);
        assert_eq!(status.message(), loading.message());
    }

    /// Otherwise one damaged record would keep Kubernetes from attaching all others again after a NAS restart.
    #[tokio::test]
    async fn list_volumes_keeps_a_damaged_volume_without_a_node() {
        let (running, sidecars) = start().await;
        let damaged = sidecars.create_example("damaged").await;
        let attached = sidecars.create_example("attached").await;
        let detached = sidecars.create_example("detached").await;
        for volume in [&damaged, &attached] {
            running.agent.change_volume(volume, |volume| {
                volume.reported_node = "node-1".to_string();
            });
        }
        running.agent.change_volume(&damaged, |volume| {
            volume.error = "volume.json is empty".to_string();
        });

        let expected = BTreeMap::from([
            (damaged.clone(), vec![]),
            (attached, vec!["node-1".to_string()]),
            (detached, vec![]),
        ]);
        let response = sidecars.list(0, "").await.unwrap();
        assert_eq!(nodes_by_volume(response.entries), expected);
        // Also page by page, as the attacher may ask.
        let mut entries = Vec::new();
        let mut token = String::new();
        for _page in 0..expected.len() {
            let response = sidecars.list(1, &token).await.unwrap();
            entries.extend(response.entries);
            token = response.next_token;
        }
        assert_eq!(token, "");
        assert_eq!(nodes_by_volume(entries), expected);

        let warnings = test_log::lines_with(&damaged);
        let warnings = warnings.iter().filter(|line| line.contains("WARN"));
        let warnings: Vec<&String> = warnings.collect();
        // One for each answer that contains the volume.
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        for warning in warnings {
            assert!(warning.contains("volume.json is empty"), "{warning}");
        }
    }

    /// The agent can read a damaged record whose size is some other number, and then reports no error.
    #[tokio::test]
    async fn list_volumes_works_with_a_size_that_csi_cannot_express() {
        let (running, sidecars) = start().await;
        let volume = sidecars.create_example("pvc-1").await;
        running.agent.change_volume(&volume, |volume| {
            volume.size_bytes = u64::MAX;
            volume.reported_node = "node-1".to_string();
        });
        let entries = sidecars.list(0, "").await.unwrap().entries;
        // CSI's value for an unknown size.
        assert_eq!(entries[0].volume.as_ref().unwrap().capacity_bytes, 0);
        let expected = BTreeMap::from([(volume, vec!["node-1".to_string()])]);
        assert_eq!(nodes_by_volume(entries), expected);
    }

    #[tokio::test]
    async fn list_volumes_pages_with_tokens() {
        let (_running, sidecars) = start().await;
        let mut created = Vec::new();
        for number in 0..5 {
            created.push(sidecars.create_example(&format!("pvc-{number}")).await);
        }
        created.sort();
        let page = async |max_entries, token: &str| {
            let response = sidecars.list(max_entries, token).await.unwrap();
            let entries = response.entries.into_iter();
            let volume_ids: Vec<String> = entries
                .map(|entry| entry.volume.unwrap().volume_id)
                .collect();
            (volume_ids, response.next_token)
        };

        assert_eq!(page(0, "").await, (created.clone(), String::new()));
        assert_eq!(page(5, "").await, (created.clone(), String::new()));

        let (volume_ids, token) = page(2, "").await;
        assert_eq!(volume_ids, created[0..2]);
        // The next page follows even if the last volume of this one is gone.
        sidecars.delete(&created[1]).await.unwrap();
        let (volume_ids, token) = page(2, &token).await;
        assert_eq!(volume_ids, created[2..4]);
        let last_page = page(2, &token).await;
        assert_eq!(last_page, (created[4..].to_vec(), String::new()));

        // CSI wants this code. The caller then starts again from the first page.
        assert_code(sidecars.list(2, "invalid-token").await, Code::Aborted);
        assert_code(sidecars.list(-1, "").await, Code::InvalidArgument);
    }

    /// The attacher attaches again what is not reported as attached.
    #[tokio::test]
    async fn list_volumes_reports_only_the_reported_node() {
        let (running, sidecars) = start().await;
        let volume = sidecars.create_example("pvc-1").await;
        let request = publication(&volume, "node-1");
        sidecars.publish(request).await.unwrap();
        for (reported_node, expected) in [("", vec![]), ("node-1", vec!["node-1".to_string()])] {
            running.agent.change_volume(&volume, |volume| {
                volume.reported_node = reported_node.to_string();
            });
            let response = sidecars.list(0, "").await.unwrap();
            let expected_entry = Entry {
                volume: Some(Volume {
                    volume_id: volume.clone(),
                    capacity_bytes: 100 * MEBIBYTE,
                    ..Volume::default()
                }),
                // Always there: the attacher skips volumes that have no status.
                status: Some(VolumeStatus {
                    published_node_ids: expected,
                }),
            };
            assert_eq!(response.entries, [expected_entry]);
        }
    }

    #[tokio::test]
    async fn unpublish_of_unknown_volume_succeeds() {
        let (_running, sidecars) = start().await;
        for volume in unknown_volumes() {
            sidecars.unpublish(&volume, "node-1").await.unwrap();
        }
    }

    #[tokio::test]
    async fn delete_of_unknown_volume_succeeds() {
        let (_running, sidecars) = start().await;
        for volume in unknown_volumes() {
            sidecars.delete(&volume).await.unwrap();
        }
    }

    #[tokio::test]
    async fn other_calls_for_an_unknown_volume_answer_not_found() {
        let (_running, sidecars) = start().await;
        for volume in unknown_volumes() {
            let published = sidecars.publish(publication(&volume, "node-1")).await;
            assert_code(published, Code::NotFound);
            let expanded = sidecars.expand(expansion(&volume, range(MEBIBYTE, 0)));
            assert_code(expanded.await, Code::NotFound);
            let validated = sidecars.validate(validation(&volume, vec![usual_capability()]));
            assert_code(validated.await, Code::NotFound);
        }
    }

    #[tokio::test]
    async fn publish_context_has_every_key() {
        let (_running, sidecars) = start().await;
        let volume = sidecars.create_example("pvc-1").await;
        let request = publication(&volume, "node-1");
        let publish_context = sidecars.publish(request).await.unwrap();
        let subsystem =
            format!("nqn.2026-12.de.huenix.ugreen-csi:{INSTANCE}:{volume}:1:00000000000000ab");
        let expected = text_map(&[
            ("generation", "1"),
            ("transport", "nvme-tcp"),
            ("address", "192.0.2.10"),
            ("port", "4420"),
            ("subsystemNqn", &subsystem),
            ("volumeUuid", &volume),
            (
                "hostNqn",
                "nqn.2014-08.org.nvmexpress:uuid:c234805b-4028-5763-8f59-1df05c961707",
            ),
            ("hostId", "c234805b-4028-5763-8f59-1df05c961707"),
        ]);
        assert_eq!(publish_context, expected);
    }

    #[tokio::test]
    async fn volume_moves_only_after_it_was_unpublished() {
        let (_running, sidecars) = start().await;
        let volume = sidecars.create_example("pvc-1").await;
        let publish = async |node| sidecars.publish(publication(&volume, node)).await;
        let unpublish = async |node| sidecars.unpublish(&volume, node).await;

        publish("node-1").await.unwrap();
        let refused = assert_code(publish("node-2").await, Code::FailedPrecondition);
        assert!(refused.message().contains("node-1"), "{refused}");
        assert_code(sidecars.delete(&volume).await, Code::FailedPrecondition);

        // Kubernetes sends such calls. They must not cut off the node that holds the volume.
        unpublish("node-2").await.unwrap();
        assert_code(publish("node-2").await, Code::FailedPrecondition);
        unpublish("node-1").await.unwrap();
        publish("node-2").await.unwrap();
        // Without a node: from whichever node holds it.
        unpublish("").await.unwrap();
        publish("node-1").await.unwrap();
    }

    #[tokio::test]
    async fn create_without_claim_metadata_works() {
        let (running, sidecars) = start().await;
        let volume = sidecars.create_example("pvc-1").await;
        assert_eq!(volume, names::volume_id(INSTANCE, "pvc-1").to_string());
        let received = running.agent.last_creation();
        assert_eq!(received.name, "pvc-1");
        assert_eq!(received.claim_namespace, "");
        assert_eq!(received.claim_name, "");
    }

    #[tokio::test]
    async fn claim_metadata_reaches_the_agent() {
        let (running, sidecars) = start().await;
        let request = CreateVolumeRequest {
            parameters: text_map(&[
                ("csi.storage.k8s.io/pvc/name", "data"),
                ("csi.storage.k8s.io/pvc/namespace", "databases"),
                ("csi.storage.k8s.io/pv/name", "pvc-1"),
            ]),
            ..creation("pvc-1")
        };
        sidecars.create(request).await.unwrap();
        let received = running.agent.last_creation();
        assert_eq!(received.claim_namespace, "databases");
        assert_eq!(received.claim_name, "data");
    }

    #[tokio::test]
    async fn unknown_storage_class_parameter_is_refused() {
        let (_running, sidecars) = start().await;
        let parameters = text_map(&[("compression", "on")]);
        let create = CreateVolumeRequest {
            parameters: parameters.clone(),
            ..creation("pvc-1")
        };
        let refused = assert_code(sidecars.create(create).await, Code::InvalidArgument);
        assert!(refused.message().contains("\"compression\""), "{refused}");

        let volume = sidecars.create_example("pvc-1").await;
        let validate = ValidateVolumeCapabilitiesRequest {
            parameters,
            ..validation(&volume, vec![usual_capability()])
        };
        let validated = sidecars.validate(validate).await.unwrap();
        assert_eq!(validated.confirmed, None);
        assert!(validated.message.contains("\"compression\""));
    }

    #[tokio::test]
    async fn validation_confirms_what_was_asked() {
        let (_running, sidecars) = start().await;
        let volume = sidecars.create_example("pvc-1").await;
        let request = ValidateVolumeCapabilitiesRequest {
            volume_context: text_map(&[("key", "value")]),
            ..validation(&volume, vec![usual_capability()])
        };
        let validated = sidecars.validate(request.clone()).await.unwrap();
        let confirmed = validated.confirmed.unwrap();
        assert_eq!(confirmed.volume_capabilities, request.volume_capabilities);
        assert_eq!(confirmed.volume_context, request.volume_context);
    }

    /// Kubernetes compares the returned size with the requested one.
    #[tokio::test]
    async fn returned_size_is_the_real_size() {
        let (_running, sidecars) = start().await;
        for (name, capacity_range, expected) in [
            ("whole", range(100 * MEBIBYTE, 0), 100 * MEBIBYTE),
            ("rounded", range(100 * MEBIBYTE + 1, 0), 101 * MEBIBYTE),
            ("small", range(1, 0), 16 * MEBIBYTE),
            ("exact", range(20 * MEBIBYTE, 20 * MEBIBYTE), 20 * MEBIBYTE),
            ("only-limit", range(0, 20 * MEBIBYTE), 16 * MEBIBYTE),
            ("unspecified", None, 16 * MEBIBYTE),
        ] {
            let request = CreateVolumeRequest {
                capacity_range,
                ..creation(name)
            };
            let volume = sidecars.create(request).await.unwrap();
            assert_eq!(volume.capacity_bytes, expected, "{name}");
        }
    }

    #[tokio::test]
    async fn sizes_that_cannot_be_met_are_refused() {
        let (_running, sidecars) = start().await;
        for (capacity_range, expected) in [
            (
                range(100 * MEBIBYTE + 1, 100 * MEBIBYTE + 2),
                Code::OutOfRange,
            ),
            (range(0, 16 * MEBIBYTE - 1), Code::OutOfRange),
            (range(40 * MEBIBYTE, 20 * MEBIBYTE), Code::OutOfRange),
            (range(i64::MAX, 0), Code::OutOfRange),
            (range(-1, 0), Code::InvalidArgument),
            (range(0, -1), Code::InvalidArgument),
        ] {
            let request = CreateVolumeRequest {
                capacity_range,
                ..creation("pvc-1")
            };
            assert_code(sidecars.create(request).await, expected);
            assert_eq!(sidecars.list(0, "").await.unwrap().entries, []);
        }
    }

    #[tokio::test]
    async fn same_name_with_another_size_already_exists() {
        let (_running, sidecars) = start().await;
        let volume = sidecars.create_example("pvc-1").await;
        assert_eq!(sidecars.create_example("pvc-1").await, volume);
        let request = CreateVolumeRequest {
            capacity_range: range(200 * MEBIBYTE, 0),
            ..creation("pvc-1")
        };
        assert_code(sidecars.create(request).await, Code::AlreadyExists);
    }

    #[tokio::test]
    async fn expansion_returns_the_new_size_and_involves_the_node() {
        let (_running, sidecars) = start().await;
        let volume = sidecars.create_example("pvc-1").await;
        let expand = async |range| sidecars.expand(expansion(&volume, range)).await;
        let expected = ControllerExpandVolumeResponse {
            capacity_bytes: 201 * MEBIBYTE,
            node_expansion_required: true,
        };
        let expanded = expand(range(200 * MEBIBYTE + 1, 0)).await;
        assert_eq!(expanded.unwrap(), expected);
        // Already large enough, for example because the first answer got lost.
        let repeated = expand(range(150 * MEBIBYTE, 0)).await;
        assert_eq!(repeated.unwrap(), expected);

        let too_large = expand(range(150 * MEBIBYTE, 180 * MEBIBYTE)).await;
        assert_code(too_large, Code::OutOfRange);
        assert_code(expand(None).await, Code::InvalidArgument);
        assert_code(expand(range(0, 0)).await, Code::InvalidArgument);
    }

    #[tokio::test]
    async fn required_fields_are_checked() {
        let (_running, sidecars) = start().await;
        let volume = sidecars.create_example("pvc-1").await;
        let missing = Code::InvalidArgument;

        assert_code(sidecars.create(creation("")).await, missing);
        let without_capabilities = CreateVolumeRequest {
            volume_capabilities: vec![],
            ..creation("pvc-1")
        };
        assert_code(sidecars.create(without_capabilities).await, missing);

        assert_code(sidecars.delete("").await, missing);

        let without_capability = ControllerPublishVolumeRequest {
            volume_capability: None,
            ..publication(&volume, "node-1")
        };
        assert_code(sidecars.publish(without_capability).await, missing);
        assert_code(sidecars.publish(publication("", "node-1")).await, missing);
        assert_code(sidecars.publish(publication(&volume, "")).await, missing);

        assert_code(sidecars.unpublish("", "node-1").await, missing);

        let without_volume = expansion("", range(MEBIBYTE, 0));
        assert_code(sidecars.expand(without_volume).await, missing);

        let without_volume = validation("", vec![usual_capability()]);
        assert_code(sidecars.validate(without_volume).await, missing);
        let without_capabilities = validation(&volume, vec![]);
        assert_code(sidecars.validate(without_capabilities).await, missing);
    }

    /// Ignoring one of these would give the user something else than what they asked for.
    #[tokio::test]
    async fn requests_for_missing_features_are_refused() {
        let (_running, sidecars) = start().await;
        let from_source = CreateVolumeRequest {
            volume_content_source: Some(VolumeContentSource::default()),
            ..creation("pvc-1")
        };
        let with_topology = CreateVolumeRequest {
            accessibility_requirements: Some(TopologyRequirement::default()),
            ..creation("pvc-1")
        };
        let with_mutable_parameters = CreateVolumeRequest {
            mutable_parameters: text_map(&[("speed", "high")]),
            ..creation("pvc-1")
        };
        for request in [from_source, with_topology, with_mutable_parameters] {
            assert_code(sidecars.create(request).await, Code::InvalidArgument);
        }

        let volume = sidecars.create_example("pvc-1").await;
        let read_only = ControllerPublishVolumeRequest {
            readonly: true,
            ..publication(&volume, "node-1")
        };
        assert_code(sidecars.publish(read_only).await, Code::InvalidArgument);
    }

    /// The sidecars decide by these codes whether an operation may still be running.
    #[tokio::test]
    async fn codes_of_the_agent_reach_the_sidecars() {
        let (running, sidecars) = start().await;
        let volume = sidecars.create_example("pvc-1").await;
        // In two calls, the sidecars read some codes as something else than what the agent means.
        for (code, publish_code, expand_code) in [
            (Code::Aborted, Code::Aborted, Code::Aborted),
            (
                Code::DeadlineExceeded,
                Code::DeadlineExceeded,
                Code::DeadlineExceeded,
            ),
            (
                Code::FailedPrecondition,
                Code::FailedPrecondition,
                Code::Internal,
            ),
            (Code::Internal, Code::Internal, Code::Internal),
            (Code::ResourceExhausted, Code::Internal, Code::OutOfRange),
            (Code::Unavailable, Code::Unavailable, Code::Unavailable),
        ] {
            running
                .agent
                .refuse(Status::new(code, "the agent's reason"));

            let created = sidecars.create(creation("pvc-2")).await;
            let deleted = sidecars.delete(&volume).await;
            let published = sidecars.publish(publication(&volume, "node-1")).await;
            let withdrawn = sidecars.unpublish(&volume, "node-1").await;
            let grown = expansion(&volume, range(MEBIBYTE, 0));
            let expanded = sidecars.expand(grown).await;
            let listed = sidecars.list(0, "").await;
            for (answer, expected) in [
                (created.map(drop), code),
                (deleted, code),
                (published.map(drop), publish_code),
                (withdrawn, code),
                (expanded.map(drop), expand_code),
                (listed.map(drop), code),
            ] {
                let status = assert_code(answer, expected);
                assert_eq!(status.message(), "the agent's reason");
            }
        }
    }

    #[tokio::test]
    async fn log_has_one_line_per_call_and_no_secrets() {
        let secrets = text_map(&[("password", "do-not-log-this")]);

        let (_running, sidecars) = start().await;
        let create = CreateVolumeRequest {
            secrets: secrets.clone(),
            ..creation("logged\nforged line")
        };
        let volume = sidecars.create(create).await.unwrap().volume_id;
        let publish = async |node| {
            let request = ControllerPublishVolumeRequest {
                secrets: secrets.clone(),
                ..publication(&volume, node)
            };
            sidecars.publish(request).await
        };
        publish("node-1").await.unwrap();
        assert_code(publish("node-2").await, Code::FailedPrecondition);

        assert_eq!(test_log::lines_with("do-not-log-this"), [""; 0]);
        let lines = test_log::lines_with(&volume);
        let [created, attached, refused] = &lines[..] else {
            panic!("expected three lines: {lines:?}");
        };
        for (line, expected_texts) in [
            (created, ["INFO", "CreateVolume succeeded", "logged"]),
            (
                attached,
                ["INFO", "ControllerPublishVolume succeeded", "node-1"],
            ),
            (
                refused,
                ["WARN", "ControllerPublishVolume failed", "node-2"],
            ),
            (
                refused,
                ["FailedPrecondition", "attached to node-1", "duration_ms="],
            ),
        ] {
            for expected_text in expected_texts {
                assert!(line.contains(expected_text), "{line}");
            }
        }
    }
}
