//! Node-local load balancer for the Kubernetes API server.

pub mod config;
pub mod forwarding;
mod local_endpoint;
pub mod logging;
mod metrics;
pub mod takeover;

use std::path::Path;
use std::time::Duration;
use std::{future, io};

use tokio::net::TcpListener;

use crate::config::Config;
use crate::takeover::Checker;

/// Runs the whole proxy: forwarding, checking the takeover, and metrics. Only
/// returns if one of them stops.
///
/// The address of `listener` is used instead of `config.listen`. The takeover of
/// the kubeconfigs in `kubeconfigs` is checked at once, and then every `check_interval`.
pub async fn run(
    listener: TcpListener,
    config: Config,
    kubeconfigs: &Path,
    check_interval: Duration,
) -> io::Result<()> {
    let backends = forwarding::new_backends(&config);
    let (checker, takeover_states) = Checker::new(kubeconfigs, listener.local_addr()?);
    let metrics_listen = config.metrics_listen;
    let metrics = async {
        let render = || {
            forwarding::metrics::render(&backends)
                + &takeover::render_metrics(&takeover_states.borrow())
        };
        match metrics_listen {
            Some(listen) => metrics::run(listen, render).await,
            None => future::pending().await,
        }
    };
    tokio::select! {
        result = forwarding::run(listener, config, backends.clone()) => result?,
        () = checker.run(check_interval) => {}
        () = metrics => {}
    }
    Ok(())
}
