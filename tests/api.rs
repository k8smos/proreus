//! Health checks, discovery and the whole proxy against fake API servers.

#![allow(clippy::unwrap_used)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use proreus::config::Config;
use proreus::forwarding::backends::{Backends, Failure, Policy};
use proreus::forwarding::credentials::Loader;
use proreus::forwarding::health::HealthCheckTimes;
use proreus::forwarding::proxy::ConnectionTimeouts;
use proreus::forwarding::{FixedValues, discovery, health};
use rcgen::{CertificateParams, CertifiedIssuer, KeyPair};
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::PrivateKeyDer;
use rustls::server::WebPkiClientVerifier;
use rustls::{RootCertStore, ServerConfig};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::{AbortHandle, JoinSet};
use tokio::time;
use tokio_rustls::server::TlsStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

const LIMIT: Duration = Duration::from_millis(500);
/// Reserved for documentation, so nothing answers there.
const DEAD_IP: &str = "192.0.2.1";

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
    listen_on(Ipv4Addr::LOCALHOST.into()).await
}

async fn listen_on(ip: IpAddr) -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind((ip, 0)).await.unwrap();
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
    let backends = Arc::new(Backends::new(Policy {
        failure_threshold: 3,
        success_threshold: 1,
        not_ready_grace: Duration::from_secs(30),
        removed_grace: Duration::from_secs(30),
    }));
    backends.update(&[dead], Instant::now());
    let mut claim = backends.pick(&[]).unwrap();
    backends.update(&[alive], Instant::now());

    let (_loader, credentials) = Loader::new(cluster.path("missing"));
    let interval = Duration::from_millis(10);
    let times = HealthCheckTimes {
        timeout: Duration::from_millis(50),
        ..HealthCheckTimes::default()
    };
    tokio::spawn(health::run(backends, interval, times, credentials));
    time::timeout(Duration::from_secs(5), claim.cut())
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

/// How often the fake API server sent the EndpointSlice, and how many watches it
/// accepted.
#[derive(Clone, Copy, Default)]
struct Sent {
    lists: u32,
    watches: u32,
    events: u32,
}

struct ApiServer {
    sent: watch::Receiver<Sent>,
    /// Aborting it also closes all connections.
    task: AbortHandle,
}

/// Serves `/readyz` and the EndpointSlice, only to clients with a certificate.
fn start_api_server(
    cluster: &Cluster,
    listener: TcpListener,
    slice: watch::Receiver<Value>,
) -> ApiServer {
    let acceptor = cluster.acceptor();
    let (sent, sent_receiver) = watch::channel(Sent::default());
    let sent = Arc::new(sent);
    let task = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        while let Ok((stream, _)) = listener.accept().await {
            let (acceptor, slice, sent) = (acceptor.clone(), slice.clone(), sent.clone());
            connections.spawn(async move {
                let Ok(mut stream) = acceptor.accept(stream).await else {
                    return;
                };
                let authenticated = stream.get_ref().1.peer_certificates().is_some();
                assert!(authenticated, "the client must present its certificate");
                serve_api(&mut stream, slice, &sent).await;
            });
        }
    });
    ApiServer {
        sent: sent_receiver,
        task: task.abort_handle(),
    }
}

async fn serve_api(
    stream: &mut TlsStream<TcpStream>,
    mut slice: watch::Receiver<Value>,
    sent: &watch::Sender<Sent>,
) {
    while let Some(request) = read_request(stream).await {
        if request == "GET /readyz HTTP/1.1" {
            let response = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
            stream.write_all(response.as_bytes()).await.unwrap();
            continue;
        }
        assert!(
            request.contains("fieldSelector=metadata.name%3Dkubernetes"),
            "RBAC with `resourceNames` would refuse {request}"
        );
        if request.contains("watch=true") {
            let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n";
            stream.write_all(head.as_bytes()).await.unwrap();
            sent.send_modify(|sent| sent.watches += 1);
            while slice.changed().await.is_ok() {
                let event = json!({"type": "MODIFIED", "object": *slice.borrow_and_update()});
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
            "items": [*slice.borrow_and_update()],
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

fn slice(ips: &[&str], port: u16) -> Value {
    json!({
        "apiVersion": "discovery.k8s.io/v1",
        "kind": "EndpointSlice",
        "metadata": {"name": "kubernetes", "namespace": "default", "resourceVersion": "2"},
        "addressType": "IPv4",
        "endpoints": ips.iter().map(|ip| json!({"addresses": [ip]})).collect::<Vec<_>>(),
        "ports": [{"name": "https", "port": port, "protocol": "TCP"}],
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

async fn wait_for_backends(backends: &Backends, expected: &[&str]) {
    let expected: Vec<SocketAddr> = expected
        .iter()
        .map(|ip| format!("{ip}:6443").parse().unwrap())
        .collect();
    let matches = async {
        while backends.addrs() != expected {
            time::sleep(Duration::from_millis(5)).await;
        }
    };
    if time::timeout(Duration::from_secs(5), matches)
        .await
        .is_err()
    {
        panic!("expected {expected:?}, got {:?}", backends.addrs());
    }
}

#[tokio::test]
async fn follows_the_api_server_list() {
    let cluster = Cluster::new();
    let (list, list_receiver) = watch::channel(slice(&["10.0.0.1", "10.0.0.2"], 6443));
    let (listener, server) = listen().await;
    let mut sent = start_api_server(&cluster, listener, list_receiver).sent;
    let saved_list = cluster.path("state/backends");
    std::fs::create_dir(cluster.path("state")).unwrap();
    std::fs::write(&saved_list, "10.0.0.8:6443\n").unwrap();

    let backends = Arc::new(Backends::new(Policy {
        failure_threshold: 1,
        success_threshold: 1,
        not_ready_grace: Duration::ZERO,
        removed_grace: Duration::ZERO,
    }));
    let (mut loader, credentials) = Loader::new(cluster.path("kubeconfig"));
    tokio::spawn(discovery::run(
        backends.clone(),
        vec!["10.0.0.9".into()],
        saved_list.clone(),
        credentials,
        server,
    ));

    wait_for_backends(&backends, &["10.0.0.8", "10.0.0.9"]).await;

    loader.reload().await;
    wait_for_backends(&backends, &["10.0.0.1", "10.0.0.2"]).await;

    backends.sweep(Instant::now());
    list.send_replace(slice(&["10.0.0.2", "10.0.0.3"], 6443));
    wait_for_backends(&backends, &["10.0.0.2", "10.0.0.3"]).await;
    let saved = std::fs::read_to_string(&saved_list).unwrap();
    assert_eq!(saved, "10.0.0.2:6443\n10.0.0.3:6443\n");

    let events = sent.borrow_and_update().events;
    list.send_replace(slice(&[], 6443));
    wait_until_sent(&mut sent, |sent| sent.events > events).await;
    let time_to_apply_the_event = Duration::from_millis(100);
    time::sleep(time_to_apply_the_event).await;
    wait_for_backends(&backends, &["10.0.0.2", "10.0.0.3"]).await;
    assert_eq!(std::fs::read_to_string(&saved_list).unwrap(), saved);

    list.send_replace(slice(&["10.0.0.2"], 6443));
    wait_for_backends(&backends, &["10.0.0.2"]).await;

    assert_eq!(
        sent.borrow().lists,
        1,
        "the first watch should still be open"
    );
    cluster.renew_client_certificate();
    loader.reload().await;
    wait_until_sent(&mut sent, |sent| sent.lists == 2).await;
}

/// A node whose clients use a proxy that runs as a whole.
///
/// The times are short: a dead backend is noticed after less than a second.
struct Node {
    local_endpoint: SocketAddr,
    saved_list: PathBuf,
    tls: TlsConnector,
}

impl Node {
    async fn start(cluster: &Cluster, seed: SocketAddr, removed_grace: Duration) -> Self {
        let (listener, local_endpoint) = listen().await;
        let (kubeconfig, saved_list) = (cluster.path("kubeconfig"), cluster.path("backends"));
        let config = format!(
            "
seeds = ['{seed}']
kubeconfig = '{}'
saved_list = '{}'
[health]
interval_ms = 20
",
            kubeconfig.display(),
            saved_list.display(),
        );
        let config = Config::parse(&config).unwrap();
        let fixed = FixedValues {
            policy: Policy {
                removed_grace,
                ..Policy::default()
            },
            health_check_times: HealthCheckTimes {
                timeout: Duration::from_millis(200),
                ..HealthCheckTimes::default()
            },
            connection_timeouts: ConnectionTimeouts {
                connect: Duration::from_millis(200),
                ..ConnectionTimeouts::default()
            },
        };
        let kubeconfig_dir = cluster.path("kubernetes");
        tokio::spawn(async move {
            let check_interval = Duration::from_secs(300);
            proreus::run(listener, config, fixed, &kubeconfig_dir, check_interval).await
        });

        let (mut loader, credentials) = Loader::new(kubeconfig);
        loader.reload().await;
        let tls = health::connector(credentials.borrow().as_ref()).unwrap();
        Self {
            local_endpoint,
            saved_list,
            tls,
        }
    }

    /// Sends one request through the proxy, like a node client.
    async fn reaches_the_api(&self) -> bool {
        health::check(self.local_endpoint, &self.tls, LIMIT)
            .await
            .is_ok()
    }

    async fn wait_until_it_reaches_the_api(&self) {
        let reached = async {
            while !self.reaches_the_api().await {
                time::sleep(Duration::from_millis(20)).await;
            }
        };
        time::timeout(Duration::from_secs(5), reached)
            .await
            .expect("the node should reach the API again");
    }

    /// The saved list shows which backend list the proxy received.
    async fn wait_for_list(&self, expected: &[SocketAddr]) {
        let mut expected = expected.to_vec();
        expected.sort();
        let expected: String = expected.iter().map(|addr| format!("{addr}\n")).collect();
        let received = async {
            while std::fs::read_to_string(&self.saved_list).ok().as_ref() != Some(&expected) {
                time::sleep(Duration::from_millis(5)).await;
            }
        };
        time::timeout(Duration::from_secs(5), received)
            .await
            .expect("the proxy should have received the list by now");
    }
}

/// An address of this machine that proreus accepts as a backend.
fn host_ip() -> IpAddr {
    let interfaces = if_addrs::get_if_addrs().unwrap();
    let mut ips = interfaces.iter().map(|interface| interface.ip());
    ips.find(|ip| ip.is_ipv4() && !ip.is_loopback())
        .expect("these tests need an IPv4 address that is not loopback")
}

#[tokio::test]
async fn whole_proxy_forwards_to_a_backend_that_serves_the_list() {
    let cluster = Cluster::new();
    let (listener, server) = listen_on(host_ip()).await;
    let ip = server.ip().to_string();
    let (_list, list_receiver) = watch::channel(slice(&[&ip], server.port()));
    start_api_server(&cluster, listener, list_receiver);

    let node = Node::start(&cluster, server, Duration::from_secs(30)).await;
    node.wait_for_list(&[server]).await;
    assert!(node.reaches_the_api().await);
}

/// The list shrinks to a dead backend, and is corrected later.
async fn assert_recovery_from_wrong_list(corrected_after: Duration, removed_grace: Duration) {
    let cluster = Cluster::new();
    let (listener, healthy) = listen_on(host_ip()).await;
    let ip = healthy.ip().to_string();
    let dead = SocketAddr::new(DEAD_IP.parse().unwrap(), healthy.port());
    let (list, list_receiver) = watch::channel(slice(&[&ip, DEAD_IP], healthy.port()));
    let server = start_api_server(&cluster, listener, list_receiver);
    let node = Node::start(&cluster, healthy, removed_grace).await;
    node.wait_for_list(&[healthy, dead]).await;

    list.send_replace(slice(&[DEAD_IP], healthy.port()));
    node.wait_for_list(&[dead]).await;
    time::sleep(corrected_after).await;
    list.send_replace(slice(&[&ip, DEAD_IP], healthy.port()));

    node.wait_until_it_reaches_the_api().await;
    node.wait_for_list(&[healthy, dead]).await;
    assert_eq!(
        server.sent.borrow().watches,
        1,
        "the healthy backend should have been kept, not found again through the seed"
    );
}

#[tokio::test]
async fn whole_proxy_recovers_when_a_wrong_list_is_corrected_within_the_grace_period() {
    let time_to_notice_the_dead_backend = Duration::from_secs(1);
    assert_recovery_from_wrong_list(time_to_notice_the_dead_backend, Duration::from_secs(30)).await;
}

#[tokio::test]
async fn whole_proxy_recovers_when_a_wrong_list_is_corrected_after_the_grace_period() {
    let longer_than_noticing_the_dead_backend = Duration::from_millis(1500);
    let time_to_cut_the_watch = Duration::from_secs(3);
    assert_recovery_from_wrong_list(time_to_cut_the_watch, longer_than_noticing_the_dead_backend)
        .await;
}

#[tokio::test]
async fn whole_proxy_recovers_when_the_grace_period_ends_before_the_dead_backend_is_noticed() {
    let longer_than_noticing_the_dead_backend = Duration::from_secs(2);
    assert_recovery_from_wrong_list(longer_than_noticing_the_dead_backend, Duration::ZERO).await;
}

/// The seed is not in the backend list, so the proxy forgets it at first.
#[tokio::test]
async fn whole_proxy_tries_the_seeds_again_when_no_known_backend_is_healthy() {
    let cluster = Cluster::new();
    let (seed_listener, seed) = listen_on(host_ip()).await;
    let (listed_listener, listed) = listen_on(host_ip()).await;
    let ip = seed.ip().to_string();
    let (list, list_receiver) = watch::channel(slice(&[&ip], listed.port()));
    start_api_server(&cluster, seed_listener, list_receiver.clone());
    let mut listed_server = start_api_server(&cluster, listed_listener, list_receiver);
    let node = Node::start(&cluster, seed, Duration::ZERO).await;
    node.wait_for_list(&[listed]).await;
    let left_the_seed = |sent: &Sent| sent.watches > 0;
    wait_until_sent(&mut listed_server.sent, left_the_seed).await;

    listed_server.task.abort();
    node.wait_until_it_reaches_the_api().await;
    list.send_replace(slice(&[&ip], seed.port()));
    node.wait_for_list(&[seed]).await;
}
