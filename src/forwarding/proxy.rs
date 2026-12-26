//! Forwards TCP connections to a backend without terminating TLS.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use socket2::SockRef;
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::time;
use tracing::{debug, warn};

use crate::forwarding::backends::{Backends, Claim};
use crate::forwarding::copy;

/// The limits for connections to a backend. They are not settings.
#[derive(Debug, Clone)]
pub struct ConnectionTimeouts {
    /// Limit for connecting, before the next backend is tried.
    pub connect: Duration,
    /// How long sent data may stay unacknowledged (Linux only).
    pub tcp_user: Duration,
}

impl Default for ConnectionTimeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(2),
            tcp_user: Duration::from_secs(30),
        }
    }
}

/// Accepts connections and forwards each one, forever.
pub async fn serve(listener: TcpListener, backends: Arc<Backends>, timeouts: ConnectionTimeouts) {
    let timeouts = Arc::new(timeouts);
    loop {
        match listener.accept().await {
            Ok((client, _)) => {
                tokio::spawn(forward(client, backends.clone(), timeouts.clone()));
            }
            Err(error) => {
                // Usually out of file descriptors: retrying at once would only spin.
                warn!("cannot accept a connection: {error}");
                time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn forward(
    mut client: TcpStream,
    backends: Arc<Backends>,
    timeouts: Arc<ConnectionTimeouts>,
) {
    let Some((mut backend, mut claim)) = connect(&backends, &timeouts).await else {
        debug!("closing a connection: no backend is reachable");
        backends.count_rejected();
        return;
    };
    let _ = client.set_nodelay(true);
    tokio::select! {
        result = copy::copy_both(&mut client, &mut backend) => {
            if let Err(error) = result {
                debug!(backend = %claim.addr(), "connection ended: {error}");
            }
        }
        () = claim.cut() => {}
    }
}

/// Tries each backend once, best first.
async fn connect(backends: &Backends, timeouts: &ConnectionTimeouts) -> Option<(TcpStream, Claim)> {
    let mut tried = Vec::new();
    while let Some(claim) = backends.pick(&tried) {
        match dial(claim.addr(), timeouts).await {
            Ok(stream) => return Some((stream, claim)),
            Err(error) => {
                // Node clients retry in tight loops, and health checks already
                // report which backends are down.
                debug!(backend = %claim.addr(), "cannot connect: {error}");
                backends.count_connect_failure(claim.addr());
                tried.push(claim.addr());
            }
        }
    }
    None
}

async fn dial(addr: SocketAddr, timeouts: &ConnectionTimeouts) -> io::Result<TcpStream> {
    let socket = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    socket.set_nodelay(true)?;
    set_user_timeout(&socket, timeouts.tcp_user)?;
    time::timeout(timeouts.connect, socket.connect(addr))
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}

#[cfg(target_os = "linux")]
fn set_user_timeout(socket: &TcpSocket, value: Duration) -> io::Result<()> {
    SockRef::from(socket).set_tcp_user_timeout(Some(value))
}

#[cfg(not(target_os = "linux"))]
fn set_user_timeout(socket: &TcpSocket, _: Duration) -> io::Result<()> {
    let _ = SockRef::from(socket);
    Ok(())
}
