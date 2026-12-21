//! Health checks and discovery against a fake API server.

#![allow(clippy::unwrap_used)]

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use proreus::credentials::Loader;
use proreus::pool::{Failure, Policy, Pool};
use proreus::{config, discovery, health};
use rcgen::{CertificateParams, CertifiedIssuer, KeyPair};
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::PrivateKeyDer;
use rustls::server::WebPkiClientVerifier;
use rustls::{RootCertStore, ServerConfig};
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

const LIMIT: Duration = Duration::from_millis(500);

/// A certificate authority, plus a kubeconfig signed by it.
///
/// The kubeconfig is like a kubelet.conf: it keeps the certificate and the key in
/// one file, and names a server that must not be used.
struct Cluster {
    ca: CertifiedIssuer<'static, KeyPair>,
    dir: TempDir,
}

impl Cluster {
    fn new() -> Self {
        let _ = aws_lc_rs::default_provider().install_default();
        let mut params = CertificateParams::default();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap();
        let cluster = Self {
            ca,
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::write(cluster.path("ca.crt"), cluster.ca.pem()).unwrap();
        cluster.renew_client_certificate();
        let kubeconfig = "
apiVersion: v1
kind: Config
clusters:
  - name: test
    cluster: {server: 'https://192.0.2.1:6443', certificate-authority: ca.crt}
users:
  - name: node
    user: {client-certificate: client.pem, client-key: client.pem}
contexts:
  - name: node@test
    context: {cluster: test, user: node}
current-context: node@test
";
        std::fs::write(cluster.path("kubeconfig"), kubeconfig).unwrap();
        cluster
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn renew_client_certificate(&self) {
        let key = KeyPair::generate().unwrap();
        let params = CertificateParams::default();
        let certificate = params.signed_by(&key, &self.ca).unwrap();
        let pem = certificate.pem() + &key.serialize_pem();
        std::fs::write(self.path("client.pem"), pem).unwrap();
    }

    /// Accepts anonymous clients, but only certificates from this CA.
    fn acceptor(&self) -> TlsAcceptor {
        let provider = Arc::new(aws_lc_rs::default_provider());
        let mut roots = RootCertStore::empty();
        roots.add(self.ca.der().clone()).unwrap();
        let verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .allow_unauthenticated()
                .build()
                .unwrap();
        let key = KeyPair::generate().unwrap();
        let params = CertificateParams::new(["kubernetes".to_string()]).unwrap();
        let certificate = params.signed_by(&key, &self.ca).unwrap();
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(verifier)
            .with_single_cert(
                vec![certificate.der().clone()],
                PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
            )
            .unwrap();
        Arc::new(config).into()
    }
}

async fn listen() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    (listener, addr)
}

/// Reads one request and returns its first line.
async fn read_request(stream: &mut TlsStream<TcpStream>) -> Option<String> {
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        request.push(stream.read_u8().await.ok()?);
    }
    let request = String::from_utf8(request).unwrap();
    Some(request.lines().next().unwrap().to_string())
}

/// Answers every request with `status`.
async fn readyz_server(cluster: &Cluster, status: &'static str) -> SocketAddr {
    let acceptor = cluster.acceptor();
    let (listener, addr) = listen().await;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let Ok(mut stream) = acceptor.accept(stream).await else {
                continue;
            };
            let request = read_request(&mut stream).await.unwrap();
            assert_eq!(request, "GET /readyz HTTP/1.1");
            let response = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
            stream.write_all(response.as_bytes()).await.unwrap();
            let _ = stream.shutdown().await;
        }
    });
    addr
}

#[tokio::test]
async fn health_check_reads_the_status() {
    let cluster = Cluster::new();
    let (mut loader, credentials) = Loader::new(cluster.path("kubeconfig"));
    loader.reload().await;
    let tls = health::connector(credentials.borrow().as_ref()).unwrap();
    for (status, expected) in [
        ("200 OK", Ok(())),
        ("401 Unauthorized", Ok(())),
        ("403 Forbidden", Ok(())),
        ("500 Internal Server Error", Err(Failure::NotReady)),
    ] {
        let addr = readyz_server(&cluster, status).await;
        assert_eq!(health::check(addr, &tls, LIMIT).await, expected, "{status}");
    }
}

#[tokio::test]
async fn health_check_verifies_the_server_once_it_has_credentials() {
    let (cluster, other) = (Cluster::new(), Cluster::new());
    let addr = readyz_server(&other, "200 OK").await;
    let (mut loader, credentials) = Loader::new(cluster.path("kubeconfig"));

    let tls = health::connector(credentials.borrow().as_ref()).unwrap();
    assert_eq!(health::check(addr, &tls, LIMIT).await, Ok(()));

    loader.reload().await;
    let tls = health::connector(credentials.borrow().as_ref()).unwrap();
    assert_eq!(
        health::check(addr, &tls, LIMIT).await,
        Err(Failure::NoResponse)
    );
}

#[tokio::test]
async fn health_check_reports_no_response() {
    let _ = Cluster::new();
    let tls = health::connector(None).unwrap();
    let refused = listen().await.1;
    let (_never_accepts, silent) = listen().await;
    for addr in [refused, silent] {
        assert_eq!(
            health::check(addr, &tls, LIMIT).await,
            Err(Failure::NoResponse)
        );
    }
}

/// While etcd hangs, `/readyz` can take longer than the limit.
#[tokio::test]
async fn health_check_without_an_answer_after_the_handshake_is_not_ready() {
    let cluster = Cluster::new();
    let acceptor = cluster.acceptor();
    let (listener, addr) = listen().await;
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = acceptor.accept(stream).await.unwrap();
        read_request(&mut stream).await.unwrap();
        std::future::pending::<()>().await;
    });
    let tls = health::connector(None).unwrap();
    assert_eq!(
        health::check(addr, &tls, LIMIT).await,
        Err(Failure::NotReady)
    );
}

/// The backend list may drop a dead API server before enough checks have failed.
#[tokio::test]
async fn checks_continue_after_a_backend_is_removed() {
    let cluster = Cluster::new();
    let alive = readyz_server(&cluster, "200 OK").await;
    let (_never_accepts, dead) = listen().await;
    let pool = Arc::new(Pool::new(Policy {
        failure_threshold: 3,
        success_threshold: 1,
        not_ready_grace: Duration::from_secs(30),
        removed_grace: Duration::from_secs(30),
    }));
    pool.update(&[dead], Instant::now());
    let mut lease = pool.pick(&[]).unwrap();
    pool.update(&[alive], Instant::now());

    let (_loader, credentials) = Loader::new(cluster.path("missing"));
    let options = config::Health {
        interval_ms: 10,
        timeout_ms: 50,
        ..config::Health::default()
    };
    tokio::spawn(health::run(pool, options, credentials));
    time::timeout(Duration::from_secs(5), lease.cut())
        .await
        .expect("the connection should be cut long before the grace period ends");
}

#[tokio::test]
async fn credentials_reload_only_when_a_file_changes() {
    let cluster = Cluster::new();
    let (mut loader, mut credentials) = Loader::new(cluster.path("missing"));
    loader.reload().await;
    assert!(!credentials.has_changed().unwrap());

    (loader, credentials) = Loader::new(cluster.path("kubeconfig"));
    loader.reload().await;
    assert!(credentials.borrow_and_update().is_some());
    loader.reload().await;
    assert!(!credentials.has_changed().unwrap());

    cluster.renew_client_certificate();
    loader.reload().await;
    assert!(credentials.has_changed().unwrap());

    std::fs::write(cluster.path("client.pem"), "damaged").unwrap();
    loader.reload().await;
    assert!(credentials.borrow().is_some());
}

/// How often the fake API server sent the EndpointSlice.
#[derive(Clone, Copy, Default)]
struct Sent {
    lists: u32,
    events: u32,
}

/// Serves the EndpointSlice with the addresses in `ips`.
async fn slice_server(
    cluster: &Cluster,
    ips: watch::Receiver<Vec<&'static str>>,
) -> (SocketAddr, watch::Receiver<Sent>) {
    let acceptor = cluster.acceptor();
    let (listener, addr) = listen().await;
    let (sent, sent_receiver) = watch::channel(Sent::default());
    let sent = Arc::new(sent);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (acceptor, ips, sent) = (acceptor.clone(), ips.clone(), sent.clone());
            tokio::spawn(async move {
                let mut stream = acceptor.accept(stream).await.unwrap();
                let authenticated = stream.get_ref().1.peer_certificates().is_some();
                assert!(authenticated, "the client must present its certificate");
                serve_slice(&mut stream, ips, &sent).await;
            });
        }
    });
    (addr, sent_receiver)
}

async fn serve_slice(
    stream: &mut TlsStream<TcpStream>,
    mut ips: watch::Receiver<Vec<&'static str>>,
    sent: &watch::Sender<Sent>,
) {
    while let Some(request) = read_request(stream).await {
        assert!(
            request.contains("fieldSelector=metadata.name%3Dkubernetes"),
            "RBAC with `resourceNames` would refuse {request}"
        );
        if request.contains("watch=true") {
            let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n";
            stream.write_all(head.as_bytes()).await.unwrap();
            while ips.changed().await.is_ok() {
                let event = json!({"type": "MODIFIED", "object": slice(&ips.borrow_and_update())});
                let event = format!("{event}\n");
                let chunk = format!("{:x}\r\n{event}\r\n", event.len());
                if stream.write_all(chunk.as_bytes()).await.is_err() {
                    return;
                }
                sent.send_modify(|sent| sent.events += 1);
            }
            return;
        }
        let list = json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSliceList",
            "metadata": {"resourceVersion": "1"},
            "items": [slice(&ips.borrow_and_update())],
        });
        let list = list.to_string();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            list.len()
        );
        stream.write_all((head + &list).as_bytes()).await.unwrap();
        sent.send_modify(|sent| sent.lists += 1);
    }
}

fn slice(ips: &[&str]) -> serde_json::Value {
    json!({
        "apiVersion": "discovery.k8s.io/v1",
        "kind": "EndpointSlice",
        "metadata": {"name": "kubernetes", "namespace": "default", "resourceVersion": "2"},
        "addressType": "IPv4",
        "endpoints": ips.iter().map(|ip| json!({"addresses": [ip]})).collect::<Vec<_>>(),
        "ports": [{"name": "https", "port": 6443, "protocol": "TCP"}],
    })
}

async fn wait_until_sent(sent: &mut watch::Receiver<Sent>, condition: impl Fn(&Sent) -> bool) {
    time::timeout(
        Duration::from_secs(5),
        sent.wait_for(|sent| condition(sent)),
    )
    .await
    .expect("the API server should have been asked by now")
    .unwrap();
}

async fn wait_for_backends(pool: &Pool, expected: &[&str]) {
    let expected: Vec<SocketAddr> = expected
        .iter()
        .map(|ip| format!("{ip}:6443").parse().unwrap())
        .collect();
    let matches = async {
        while pool.addrs() != expected {
            time::sleep(Duration::from_millis(5)).await;
        }
    };
    if time::timeout(Duration::from_secs(5), matches)
        .await
        .is_err()
    {
        panic!("expected {expected:?}, got {:?}", pool.addrs());
    }
}

#[tokio::test]
async fn follows_the_api_server_list() {
    let cluster = Cluster::new();
    let (ips, ips_receiver) = watch::channel(vec!["10.0.0.1", "10.0.0.2"]);
    let (server, mut sent) = slice_server(&cluster, ips_receiver).await;
    let saved_list = cluster.path("state/backends");
    std::fs::create_dir(cluster.path("state")).unwrap();
    std::fs::write(&saved_list, "10.0.0.8:6443\n").unwrap();

    let pool = Arc::new(Pool::new(Policy {
        failure_threshold: 1,
        success_threshold: 1,
        not_ready_grace: Duration::ZERO,
        removed_grace: Duration::ZERO,
    }));
    let (mut loader, credentials) = Loader::new(cluster.path("kubeconfig"));
    tokio::spawn(discovery::run(
        pool.clone(),
        vec!["10.0.0.9".into()],
        saved_list.clone(),
        credentials,
        server,
    ));

    wait_for_backends(&pool, &["10.0.0.8", "10.0.0.9"]).await;

    loader.reload().await;
    wait_for_backends(&pool, &["10.0.0.1", "10.0.0.2"]).await;

    pool.sweep(Instant::now());
    ips.send_replace(vec!["10.0.0.2", "10.0.0.3"]);
    wait_for_backends(&pool, &["10.0.0.2", "10.0.0.3"]).await;
    let saved = std::fs::read_to_string(&saved_list).unwrap();
    assert_eq!(saved, "10.0.0.2:6443\n10.0.0.3:6443\n");

    let events = sent.borrow_and_update().events;
    ips.send_replace(vec![]);
    wait_until_sent(&mut sent, |sent| sent.events > events).await;
    let time_to_apply_the_event = Duration::from_millis(100);
    time::sleep(time_to_apply_the_event).await;
    wait_for_backends(&pool, &["10.0.0.2", "10.0.0.3"]).await;
    assert_eq!(std::fs::read_to_string(&saved_list).unwrap(), saved);

    ips.send_replace(vec!["10.0.0.2"]);
    wait_for_backends(&pool, &["10.0.0.2"]).await;

    assert_eq!(
        sent.borrow().lists,
        1,
        "the first watch should still be open"
    );
    cluster.renew_client_certificate();
    loader.reload().await;
    wait_until_sent(&mut sent, |sent| sent.lists == 2).await;
}
