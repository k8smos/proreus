//! Serves metrics in the Prometheus text format, at `GET /metrics`.

use std::fmt::Write;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::time;
use tracing::{info, warn};

use crate::forwarding::backends::{Backends, Status};

const RETRY: Duration = Duration::from_secs(10);
const REQUEST_LIMIT: Duration = Duration::from_secs(2);
const MAX_REQUEST: usize = 8 * 1024;

/// Serves metrics on `listen`, forever.
///
/// Keeps trying when the address is not usable, because a node's own IP may
/// only appear after proreus has started, and forwarding must not wait for it.
pub async fn run(listen: SocketAddr, backends: Arc<Backends>) {
    loop {
        match TcpListener::bind(listen).await {
            Ok(listener) => {
                info!(%listen, "serving metrics");
                serve(listener, &backends).await;
            }
            Err(error) => warn!(%listen, "cannot serve metrics yet: {error}"),
        }
        time::sleep(RETRY).await;
    }
}

/// Answers one request at a time, so that other machines cannot use up the
/// file descriptors that forwarding needs. Returns when accepting fails.
async fn serve(listener: TcpListener, backends: &Backends) {
    loop {
        match listener.accept().await {
            Ok((client, _)) => {
                let _ = time::timeout(REQUEST_LIMIT, answer(client, backends)).await;
            }
            Err(error) => {
                warn!("cannot accept a connection for metrics: {error}");
                return;
            }
        }
    }
}

async fn answer(mut client: TcpStream, backends: &Backends) -> io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let request = read_request(&mut client).await?;
    let mut words = request.split(' ');
    let (status, body) = match (words.next(), words.next()) {
        (Some("GET"), Some("/metrics")) => ("200 OK", render(backends)),
        (Some("GET"), _) => ("404 Not Found", "See /metrics.\n".into()),
        _ => ("405 Method Not Allowed", "Only GET is supported.\n".into()),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    client.write_all((head + &body).as_bytes()).await?;
    client.shutdown().await
}

/// Reads up to the end of the headers.
async fn read_request(client: &mut TcpStream) -> io::Result<String> {
    use tokio::io::AsyncReadExt;

    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        if request.len() >= MAX_REQUEST || client.read_buf(&mut request).await? == 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    Ok(String::from_utf8_lossy(&request).into_owned())
}

fn render(backends: &Backends) -> String {
    let status = backends.status();
    let mut text = String::new();
    let mut metric = |name: &str, kind: &str, help: &str, samples: &[(String, u64)]| {
        let _ = writeln!(text, "# HELP {name} {help}\n# TYPE {name} {kind}");
        for (labels, value) in samples {
            let _ = writeln!(text, "{name}{labels} {value}");
        }
    };
    let per_backend = |value: fn(&Status) -> u64| -> Vec<(String, u64)> {
        let label = |addr| format!("{{backend=\"{addr}\"}}");
        status.iter().map(|b| (label(b.addr), value(b))).collect()
    };
    metric(
        "proreus_backend_healthy",
        "gauge",
        "Whether the backend passes its health checks.",
        &per_backend(|b| b.healthy.into()),
    );
    metric(
        "proreus_backend_connections",
        "gauge",
        "Connections that are forwarded to the backend now.",
        &per_backend(|b| b.connections as u64),
    );
    metric(
        "proreus_backend_connect_failures_total",
        "counter",
        "Failed attempts to connect to the backend.",
        &per_backend(|b| b.connect_failures),
    );
    metric(
        "proreus_rejected_connections_total",
        "counter",
        "Connections closed because no backend was reachable.",
        &[(String::new(), backends.rejected())],
    );
    metric(
        "proreus_backend_list_received_timestamp_seconds",
        "gauge",
        "When the cluster last sent the backend list, 0 if it has not since the start.",
        &[(String::new(), backends.list_received_at())],
    );
    text
}

#[cfg(test)]
mod tests {
    use std::time::{Instant, SystemTime};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

    #[tokio::test]
    async fn answers_only_get_metrics() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { serve(listener, &backends()).await });
        for (request, status) in [
            ("GET /metrics HTTP/1.1", "HTTP/1.1 200 OK"),
            ("GET / HTTP/1.1", "HTTP/1.1 404 Not Found"),
            ("POST /metrics HTTP/1.1", "HTTP/1.1 405 Method Not Allowed"),
        ] {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let request = format!("{request}\r\nHost: node\r\n\r\n");
            client.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            assert_eq!(response.lines().next(), Some(status));
        }
    }
}
