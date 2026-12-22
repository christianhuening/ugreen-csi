//! Serves gRPC on a unix socket.

use std::fs;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

use thiserror::Error;
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio_stream::wrappers::UnixListenerStream;
use tonic::service::Routes;
use tonic::transport::Server;

#[derive(Debug, Error)]
pub enum ServeError {
    #[error("cannot listen on {}: {source}", socket.display())]
    Listen { socket: PathBuf, source: io::Error },
    #[error("cannot serve on {}: {source}", socket.display())]
    Serve {
        socket: PathBuf,
        source: tonic::transport::Error,
    },
}

/// Answers calls on the socket until `stop` completes. Calls that are running then are still answered.
pub async fn on_unix_socket(
    socket: &Path,
    routes: Routes,
    stop: impl Future<Output = ()>,
) -> Result<(), ServeError> {
    let listen_error = |source| ServeError::Listen {
        socket: socket.to_path_buf(),
        source,
    };
    // The socket of an earlier run outlives a restart of the container. Any other file stays, and `bind`
    // then fails.
    let left_over = fs::symlink_metadata(socket).is_ok_and(|found| found.file_type().is_socket());
    if left_over {
        fs::remove_file(socket).map_err(listen_error)?;
    }
    let listener = UnixListener::bind(socket).map_err(listen_error)?;
    Server::builder()
        .add_routes(routes)
        .serve_with_incoming_shutdown(UnixListenerStream::new(listener), stop)
        .await
        .map_err(|source| ServeError::Serve {
            socket: socket.to_path_buf(),
            source,
        })
}

/// Completes when somebody asks the process to end. Without this, a container ignores the request until
/// Kubernetes kills it.
pub fn stop_signal() -> io::Result<impl Future<Output = ()>> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
}

/// Connects to a socket that may not exist yet.
#[cfg(test)]
pub async fn connect_when_ready(socket: &Path) -> tonic::transport::Channel {
    let endpoint = tonic::transport::Endpoint::from_shared(format!("unix://{}", socket.display()));
    let endpoint = endpoint.unwrap();
    for _attempt in 0..1000 {
        if let Ok(channel) = endpoint.connect().await {
            return channel;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("nobody listens on {}", socket.display());
}

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot;

    use super::*;
    use crate::identity::IdentityService;
    use crate::proto::csi::ProbeRequest;
    use crate::proto::csi::identity_client::IdentityClient;
    use crate::proto::csi::identity_server::IdentityServer;

    #[tokio::test]
    async fn socket_of_an_earlier_run_is_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("csi.sock");
        for _run in 0..2 {
            let (stop, stopped) = oneshot::channel();
            let routes = Routes::new(IdentityServer::new(IdentityService::always_ready()));
            let serving = on_unix_socket(&socket, routes, async { stopped.await.unwrap() });
            let calling = async {
                let mut client = IdentityClient::new(connect_when_ready(&socket).await);
                client.probe(ProbeRequest {}).await.unwrap();
                stop.send(()).unwrap();
            };
            let (served, ()) = tokio::join!(serving, calling);
            served.unwrap();
            assert!(socket.exists());
        }
    }

    #[tokio::test]
    async fn other_files_are_not_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("data");
        fs::write(&file, "important").unwrap();
        let routes = Routes::new(IdentityServer::new(IdentityService::always_ready()));
        let error = on_unix_socket(&file, routes, std::future::pending())
            .await
            .unwrap_err();
        assert!(matches!(error, ServeError::Listen { .. }), "{error}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "important");
    }
}
