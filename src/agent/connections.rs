//! Limits the connections to the agent's API.
//!
//! Every pod of the cluster can reach the port, because its traffic leaves with the address of its node. Without the
//! certificate it does not get past the TLS handshake, but while the agent waits for that, the connection costs a
//! file descriptor. Without a free one, the agent can neither store a record nor start a program: no volume could be
//! attached or detached, and a lost firewall table could not be put back.

use std::convert::Infallible;
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_stream::Stream;
use tonic::transport::server::{Connected, TcpConnectInfo, TcpIncoming};

/// Far more than one controller needs, and far fewer than the files that a process may open.
pub(super) const MOST_CONNECTIONS: usize = 64;

/// Strangers can cause the warning as often as they like, and the log lies on a disk of the NAS.
const TIME_BETWEEN_WARNINGS: Duration = Duration::from_secs(10 * 60);

/// Accepts connections, but keeps only so many. For a new one, the oldest whose handshake has not ended has to go.
///
/// The controller needs a few milliseconds for its handshake. So it gets in even if others take all places and say
/// nothing, and afterwards nobody can push it out: if all others have ended their handshake, the new connection goes.
pub(super) struct Connections {
    incoming: TcpIncoming,
    /// The oldest one first. Some of them may have ended.
    accepted: Vec<Place>,
    last_warning: Option<Instant>,
}

/// What [`Connections`] knows of a connection.
struct Place {
    /// The connection ends when this is dropped.
    keeps_open: oneshot::Sender<Infallible>,
    has_ended_handshake: Arc<AtomicBool>,
}

/// A connection of [`Connections`].
pub(super) struct Connection {
    stream: TcpStream,
    /// Completes when the connection has to go.
    place_is_lost: oneshot::Receiver<Infallible>,
    has_ended_handshake: Arc<AtomicBool>,
}

impl Connections {
    pub(super) fn new(incoming: TcpIncoming) -> Self {
        Self {
            incoming,
            accepted: Vec::new(),
            last_warning: None,
        }
    }

    fn admit(&mut self, stream: TcpStream) -> Connection {
        let (keeps_open, place_is_lost) = oneshot::channel();
        let has_ended_handshake = Arc::new(AtomicBool::new(false));
        self.accepted.retain(|place| !place.keeps_open.is_closed());
        self.accepted.push(Place {
            keeps_open,
            has_ended_handshake: has_ended_handshake.clone(),
        });
        if self.accepted.len() > MOST_CONNECTIONS {
            let has_just_warned = |warning: Instant| warning.elapsed() < TIME_BETWEEN_WARNINGS;
            if !self.last_warning.is_some_and(has_just_warned) {
                self.last_warning = Some(Instant::now());
                tracing::warn!(
                    "more than {MOST_CONNECTIONS} connections to the agent's API, the last one from {:?}. The agent \
                     ends the oldest ones that have not shown a certificate",
                    stream.peer_addr().ok()
                );
            }
            let is_waiting = |place: &Place| !place.has_ended_handshake.load(Ordering::Relaxed);
            // There always is one: the new connection itself.
            if let Some(oldest) = self.accepted.iter().position(is_waiting) {
                self.accepted.remove(oldest);
            }
        }
        Connection {
            stream,
            place_is_lost,
            has_ended_handshake,
        }
    }
}

impl Stream for Connections {
    type Item = io::Result<Connection>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let accepted = ready!(Pin::new(&mut self.incoming).poll_next(context));
        Poll::Ready(accepted.map(|stream| stream.map(|stream| self.admit(stream))))
    }
}

impl Connected for Connection {
    type ConnectInfo = TcpConnectInfo;

    /// The server asks for this once, when the handshake has succeeded and before it reads the first request.
    fn connect_info(&self) -> Self::ConnectInfo {
        self.has_ended_handshake.store(true, Ordering::Relaxed);
        self.stream.connect_info()
    }
}

impl AsyncRead for Connection {
    /// Fails when the connection has to go. Only here, because this is what the agent waits for during a handshake. What
    /// it sends then always fits into the memory that the kernel has for that.
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.place_is_lost.is_terminated()
            || Pin::new(&mut self.place_is_lost).poll(context).is_ready()
        {
            let reason = "there are too many connections";
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                reason,
            )));
        }
        Pin::new(&mut self.stream).poll_read(context, buffer)
    }
}

impl AsyncWrite for Connection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        content: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(context, content)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        contents: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(context, contents)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_stream::StreamExt;

    use super::*;
    use crate::test_log;

    /// The two ends of new connections.
    struct TestConnections {
        connections: Connections,
        address: SocketAddr,
    }

    impl TestConnections {
        fn new() -> Self {
            test_log::start();
            let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let address = incoming.local_addr().unwrap();
            Self {
                connections: Connections::new(incoming),
                address,
            }
        }

        async fn connect(&mut self) -> (TcpStream, Connection) {
            let caller = TcpStream::connect(self.address).await.unwrap();
            let accepted = self.connections.next().await.unwrap().unwrap();
            (caller, accepted)
        }
    }

    /// Whether the agent has given up a connection on which the caller has said nothing.
    async fn has_to_go(connection: &mut Connection) -> bool {
        let read = tokio::time::timeout(Duration::from_millis(10), connection.read_u8());
        read.await.is_ok_and(|read| read.is_err())
    }

    #[tokio::test]
    async fn oldest_silent_connection_makes_room_for_a_new_one() {
        let mut connections = TestConnections::new();
        let mut established = connections.connect().await;
        established.1.connect_info();
        let mut silent = Vec::new();
        for _ in 1..MOST_CONNECTIONS {
            silent.push(connections.connect().await);
        }
        assert!(!has_to_go(&mut silent[0].1).await);

        for number in 0..3 {
            silent.push(connections.connect().await);
            assert!(has_to_go(&mut silent[number].1).await);
            assert!(!has_to_go(&mut silent[number + 1].1).await);
        }
        // An error once more, and no crash.
        assert!(has_to_go(&mut silent[0].1).await);
        established.0.write_u8(7).await.unwrap();
        assert_eq!(established.1.read_u8().await.unwrap(), 7);
    }

    #[tokio::test]
    async fn connection_that_has_ended_leaves_its_place() {
        let mut connections = TestConnections::new();
        let mut first = connections.connect().await;
        for _ in 0..2 * MOST_CONNECTIONS {
            drop(connections.connect().await);
        }
        assert!(!has_to_go(&mut first.1).await);
    }

    /// Strangers could otherwise fill the disk with the log by closing and opening connections.
    #[tokio::test]
    async fn too_many_connections_are_logged_only_now_and_then() {
        fn warnings(callers: &[SocketAddr]) -> usize {
            let lines = test_log::lines_with("connections to the agent's API");
            let is_of_this_test = |line: &&String| {
                callers
                    .iter()
                    .any(|caller| line.contains(&format!("{caller})")))
            };
            lines.iter().filter(is_of_this_test).count()
        }
        let mut connections = TestConnections::new();
        let mut callers = Vec::new();
        let mut silent = Vec::new();
        for _ in 0..MOST_CONNECTIONS {
            silent.push(connections.connect().await);
        }
        assert_eq!(warnings(&callers), 0);
        for _ in 0..50 {
            // One closes, and two new ones come: the limit is reached again and again.
            silent.remove(0);
            for _ in 0..2 {
                let connection = connections.connect().await;
                callers.push(connection.0.local_addr().unwrap());
                silent.push(connection);
            }
        }
        assert_eq!(warnings(&callers), 1);

        connections.connections.last_warning = Some(Instant::now() - TIME_BETWEEN_WARNINGS);
        for _ in 0..2 {
            let connection = connections.connect().await;
            callers.push(connection.0.local_addr().unwrap());
            silent.push(connection);
        }
        assert_eq!(warnings(&callers), 2);
    }

    /// Whoever has no certificate cannot push out somebody who has shown one.
    #[tokio::test]
    async fn established_connections_never_make_room() {
        let mut connections = TestConnections::new();
        let mut established = Vec::new();
        for _ in 0..MOST_CONNECTIONS {
            let connection = connections.connect().await;
            connection.1.connect_info();
            established.push(connection);
        }
        let mut stranger = connections.connect().await;
        assert!(has_to_go(&mut stranger.1).await);
        for (caller, connection) in &mut established {
            caller.write_u8(7).await.unwrap();
            assert_eq!(connection.read_u8().await.unwrap(), 7);
        }
    }
}
