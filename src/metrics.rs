//! Serves metrics in the Prometheus text format, at `GET /metrics`.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::time;
use tracing::{info, warn};

const RETRY: Duration = Duration::from_secs(10);
const REQUEST_LIMIT: Duration = Duration::from_secs(2);
const MAX_REQUEST: usize = 8 * 1024;

/// Serves what `render` returns on `listen`, forever.
///
/// Keeps trying when the address is not usable, because a node's own IP may
/// only appear after proreus has started, and forwarding must not wait for it.
pub async fn run(listen: SocketAddr, render: impl Fn() -> String) {
    loop {
        match TcpListener::bind(listen).await {
            Ok(listener) => {
                info!(%listen, "serving metrics");
                serve(listener, &render).await;
            }
            Err(error) => warn!(%listen, "cannot serve metrics yet: {error}"),
        }
        time::sleep(RETRY).await;
    }
}

/// Answers one request at a time, so that other machines cannot use up the
/// file descriptors that forwarding needs. Returns when accepting fails.
async fn serve(listener: TcpListener, render: &impl Fn() -> String) {
    loop {
        match listener.accept().await {
            Ok((client, _)) => {
                let _ = time::timeout(REQUEST_LIMIT, answer(client, render)).await;
            }
            Err(error) => {
                warn!("cannot accept a connection for metrics: {error}");
                return;
            }
        }
    }
}

async fn answer(mut client: TcpStream, render: &impl Fn() -> String) -> io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let request = read_request(&mut client).await?;
    let mut words = request.split(' ');
    let (status, body) = match (words.next(), words.next()) {
        (Some("GET"), Some("/metrics")) => ("200 OK", render()),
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

/// Formats one metric. Each sample has its labels, such as `{backend="..."}`, and a value.
pub fn format(name: &str, kind: &str, help: &str, samples: &[(String, u64)]) -> String {
    use std::fmt::Write;

    let mut text = format!("# HELP {name} {help}\n# TYPE {name} {kind}\n");
    for (labels, value) in samples {
        let _ = writeln!(text, "{name}{labels} {value}");
    }
    text
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[tokio::test]
    async fn answers_only_get_metrics() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { serve(listener, &String::new).await });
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
