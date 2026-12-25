//! Forwards node clients to a backend. Never changes the node or the cluster.

pub mod backends;
mod copy;
pub mod credentials;
pub mod discovery;
pub mod health;
mod metrics;
pub mod proxy;
mod saved_list;
mod seeds;

use std::sync::Arc;
use std::{future, io};

use tokio::net::TcpListener;

use crate::config::Config;
use crate::forwarding::backends::{Backends, Policy};
use crate::forwarding::credentials::Loader;

/// Runs the whole proxy: forwarding, health checks, metrics, and following the
/// credentials and the backend list. Only returns if one of them stops.
///
/// The address of `listener` is used instead of `config.listen`.
pub async fn run(listener: TcpListener, config: Config) -> io::Result<()> {
    let local_endpoint = listener.local_addr()?;
    let backends = Arc::new(Backends::new(Policy {
        failure_threshold: config.health.failure_threshold,
        success_threshold: config.health.success_threshold,
        not_ready_grace: config.connection.not_ready_grace(),
        removed_grace: config.connection.removed_grace(),
    }));
    let (mut loader, credentials) = Loader::new(config.kubeconfig);
    loader.reload().await;
    let discovery = discovery::run(
        backends.clone(),
        config.seeds,
        config.saved_list,
        credentials.clone(),
        local_endpoint,
    );
    let metrics = async {
        match config.metrics_listen {
            Some(listen) => metrics::run(listen, backends.clone()).await,
            None => future::pending().await,
        }
    };
    tokio::select! {
        () = loader.run() => {}
        () = discovery => {}
        () = health::run(backends.clone(), config.health, credentials) => {}
        () = metrics => {}
        () = proxy::serve(listener, backends.clone(), config.connection) => {}
    }
    Ok(())
}
