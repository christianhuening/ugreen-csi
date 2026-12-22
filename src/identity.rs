//! The CSI identity service, the same for the controller and the node plugin.

use tokio::sync::watch;
use tonic::{Request, Response, Status};

use crate::names::DRIVER_NAME;
use crate::proto::csi::identity_server::Identity;
use crate::proto::csi::plugin_capability::{
    Service, Type, VolumeExpansion, service, volume_expansion,
};
use crate::proto::csi::{
    GetPluginCapabilitiesRequest, GetPluginCapabilitiesResponse, GetPluginInfoRequest,
    GetPluginInfoResponse, PluginCapability, ProbeRequest, ProbeResponse,
};

pub struct IdentityService {
    problem: watch::Receiver<Option<String>>,
}

impl IdentityService {
    /// `problem` says why this program cannot do its work at the moment, or `None` if it can.
    pub fn new(problem: watch::Receiver<Option<String>>) -> Self {
        Self { problem }
    }

    pub fn always_ready() -> Self {
        Self::new(watch::channel(None).1)
    }
}

#[tonic::async_trait]
impl Identity for IdentityService {
    async fn get_plugin_info(
        &self,
        _request: Request<GetPluginInfoRequest>,
    ) -> Result<Response<GetPluginInfoResponse>, Status> {
        Ok(Response::new(GetPluginInfoResponse {
            name: DRIVER_NAME.to_string(),
            vendor_version: env!("CARGO_PKG_VERSION").to_string(),
            ..GetPluginInfoResponse::default()
        }))
    }

    /// What the driver as a whole can do. CSI wants the same answer from the controller and from every node.
    async fn get_plugin_capabilities(
        &self,
        _request: Request<GetPluginCapabilitiesRequest>,
    ) -> Result<Response<GetPluginCapabilitiesResponse>, Status> {
        let controller = Type::Service(Service {
            r#type: service::Type::ControllerService.into(),
        });
        let growth_in_use = Type::VolumeExpansion(VolumeExpansion {
            r#type: volume_expansion::Type::Online.into(),
        });
        let capabilities = [controller, growth_in_use]
            .map(|capability| PluginCapability {
                r#type: Some(capability),
            })
            .to_vec();
        Ok(Response::new(GetPluginCapabilitiesResponse {
            capabilities,
        }))
    }

    /// Says nothing about the NAS: restarting this process would not bring it back.
    ///
    /// A problem is an error and not `ready: false`, because only an error can say what is wrong.
    async fn probe(
        &self,
        _request: Request<ProbeRequest>,
    ) -> Result<Response<ProbeResponse>, Status> {
        match &*self.problem.borrow() {
            None => Ok(Response::new(ProbeResponse { ready: Some(true) })),
            Some(problem) => Err(Status::failed_precondition(problem)),
        }
    }
}

#[cfg(test)]
mod tests {
    use tonic::Code;

    use super::*;

    #[tokio::test]
    async fn probe_names_the_problem_as_long_as_there_is_one() {
        let (sender, problem) = watch::channel(Some("no multipath".to_string()));
        let service = IdentityService::new(problem);
        let status = service.probe(Request::new(ProbeRequest {})).await;
        let status = status.unwrap_err();
        assert_eq!(status.code(), Code::FailedPrecondition);
        assert_eq!(status.message(), "no multipath");

        sender.send(None).unwrap();
        for service in [service, IdentityService::always_ready()] {
            let answer = service.probe(Request::new(ProbeRequest {})).await;
            assert_eq!(answer.unwrap().into_inner().ready, Some(true));
        }
    }
}
