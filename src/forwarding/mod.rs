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

/// The backends before anything is known about them, with the rules in `config`.
pub fn new_backends(config: &Config) -> Arc<Backends> {
    Arc::new(Backends::new(Policy {
        failure_threshold: config.health.failure_threshold,
        success_threshold: config.health.success_threshold,
        not_ready_grace: config.connection.not_ready_grace(),
        removed_grace: config.connection.removed_grace(),
    }))
}

/// Forwards connections, checks health, and follows the credentials and the
/// backend list. Only returns if one of them stops.
///
/// The address of `listener` is used instead of `config.listen`.
pub async fn run(listener: TcpListener, config: Config, backends: Arc<Backends>) -> io::Result<()> {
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
        () = health::run(backends.clone(), config.health, credentials) => {}
        () = proxy::serve(listener, backends, config.connection) => {}
    }
    Ok(())
}
