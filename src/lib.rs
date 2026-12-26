//! Node-local load balancer for the Kubernetes API server.

pub mod config;
pub mod forwarding;
mod local_endpoint;
pub mod logging;
mod metrics;
pub mod takeover;
mod watchdog;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::{future, io};

use tokio::net::TcpListener;

use crate::config::Config;
use crate::forwarding::FixedValues;
use crate::forwarding::backends::Backends;
use crate::takeover::Checker;

/// Runs the whole proxy: forwarding, checking the takeover, metrics, and
/// reports to the watchdog. Only returns if one of them stops.
///
/// The address of `listener` is used instead of `config.listen`. The
/// kubeconfigs in `kubeconfig_dir` are checked at once, and then every `check_interval`.
pub async fn run(
    listener: TcpListener,
    config: Config,
    fixed: FixedValues,
    kubeconfig_dir: &Path,
    check_interval: Duration,
) -> io::Result<()> {
    let backends = Arc::new(Backends::new(fixed.policy));
    let (checker, takeover_states) = Checker::new(kubeconfig_dir, listener.local_addr()?);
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
    let forwarding = forwarding::run(
        listener,
        config,
        fixed.health_check_times,
        fixed.connection_timeouts,
        backends.clone(),
    );
    tokio::select! {
        result = forwarding => result?,
        () = checker.run(check_interval) => {}
        () = metrics => {}
        () = watchdog::run() => {}
    }
    Ok(())
}
