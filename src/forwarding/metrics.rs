//! What Forwarding reports as metrics.

use crate::forwarding::backends::{Backends, Status};
use crate::metrics;

/// The metrics of Forwarding.
pub fn render(backends: &Backends) -> String {
    let status = backends.status();
    let per_backend = |value: fn(&Status) -> u64| -> Vec<(String, u64)> {
        let label = |addr| format!("{{backend=\"{addr}\"}}");
        status.iter().map(|b| (label(b.addr), value(b))).collect()
    };
    [
        metrics::format(
            "proreus_backend_healthy",
            "gauge",
            "Whether the backend passes its health checks.",
            &per_backend(|b| b.healthy.into()),
        ),
        metrics::format(
            "proreus_backend_connections",
            "gauge",
            "Connections that are forwarded to the backend now.",
            &per_backend(|b| b.connections as u64),
        ),
        metrics::format(
            "proreus_backend_connect_failures_total",
            "counter",
            "Failed attempts to connect to the backend.",
            &per_backend(|b| b.connect_failures),
        ),
        metrics::format(
            "proreus_rejected_connections_total",
            "counter",
            "Connections closed because no backend was reachable.",
            &[(String::new(), backends.rejected())],
        ),
        metrics::format(
            "proreus_backend_list_received_timestamp_seconds",
            "gauge",
            "When the cluster last sent the backend list, 0 if it has not since the start.",
            &[(String::new(), backends.list_received_at())],
        ),
    ]
    .concat()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant, SystemTime};

    use super::*;
    use crate::forwarding::backends::{Failure, Policy};

    fn backends() -> Backends {
        let backends = Backends::new(Policy {
            failure_threshold: 1,
            success_threshold: 1,
            not_ready_grace: Duration::ZERO,
            removed_grace: Duration::ZERO,
        });
        let addrs = ["10.0.0.1:6443", "[fd00::2]:6443"].map(|addr| addr.parse().unwrap());
        backends.update(&addrs, Instant::now());
        backends.record(addrs[1], Err(Failure::NoResponse), Instant::now());
        backends.count_connect_failure(addrs[1]);
        backends.count_rejected();
        backends.set_list_received(SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000));
        backends
    }

    #[test]
    fn renders_every_metric() {
        let backends = backends();
        let _claim = backends.pick(&[]).unwrap();
        let text = render(&backends);
        let samples: Vec<_> = text.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(
            samples,
            [
                r#"proreus_backend_healthy{backend="10.0.0.1:6443"} 1"#,
                r#"proreus_backend_healthy{backend="[fd00::2]:6443"} 0"#,
                r#"proreus_backend_connections{backend="10.0.0.1:6443"} 1"#,
                r#"proreus_backend_connections{backend="[fd00::2]:6443"} 0"#,
                r#"proreus_backend_connect_failures_total{backend="10.0.0.1:6443"} 0"#,
                r#"proreus_backend_connect_failures_total{backend="[fd00::2]:6443"} 1"#,
                "proreus_rejected_connections_total 1",
                "proreus_backend_list_received_timestamp_seconds 1800000000",
            ]
        );
    }
}
