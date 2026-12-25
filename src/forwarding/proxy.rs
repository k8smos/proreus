//! Forwards TCP connections to a backend without terminating TLS.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use socket2::SockRef;
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::time;
use tracing::{debug, warn};

use crate::config::Connection;
use crate::forwarding::backends::{Backends, Claim};
use crate::forwarding::copy;

/// Accepts connections and forwards each one, forever.
pub async fn serve(listener: TcpListener, backends: Arc<Backends>, options: Connection) {
    let options = Arc::new(options);
    loop {
        match listener.accept().await {
            Ok((client, _)) => {
                tokio::spawn(forward(client, backends.clone(), options.clone()));
            }
            Err(error) => {
                // Usually out of file descriptors: retrying at once would only spin.
                warn!("cannot accept a connection: {error}");
                time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn forward(mut client: TcpStream, backends: Arc<Backends>, options: Arc<Connection>) {
    let Some((mut backend, mut claim)) = connect(&backends, &options).await else {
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
async fn connect(backends: &Backends, options: &Connection) -> Option<(TcpStream, Claim)> {
    let mut tried = Vec::new();
    while let Some(claim) = backends.pick(&tried) {
        match dial(claim.addr(), options).await {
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

async fn dial(addr: SocketAddr, options: &Connection) -> io::Result<TcpStream> {
    let socket = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    socket.set_nodelay(true)?;
    set_user_timeout(&socket, options.tcp_user_timeout())?;
    time::timeout(options.dial_timeout(), socket.connect(addr))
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
