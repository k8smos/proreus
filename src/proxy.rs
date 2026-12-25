//! Runs the proxy, and forwards TCP connections to a backend without terminating TLS.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use std::{future, io};

use socket2::SockRef;
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::time;
use tracing::{debug, warn};

use crate::config::{Config, Connection};
use crate::credentials::Loader;
use crate::pool::{Lease, Policy, Pool};
use crate::{copy, discovery, health, metrics};

/// Runs the whole proxy: forwarding, health checks, metrics, and following the
/// credentials and the backend list. Only returns if one of them stops.
///
/// The address of `listener` is used instead of `config.listen`.
pub async fn run(listener: TcpListener, config: Config) -> io::Result<()> {
    let local_endpoint = listener.local_addr()?;
    let pool = Arc::new(Pool::new(Policy {
        failure_threshold: config.health.failure_threshold,
        success_threshold: config.health.success_threshold,
        not_ready_grace: config.connection.not_ready_grace(),
        removed_grace: config.connection.removed_grace(),
    }));
    let (mut loader, credentials) = Loader::new(config.kubeconfig);
    loader.reload().await;
    let discovery = discovery::run(
        pool.clone(),
        config.seeds,
        config.saved_list,
        credentials.clone(),
        local_endpoint,
    );
    let metrics = async {
        match config.metrics_listen {
            Some(listen) => metrics::run(listen, pool.clone()).await,
            None => future::pending().await,
        }
    };
    tokio::select! {
        () = loader.run() => {}
        () = discovery => {}
        () = health::run(pool.clone(), config.health, credentials) => {}
        () = metrics => {}
        () = serve(listener, pool.clone(), config.connection) => {}
    }
    Ok(())
}

/// Accepts connections and forwards each one, forever.
pub async fn serve(listener: TcpListener, pool: Arc<Pool>, options: Connection) {
    let options = Arc::new(options);
    loop {
        match listener.accept().await {
            Ok((client, _)) => {
                tokio::spawn(forward(client, pool.clone(), options.clone()));
            }
            Err(error) => {
                // Usually out of file descriptors: retrying at once would only spin.
                warn!("cannot accept a connection: {error}");
                time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn forward(mut client: TcpStream, pool: Arc<Pool>, options: Arc<Connection>) {
    let Some((mut backend, mut lease)) = connect(&pool, &options).await else {
        debug!("closing a connection: no backend is reachable");
        pool.count_rejected();
        return;
    };
    let _ = client.set_nodelay(true);
    tokio::select! {
        result = copy::copy_both(&mut client, &mut backend) => {
            if let Err(error) = result {
                debug!(backend = %lease.addr(), "connection ended: {error}");
            }
        }
        () = lease.cut() => {}
    }
}

/// Tries each backend once, best first.
async fn connect(pool: &Pool, options: &Connection) -> Option<(TcpStream, Lease)> {
    let mut tried = Vec::new();
    while let Some(lease) = pool.pick(&tried) {
        match dial(lease.addr(), options).await {
            Ok(stream) => return Some((stream, lease)),
            Err(error) => {
                // Node clients retry in tight loops, and health checks already
                // report which backends are down.
                debug!(backend = %lease.addr(), "cannot connect: {error}");
                pool.count_connect_failure(lease.addr());
                tried.push(lease.addr());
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
