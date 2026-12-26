//! Checks each API server's `/readyz` over its own TLS connection.

use std::collections::HashSet;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kube::Config;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, aws_lc_rs};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tracing::{debug, warn};

use crate::forwarding::backends::{Backends, Failure};
use crate::forwarding::credentials::Credentials;
use crate::local_endpoint::SERVER_NAME;

const REQUEST: &[u8] =
    b"GET /readyz HTTP/1.1\r\nHost: kubernetes\r\nUser-Agent: proreus\r\nConnection: close\r\n\r\n";

/// The times of health checks that are not settings.
#[derive(Debug, Clone)]
pub struct HealthCheckTimes {
    /// Used instead of a longer interval while no known backend is healthy.
    pub all_unhealthy_interval: Duration,
    /// Limit for one check.
    pub timeout: Duration,
}

impl Default for HealthCheckTimes {
    fn default() -> Self {
        Self {
            all_unhealthy_interval: Duration::from_secs(1),
            timeout: Duration::from_secs(3),
        }
    }
}

/// Checks every backend, forever.
///
/// The TLS settings are only rebuilt when the credentials change, so that TLS
/// sessions can be resumed between checks.
pub async fn run(
    backends: Arc<Backends>,
    interval: Duration,
    times: HealthCheckTimes,
    mut credentials: Credentials,
) {
    let mut tls = connector(None).expect("no credentials to fail on");
    credentials.mark_changed();
    loop {
        if credentials.has_changed().unwrap_or(false) {
            match connector(credentials.borrow_and_update().as_ref()) {
                Ok(connector) => tls = connector,
                Err(error) => warn!("cannot use the credentials for health checks: {error}"),
            }
        }
        check_all(&backends, times.timeout, &tls).await;
        let next = next_interval(interval, &times, backends.any_healthy());
        tokio::select! {
            () = time::sleep(jitter(next)) => {}
            () = backends.backend_added() => {}
        }
    }
}

/// Checks more often while no known backend is healthy, to recover faster.
fn next_interval(interval: Duration, times: &HealthCheckTimes, any_healthy: bool) -> Duration {
    if any_healthy {
        interval
    } else {
        interval.min(times.all_unhealthy_interval)
    }
}

/// Spreads the checks of many nodes: 80% to 120% of the interval.
fn jitter(interval: Duration) -> Duration {
    interval.mul_f64(0.8 + 0.4 * fastrand::f64())
}

async fn check_all(backends: &Backends, limit: Duration, tls: &TlsConnector) {
    match if_addrs::get_if_addrs() {
        Ok(interfaces) => {
            backends.set_node_ips(&interfaces.iter().map(|i| i.ip()).collect::<HashSet<_>>());
        }
        Err(error) => warn!("cannot list this node's addresses: {error}"),
    }

    let mut checks = JoinSet::new();
    for addr in backends.addrs_to_check() {
        let tls = tls.clone();
        checks.spawn(async move { (addr, check(addr, &tls, limit).await) });
    }
    while let Some(Ok((addr, result))) = checks.join_next().await {
        backends.record(addr, result, Instant::now());
    }
    backends.sweep(Instant::now());
}

/// What an API server did with a check.
#[derive(Debug, Clone, Copy)]
enum Answer {
    /// The HTTP status code.
    Status(u16),
    /// It completed the TLS handshake, but did not answer in time.
    Late,
    /// Refused, no TLS handshake in time, or the connection broke.
    NoResponse,
}

/// A refused request (401 or 403) counts as healthy: the server did answer. A
/// late one is alive, only slow: while etcd hangs, `/readyz` can take longer
/// than the limit.
fn judge(answer: Answer) -> Result<(), Failure> {
    match answer {
        Answer::Status(200 | 401 | 403) => Ok(()),
        Answer::Status(_) | Answer::Late => Err(Failure::NotReady),
        Answer::NoResponse => Err(Failure::NoResponse),
    }
}

/// Checks one API server.
pub async fn check(addr: SocketAddr, tls: &TlsConnector, limit: Duration) -> Result<(), Failure> {
    let answer = ask(addr, tls, limit).await;
    let result = judge(answer);
    if let (Answer::Status(status), Err(_)) = (answer, result) {
        debug!(backend = %addr, status, "health check failed");
    }
    result
}

async fn ask(addr: SocketAddr, tls: &TlsConnector, limit: Duration) -> Answer {
    let deadline = time::Instant::now() + limit;
    let mut stream = match time::timeout_at(deadline, connect(addr, tls)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            debug!(backend = %addr, "health check failed: {error}");
            return Answer::NoResponse;
        }
        Err(_) => {
            debug!(backend = %addr, "health check timed out while connecting");
            return Answer::NoResponse;
        }
    };
    match time::timeout_at(deadline, request(&mut stream)).await {
        Ok(Ok(status)) => Answer::Status(status),
        Ok(Err(error)) => {
            debug!(backend = %addr, "health check failed: {error}");
            Answer::NoResponse
        }
        Err(_) => {
            debug!(backend = %addr, "health check timed out after the TLS handshake");
            Answer::Late
        }
    }
}

async fn connect(addr: SocketAddr, tls: &TlsConnector) -> io::Result<TlsStream<TcpStream>> {
    let tcp = TcpStream::connect(addr).await?;
    tcp.set_nodelay(true)?;
    let name = ServerName::try_from(SERVER_NAME).expect("valid name");
    tls.connect(name, tcp).await
}

/// Sends the request and returns the HTTP status code.
async fn request(stream: &mut TlsStream<TcpStream>) -> io::Result<u16> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    stream.write_all(REQUEST).await?;
    let mut head = [0; "HTTP/1.1 200".len()];
    stream.read_exact(&mut head).await?;
    parse_status(&head)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "not an HTTP response"))
}

/// Reads the status code from the start of a response, such as `HTTP/1.1 200`.
fn parse_status(head: &[u8]) -> Option<u16> {
    let (version, status) = str::from_utf8(head).ok()?.split_once(' ')?;
    version
        .starts_with("HTTP/1.")
        .then(|| status.parse().ok())?
}

/// Builds the TLS settings: anonymous and unverified until there are credentials.
pub fn connector(credentials: Option<&Config>) -> Result<TlsConnector, kube::Error> {
    use kube::client::ConfigExt;

    let config = match credentials {
        Some(credentials) => credentials.rustls_client_config()?,
        None => insecure(),
    };
    Ok(Arc::new(config).into())
}

/// Used before the node has joined and received the CA. It only affects health
/// checks: they carry no credentials, and node clients verify TLS themselves.
fn insecure() -> ClientConfig {
    let provider = Arc::new(aws_lc_rs::default_provider());
    ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports the default versions")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerification(provider)))
        .with_no_client_auth()
}

#[derive(Debug)]
struct NoVerification(Arc<CryptoProvider>);

impl ServerCertVerifier for NoVerification {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_not_ready_from_no_response() {
        for (answer, expected) in [
            (Answer::Status(200), Ok(())),
            (Answer::Status(401), Ok(())),
            (Answer::Status(403), Ok(())),
            (Answer::Status(500), Err(Failure::NotReady)),
            (Answer::Status(429), Err(Failure::NotReady)),
            (Answer::Late, Err(Failure::NotReady)),
            (Answer::NoResponse, Err(Failure::NoResponse)),
        ] {
            assert_eq!(judge(answer), expected, "{answer:?}");
        }
    }

    #[test]
    fn never_checks_less_often_while_no_backend_is_healthy() {
        let times = HealthCheckTimes::default();
        let [short, one, long] = [500, 1_000, 5_000].map(Duration::from_millis);
        assert_eq!(next_interval(long, &times, true), long);
        assert_eq!(next_interval(long, &times, false), one);
        assert_eq!(next_interval(short, &times, false), short);
    }

    #[test]
    fn parses_the_status() {
        assert_eq!(parse_status(b"HTTP/1.1 200"), Some(200));
        assert_eq!(parse_status(b"HTTP/1.0 500"), Some(500));
        for head in [
            "SSH-2.0 200x",
            "HTTP/1.1 abc",
            "HTTP/1.\u{e9}200",
            "HTTP/1.12000",
        ] {
            assert_eq!(parse_status(head.as_bytes()), None, "{head}");
        }
    }
}
