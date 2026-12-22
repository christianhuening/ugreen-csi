//! The CSI controller. It translates the calls of the Kubernetes sidecars into calls to the agent on the NAS
//! and stores nothing.

mod agent_client;
#[cfg(test)]
mod fake_agent;
pub(crate) mod requirements;
mod service;
#[cfg(test)]
pub(crate) mod test_log;

use std::path::Path;

use thiserror::Error;
use tonic::service::Routes;

use crate::identity::IdentityService;
use crate::proto::csi::controller_server::ControllerServer;
use crate::proto::csi::identity_server::IdentityServer;
use crate::serve::{self, ServeError};
use agent_client::{AgentClient, AgentConfigError};
use service::ControllerService;

#[derive(Debug, Error)]
pub enum ControllerError {
    #[error(transparent)]
    AgentConfig(#[from] AgentConfigError),
    #[error("cannot watch for signals: {0}")]
    Signals(#[from] std::io::Error),
    #[error(transparent)]
    Serve(#[from] ServeError),
}

/// Runs the controller until the process is told to end. `agent_config` is the directory with the files for
/// the connection to the agent.
pub async fn run(csi_socket: &Path, agent_config: &Path) -> Result<(), ControllerError> {
    let agent = AgentClient::from_directory(agent_config)?;
    let stop = serve::stop_signal()?;
    serve::on_unix_socket(csi_socket, routes(agent), stop).await?;
    Ok(())
}

fn routes(agent: AgentClient) -> Routes {
    Routes::new(IdentityServer::new(IdentityService::always_ready()))
        .add_service(ControllerServer::new(ControllerService::new(agent)))
}

#[cfg(test)]
mod tests {
    use tonic::Code;
    use tonic::transport::Channel;

    use super::*;
    use crate::controller::fake_agent::{ReservedAddress, client_of};
    use crate::names::DRIVER_NAME;
    use crate::proto::csi::controller_client::ControllerClient;
    use crate::proto::csi::identity_client::IdentityClient;
    use crate::proto::csi::plugin_capability::{Type, service, volume_expansion};
    use crate::proto::csi::{
        GetPluginCapabilitiesRequest, GetPluginInfoRequest, ListVolumesRequest, ProbeRequest,
    };
    use crate::serve::connect_when_ready;

    /// Runs `calls` against the socket of a controller whose NAS is switched off.
    async fn without_nas<Calls: Future<Output = ()>>(calls: impl FnOnce(Channel) -> Calls) {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("csi.sock");
        let nas = ReservedAddress::new();
        let routes = routes(client_of(nas.address()));
        tokio::select! {
            served = serve::on_unix_socket(&socket, routes, std::future::pending()) => {
                panic!("the controller has stopped: {served:?}");
            }
            () = async { calls(connect_when_ready(&socket).await).await } => {}
        }
    }

    /// Otherwise Kubernetes would restart the controller whenever the NAS is away.
    #[tokio::test]
    async fn probe_does_not_depend_on_the_nas() {
        without_nas(async |channel: Channel| {
            let mut identity = IdentityClient::new(channel.clone());
            let probed = identity.probe(ProbeRequest {}).await;
            assert_eq!(probed.unwrap().into_inner().ready, Some(true));

            let mut controller = ControllerClient::new(channel);
            let listed = controller.list_volumes(ListVolumesRequest::default()).await;
            assert_eq!(listed.unwrap_err().code(), Code::Unavailable);
        })
        .await;
    }

    #[tokio::test]
    async fn plugin_introduces_itself() {
        without_nas(async |channel: Channel| {
            let mut identity = IdentityClient::new(channel);
            let info = identity.get_plugin_info(GetPluginInfoRequest {}).await;
            let info = info.unwrap().into_inner();
            assert_eq!(info.name, DRIVER_NAME);
            assert_eq!(info.vendor_version, env!("CARGO_PKG_VERSION"));

            let request = GetPluginCapabilitiesRequest {};
            let response = identity.get_plugin_capabilities(request).await;
            let mut services = Vec::new();
            let mut expansions = Vec::new();
            for capability in response.unwrap().into_inner().capabilities {
                match capability.r#type.unwrap() {
                    Type::Service(service) => services.push(service.r#type()),
                    Type::VolumeExpansion(expansion) => expansions.push(expansion.r#type()),
                }
            }
            assert_eq!(services, [service::Type::ControllerService]);
            assert_eq!(expansions, [volume_expansion::Type::Online]);
        })
        .await;
    }
}
