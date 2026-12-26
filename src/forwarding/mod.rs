//! Forwards node clients to a backend. Never changes the node or the cluster.

pub mod backends;
mod copy;
pub mod credentials;
pub mod discovery;
pub mod health;
pub mod metrics;
pub mod proxy;
mod saved_list;
mod seeds;

use std::io;
use std::sync::Arc;

use tokio::net::TcpListener;

use crate::config::Config;
use crate::forwarding::backends::{Backends, Policy};
use crate::forwarding::credentials::Loader;
use crate::forwarding::health::HealthCheckTimes;
use crate::forwarding::proxy::ConnectionTimeouts;

/// The values that are not settings. The defaults are for production, tests use
/// shorter times.
#[derive(Debug, Clone, Default)]
pub struct FixedValues {
    pub policy: Policy,
    pub health_check_times: HealthCheckTimes,
    pub connection_timeouts: ConnectionTimeouts,
}

/// Forwards connections, checks health, and follows the credentials and the
/// backend list. Only returns if one of them stops.
///
/// The address of `listener` is used instead of `config.listen`.
pub async fn run(
    listener: TcpListener,
    config: Config,
    health_check_times: HealthCheckTimes,
    connection_timeouts: ConnectionTimeouts,
    backends: Arc<Backends>,
) -> io::Result<()> {
    let interval = config.health.interval();
    let local_endpoint = listener.local_addr()?;
    let (mut loader, credentials) = Loader::new(config.kubeconfig);
    loader.reload().await;
    let discovery = discovery::run(
        backends.clone(),
        config.seeds,
        config.saved_list,
        credentials.clone(),
        local_endpoint,
    );
    tokio::select! {
        () = loader.run() => {}
        () = discovery => {}
        () = health::run(backends.clone(), interval, health_check_times, credentials) => {}
        () = proxy::serve(listener, backends, connection_timeouts) => {}
    }
    Ok(())
}
