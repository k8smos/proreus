//! What the whole proxy reports about the takeover of its node.

#![allow(clippy::unwrap_used)]

use std::fs::File;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use proreus::config::Config;
use proreus::forwarding::FixedValues;
use rustls::crypto::aws_lc_rs;
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio::time;
use tracing::subscriber::{self, DefaultGuard};

const CHECK_INTERVAL: Duration = Duration::from_millis(20);
const SEVERAL_CHECKS: Duration = Duration::from_millis(200);
/// Longer than the proxy waits before it tries again to serve metrics.
const LIMIT: Duration = Duration::from_secs(15);
const ORIGINAL: &str = "https://api.example.com:6443";

/// A node with a proxy that runs as a whole, but without a cluster.
struct Node {
    directory: TempDir,
    local_endpoint: SocketAddr,
    metrics: SocketAddr,
    log: File,
    /// Collects the log of this thread, on which the whole test runs.
    _logging: DefaultGuard,
}

impl Node {
    /// `kubeconfigs` are the names of files and the servers in them.
    async fn start(kubeconfigs: &[(&str, &str)]) -> Self {
        let log = tempfile::tempfile().unwrap();
        let writer = log.try_clone().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(writer)
            .finish();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let unused = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let node = Self {
            directory: tempfile::tempdir().unwrap(),
            local_endpoint: listener.local_addr().unwrap(),
            metrics: unused.local_addr().unwrap(),
            log,
            _logging: subscriber::set_default(subscriber),
        };
        drop(unused);
        for (file, server) in kubeconfigs {
            node.write(file, server);
        }

        let config = format!(
            "
seeds = ['192.0.2.1']
metrics_listen = '{}'
kubeconfig = '{}'
saved_list = '{}'
",
            node.metrics,
            node.path("does-not-exist").display(),
            node.path("backends").display(),
        );
        let config = Config::parse(&config).unwrap();
        let fixed = FixedValues::default();
        let directory = node.directory.path().to_owned();
        tokio::spawn(async move {
            proreus::run(listener, config, fixed, &directory, CHECK_INTERVAL).await
        });
        node
    }

    fn path(&self, file: &str) -> PathBuf {
        self.directory.path().join(file)
    }

    /// Replaces the file at once, so that no check sees half of it.
    fn write(&self, file: &str, server: &str) {
        self.write_modified_at(file, server, SystemTime::now());
    }

    fn write_modified_at(&self, file: &str, server: &str, modified: SystemTime) {
        let text = format!("clusters: [{{name: a, cluster: {{server: '{server}'}}}}]");
        let new = self.path("new");
        std::fs::write(&new, text).unwrap();
        let written = File::options().write(true).open(&new).unwrap();
        written.set_modified(modified).unwrap();
        std::fs::rename(new, self.path(file)).unwrap();
    }

    fn local(&self) -> String {
        format!("https://{}", self.local_endpoint)
    }

    /// The level and message of each line about a node client.
    fn log(&self) -> Vec<String> {
        use std::io::{Read, Seek};

        let mut log = self.log.try_clone().unwrap();
        let mut text = String::new();
        log.rewind().unwrap();
        log.read_to_string(&mut text).unwrap();
        text.lines()
            .filter(|line| line.contains("takeover::check"))
            .map(|line| {
                let line = line.split_once(' ').unwrap().1.trim_start();
                let line = line.replace("proreus::takeover::check: ", "");
                line.split(" kubeconfig=").next().unwrap().to_owned()
            })
            .collect()
    }

    /// Empty while the proxy does not serve metrics yet.
    async fn metrics(&self) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let Ok(mut client) = TcpStream::connect(self.metrics).await else {
            return String::new();
        };
        let request = b"GET /metrics HTTP/1.1\r\nHost: node\r\n\r\n";
        client.write_all(request).await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        assert!(response.contains("proreus_backend_healthy"), "{response}");
        response
    }

    /// The value of the metric for each node client, such as `kubelet 1`.
    async fn takeover_metrics(&self) -> Vec<String> {
        let metrics = self.metrics().await;
        metrics
            .lines()
            .filter_map(|line| line.strip_prefix("proreus_takeover_in_place{node_client=\""))
            .map(|sample| sample.replace("\"}", ""))
            .collect()
    }

    /// The connections to the local endpoint that ended because no API server exists.
    async fn rejected_connections(&self) -> Option<u32> {
        let metrics = self.metrics().await;
        let mut lines = metrics.lines();
        let value =
            lines.find_map(|line| line.strip_prefix("proreus_rejected_connections_total "))?;
        Some(value.parse().unwrap())
    }

    /// Writes a kubeconfig that is complete enough to send requests.
    fn write_kubelet_conf(&self) {
        let kubeconfig = format!(
            "
apiVersion: v1
kind: Config
clusters: [{{name: test, cluster: {{server: '{}'}}}}]
users: [{{name: node, user: {{}}}}]
contexts: [{{name: node@test, context: {{cluster: test, user: node}}}}]
current-context: node@test
",
            self.local()
        );
        std::fs::write(self.path("new"), kubeconfig).unwrap();
        std::fs::rename(self.path("new"), self.path("kubelet.conf")).unwrap();
    }

    async fn wait_for_takeover_metrics(&self, expected: &[&str]) {
        let shown = async {
            while self.takeover_metrics().await != expected {
                time::sleep(Duration::from_millis(5)).await;
            }
        };
        if time::timeout(LIMIT, shown).await.is_err() {
            assert_eq!(self.takeover_metrics().await, expected);
        }
    }

    async fn wait_for_log(&self, expected: &[&str]) {
        let logged = async {
            while self.log() != expected {
                time::sleep(Duration::from_millis(5)).await;
            }
        };
        if time::timeout(LIMIT, logged).await.is_err() {
            assert_eq!(self.log(), expected);
        }
    }
}

#[tokio::test]
async fn logs_each_change_of_the_takeover_once() {
    let node = Node::start(&[("kubelet.conf", ORIGINAL)]).await;
    let bypasses = "WARN kubelet bypasses proreus: it uses https://api.example.com:6443";
    let in_place = "INFO kubelet uses proreus";
    node.wait_for_log(&[bypasses]).await;

    node.write("kubelet.conf", &node.local());
    node.wait_for_log(&[bypasses, in_place]).await;

    node.write("kubelet.conf", ORIGINAL);
    node.wait_for_log(&[bypasses, in_place, bypasses]).await;

    time::sleep(SEVERAL_CHECKS).await;
    node.wait_for_log(&[bypasses, in_place, bypasses]).await;
}

#[tokio::test]
async fn shows_the_takeover_of_each_node_client_as_a_metric() {
    let node = Node::start(&[("kubelet.conf", ORIGINAL)]).await;
    let bypasses = "WARN kubelet bypasses proreus: it uses https://api.example.com:6443";
    node.wait_for_log(&[bypasses]).await;
    node.wait_for_takeover_metrics(&["kubelet 0"]).await;

    node.write("scheduler.conf", &node.local());
    node.write("kubelet.conf", &node.local());
    node.wait_for_log(&[bypasses, "INFO kubelet uses proreus"])
        .await;
    node.wait_for_takeover_metrics(&["kubelet 1", "kube-scheduler 1"])
        .await;

    std::fs::remove_file(node.path("kubelet.conf")).unwrap();
    node.wait_for_takeover_metrics(&["kube-scheduler 1"]).await;
}

#[tokio::test]
async fn remembers_what_it_logged_while_a_kubeconfig_is_missing() {
    let node = Node::start(&[("kubelet.conf", ORIGINAL)]).await;
    let bypasses = "WARN kubelet bypasses proreus: it uses https://api.example.com:6443";
    node.wait_for_takeover_metrics(&["kubelet 0"]).await;

    for (server, shown) in [
        (ORIGINAL, "kubelet 0"),
        (node.local().as_str(), "kubelet 1"),
    ] {
        std::fs::remove_file(node.path("kubelet.conf")).unwrap();
        node.wait_for_takeover_metrics(&[]).await;
        node.write("kubelet.conf", server);
        node.wait_for_takeover_metrics(&[shown]).await;
    }
    node.wait_for_log(&[bypasses, "INFO kubelet uses proreus"])
        .await;
}

#[tokio::test]
async fn reads_a_kubeconfig_again_only_when_its_modification_time_changed() {
    let node = Node::start(&[("kubelet.conf", ORIGINAL)]).await;
    let bypasses = "WARN kubelet bypasses proreus: it uses https://api.example.com:6443";
    node.wait_for_log(&[bypasses]).await;

    let path = node.path("kubelet.conf");
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    node.write_modified_at("kubelet.conf", &node.local(), modified);
    time::sleep(SEVERAL_CHECKS).await;
    node.wait_for_log(&[bypasses]).await;

    let earlier = modified - Duration::from_secs(60);
    node.write_modified_at("kubelet.conf", &node.local(), earlier);
    node.wait_for_log(&[bypasses, "INFO kubelet uses proreus"])
        .await;
}

#[tokio::test]
async fn warns_once_about_an_unusable_kubeconfig() {
    let node = Node::start(&[]).await;
    std::fs::write(node.path("kubelet.conf"), "clusters: []").unwrap();
    node.wait_for_takeover_metrics(&["kubelet 0"]).await;
    time::sleep(SEVERAL_CHECKS).await;
    let log = node.log();
    let [warning] = log.as_slice() else {
        panic!("expected one warning: {log:?}");
    };
    let expected = "WARN cannot tell whether kubelet bypasses proreus: ";
    assert!(warning.starts_with(expected), "{warning}");
}

/// Nothing but the check of kube-proxy connects to the local endpoint here.
#[tokio::test]
async fn only_a_cp_node_asks_the_cluster_about_kube_proxy() {
    let _ = aws_lc_rs::default_provider().install_default();
    let node = Node::start(&[]).await;
    node.write_kubelet_conf();
    node.wait_for_takeover_metrics(&["kubelet 1"]).await;
    // Longer than a connection takes to be rejected.
    time::sleep(Duration::from_secs(3)).await;
    assert_eq!(node.rejected_connections().await, Some(0));

    node.write("controller-manager.conf", &node.local());
    let asked = async {
        while node.rejected_connections().await == Some(0) {
            time::sleep(Duration::from_millis(20)).await;
        }
    };
    time::timeout(LIMIT, asked)
        .await
        .expect("a CP node should ask the cluster");
    // Without an answer, there is nothing to report.
    node.wait_for_takeover_metrics(&["kubelet 1", "kube-controller-manager 1"])
        .await;
    assert_eq!(node.log(), [""; 0]);
}
