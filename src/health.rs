//! Checks each API server's `/readyz` over its own TLS connection.

use std::{
    collections::HashSet,
    io,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use rustls::{
    ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, aws_lc_rs},
    pki_types::{CertificateDer, ServerName, UnixTime, pem::PemObject},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    task::JoinSet,
    time::{sleep, timeout},
};
use tokio_rustls::TlsConnector;
use tracing::{debug, info, warn};

use crate::{
    config::Health,
    pool::{Failure, Pool},
};

/// Always present in the API server certificates that kubeadm issues.
const SERVER_NAME: &str = "kubernetes";
const REQUEST: &[u8] =
    b"GET /readyz HTTP/1.1\r\nHost: kubernetes\r\nUser-Agent: proreus\r\nConnection: close\r\n\r\n";

pub async fn run(pool: Arc<Pool>, options: Health, ca_file: PathBuf) {
    let mut tls = Tls::new(ca_file);
    loop {
        check_all(&pool, &options, &tls.connector()).await;
        let interval = if pool.any_healthy() {
            options.interval_ms
        } else {
            options.all_unhealthy_interval_ms
        };
        tokio::select! {
            () = sleep(jitter(interval)) => {}
            () = pool.backend_added() => {}
        }
    }
}

/// Spreads the checks of many nodes: 80% to 120% of the interval.
fn jitter(interval_ms: u64) -> Duration {
    Duration::from_millis(interval_ms).mul_f64(0.8 + 0.4 * fastrand::f64())
}

async fn check_all(pool: &Pool, options: &Health, tls: &TlsConnector) {
    match if_addrs::get_if_addrs() {
        Ok(interfaces) => {
            pool.set_node_ips(&interfaces.iter().map(|i| i.ip()).collect::<HashSet<_>>());
        }
        Err(error) => warn!("cannot list this node's addresses: {error}"),
    }

    let limit = Duration::from_millis(options.timeout_ms);
    let mut checks = JoinSet::new();
    for addr in pool.addrs() {
        let tls = tls.clone();
        checks.spawn(async move { (addr, check(addr, &tls, limit).await) });
    }
    while let Some(Ok((addr, result))) = checks.join_next().await {
        pool.record(addr, result, Instant::now());
    }
    pool.sweep(Instant::now());
}

pub async fn check(addr: SocketAddr, tls: &TlsConnector, limit: Duration) -> Result<(), Failure> {
    let status = match timeout(limit, request(addr, tls)).await {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => {
            debug!(backend = %addr, "health check failed: {error}");
            return Err(Failure::NoResponse);
        }
        Err(_) => {
            debug!(backend = %addr, "health check timed out");
            return Err(Failure::NoResponse);
        }
    };
    match status {
        // Anonymous requests may be refused; an answer still proves the server works.
        200 | 401 | 403 => Ok(()),
        _ => {
            debug!(backend = %addr, status, "health check failed");
            Err(Failure::NotReady)
        }
    }
}

/// Sends the request and returns the HTTP status code.
async fn request(addr: SocketAddr, tls: &TlsConnector) -> io::Result<u16> {
    let tcp = TcpStream::connect(addr).await?;
    tcp.set_nodelay(true)?;
    let name = ServerName::try_from(SERVER_NAME).expect("valid name");
    let mut stream = tls.connect(name, tcp).await?;
    stream.write_all(REQUEST).await?;

    // "HTTP/1.1 200"
    let mut head = [0; 12];
    stream.read_exact(&mut head).await?;
    std::str::from_utf8(&head)
        .ok()
        .filter(|head| head.starts_with("HTTP/1."))
        .and_then(|head| head[9..].parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "not an HTTP response"))
}

/// Builds TLS settings from the CA file, and rebuilds them when it changes.
///
/// The settings are kept between checks so that TLS sessions can be resumed.
pub struct Tls {
    ca_file: PathBuf,
    ca: Option<Vec<u8>>,
    connector: TlsConnector,
}

impl Tls {
    pub fn new(ca_file: PathBuf) -> Self {
        Self {
            ca_file,
            ca: None,
            connector: insecure(),
        }
    }

    pub fn connector(&mut self) -> TlsConnector {
        match std::fs::read(&self.ca_file) {
            Ok(ca) if self.ca.as_ref() != Some(&ca) => {
                match verified(&ca) {
                    Ok(connector) => {
                        info!(file = %self.ca_file.display(), "loaded the cluster CA");
                        self.connector = connector;
                    }
                    Err(error) => {
                        warn!(file = %self.ca_file.display(), "cannot use the CA file: {error:#}");
                    }
                }
                self.ca = Some(ca);
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                warn!(file = %self.ca_file.display(), "cannot read the CA file: {error}");
            }
        }
        self.connector.clone()
    }
}

fn verified(ca: &[u8]) -> Result<TlsConnector> {
    let mut roots = RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(ca) {
        roots.add(certificate.context("invalid PEM")?)?;
    }
    ensure!(!roots.is_empty(), "no certificates found");
    let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config).into())
}

/// Used before the node has joined and received the CA. It only affects health
/// checks: they carry no credentials, and node clients verify TLS themselves.
fn insecure() -> TlsConnector {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports the default versions")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerification(provider)))
        .with_no_client_auth();
    Arc::new(config).into()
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
