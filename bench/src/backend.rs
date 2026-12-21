//! Simulated API servers.
//!
//! The first byte of a connection selects what it does: a TLS handshake reaches
//! a minimal Kubernetes API, [`BULK`] a download, and anything else an echo.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair};
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::PrivateKeyDer;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

/// Followed by the number of bytes to send, as a big-endian `u64`.
pub const BULK: u8 = b'B';
const TLS_HANDSHAKE: u8 = 0x16;

const KUBECONFIG: &str = "
apiVersion: v1
kind: Config
clusters:
  - name: bench
    cluster: {server: 'https://192.0.2.1:6443', certificate-authority: ca.crt}
users:
  - name: node
    user: {client-certificate: client.pem, client-key: client.pem}
contexts:
  - name: node@bench
    context: {cluster: bench, user: node}
current-context: node@bench
";

/// Serves every address, and writes a kubeconfig for them to `directory`.
///
/// The kubeconfig is written last, so its existence means the servers are ready.
pub async fn run(directory: &Path, addrs: &[&str]) -> Result<()> {
    let ips: Vec<&str> = addrs
        .iter()
        .filter_map(|addr| Some(addr.rsplit_once(':')?.0))
        .collect();
    let acceptor = write_certificates(directory, &ips)?;
    let api = Arc::new(Api::new(&ips));
    let mut servers = JoinSet::new();
    for addr in addrs {
        let listener = TcpListener::bind(addr).await.context("cannot listen")?;
        servers.spawn(serve(listener, acceptor.clone(), api.clone()));
    }
    fs::write(directory.join("kubeconfig"), KUBECONFIG)?;
    servers.join_all().await;
    Ok(())
}

fn write_certificates(directory: &Path, ips: &[&str]) -> Result<TlsAcceptor> {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    // OpenSSL takes a certificate for self-signed if it has the name of its issuer.
    params
        .distinguished_name
        .push(DnType::CommonName, "bench CA");
    let ca = CertifiedIssuer::self_signed(params, KeyPair::generate()?)?;
    fs::write(directory.join("ca.crt"), ca.pem())?;

    let key = KeyPair::generate()?;
    let certificate = CertificateParams::default().signed_by(&key, &ca)?;
    let pem = certificate.pem() + &key.serialize_pem();
    fs::write(directory.join("client.pem"), pem)?;

    let key = KeyPair::generate()?;
    let mut names = vec!["kubernetes".to_string()];
    names.extend(ips.iter().map(ToString::to_string));
    let certificate = CertificateParams::new(names)?.signed_by(&key, &ca)?;
    let key = PrivateKeyDer::try_from(key.serialize_der()).map_err(anyhow::Error::msg)?;
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(vec![certificate.der().clone()], key)?;
    Ok(Arc::new(config).into())
}

async fn serve(listener: TcpListener, acceptor: TlsAcceptor, api: Arc<Api>) {
    while let Ok((stream, _)) = listener.accept().await {
        let (acceptor, api) = (acceptor.clone(), api.clone());
        tokio::spawn(async move { handle(stream, acceptor, &api).await });
    }
}

async fn handle(mut stream: TcpStream, acceptor: TlsAcceptor, api: &Api) -> Result<()> {
    stream.set_nodelay(true)?;
    let mut first = [0];
    if stream.peek(&mut first).await? == 0 {
        return Ok(());
    }
    match first {
        [TLS_HANDSHAKE] => api.answer(&mut acceptor.accept(stream).await?).await,
        [BULK] => {
            stream.read_u8().await?;
            let bytes = stream.read_u64().await?;
            send(&mut stream, bytes).await
        }
        _ => echo(&mut stream).await,
    }
}

async fn send(stream: &mut TcpStream, bytes: u64) -> Result<()> {
    let buffer = vec![0; 256 * 1024];
    let mut left = usize::try_from(bytes)?;
    while left > 0 {
        let size = left.min(buffer.len());
        stream.write_all(&buffer[..size]).await?;
        left -= size;
    }
    Ok(())
}

async fn echo(stream: &mut TcpStream) -> Result<()> {
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let size = stream.read(&mut buffer).await?;
        if size == 0 {
            return Ok(());
        }
        stream.write_all(&buffer[..size]).await?;
    }
}

/// The parts of the Kubernetes API that proreus and local-apiserver-lb use.
struct Api {
    endpoint_slices: String,
    endpoints: String,
}

impl Api {
    fn new(ips: &[&str]) -> Self {
        let endpoints: Vec<Value> = ips.iter().map(|ip| json!({"addresses": [ip]})).collect();
        let endpoint_slices = json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSliceList",
            "metadata": {"resourceVersion": "1"},
            "items": [{
                "metadata": {
                    "name": "kubernetes",
                    "namespace": "default",
                    "resourceVersion": "1",
                },
                "addressType": "IPv4",
                "endpoints": endpoints,
                "ports": [{"name": "https", "port": 6443, "protocol": "TCP"}],
            }],
        });
        let addresses: Vec<Value> = ips.iter().map(|ip| json!({"ip": ip})).collect();
        let endpoints = json!({
            "apiVersion": "v1",
            "kind": "Endpoints",
            "metadata": {"name": "kubernetes", "namespace": "default"},
            "subsets": [{"addresses": addresses, "ports": [{"name": "https", "port": 6443}]}],
        });
        Self {
            endpoint_slices: endpoint_slices.to_string(),
            endpoints: endpoints.to_string(),
        }
    }

    async fn answer(&self, stream: &mut TlsStream<TcpStream>) -> Result<()> {
        loop {
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await?);
            }
            let request = String::from_utf8(request)?;
            let path = request.split(' ').nth(1).context("no path")?;
            if path.contains("watch=true") {
                return wait_without_events(stream).await;
            }
            let body = match path {
                _ if path.contains("/endpointslices") => &self.endpoint_slices,
                _ if path.contains("/endpoints/") => &self.endpoints,
                _ => "ok",
            };
            let length = body.len();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {length}\r\n\r\n{body}"
            );
            stream.write_all(response.as_bytes()).await?;
            if request.contains("Connection: close") {
                stream.shutdown().await?;
                return Ok(());
            }
        }
    }
}

/// Answers a watch, then leaves it open until the client closes it.
async fn wait_without_events(stream: &mut TlsStream<TcpStream>) -> Result<()> {
    let head =
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n";
    stream.write_all(head.as_bytes()).await?;
    stream.read_u8().await?;
    Ok(())
}
