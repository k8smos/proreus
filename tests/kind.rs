//! Installs, switches and removes proreus on a real cluster.
//!
//! Needs kind, and Docker or Podman, so it only runs on request:
//! `cargo test --test kind -- --ignored`. For Podman, set
//! `KIND_EXPERIMENTAL_PROVIDER=podman`. The nodes run Linux, so on another system
//! set `PROREUS_BIN` to the path of a Linux binary.

#![allow(clippy::unwrap_used)]

use std::io::Write;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use std::{env, thread};

/// Not the name that people use for their own experiments: an existing cluster
/// with this name is deleted.
const CLUSTER: &str = "proreus-test";
const CONTROL_PLANE: &str = "proreus-test-control-plane";
const WORKER: &str = "proreus-test-worker";
const NODES: [&str; 2] = [CONTROL_PLANE, WORKER];
const CONFIG: &str = "
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
nodes: [{role: control-plane}, {role: worker}]
";

const KUBELET_CONF: &str = "cat /etc/kubernetes/kubelet.conf";
const KUBE_PROXY_CONFIG: &str = "kubectl get configmap kube-proxy --namespace kube-system \
    --output jsonpath='{.data}'";
const READY_NODES: &str = "kubectl get nodes --no-headers | grep --count ' Ready '";

struct Cluster {
    /// `docker` or `podman`.
    runtime: String,
    kubeconfig: tempfile::TempDir,
}

impl Cluster {
    fn create() -> Self {
        let cluster = Self {
            runtime: env::var("KIND_EXPERIMENTAL_PROVIDER").unwrap_or("docker".into()),
            kubeconfig: tempfile::tempdir().unwrap(),
        };
        cluster.delete();
        let mut kind = cluster
            .kind(&["create", "cluster", "--config=-", "--wait=5m"])
            .stdin(Stdio::piped())
            .spawn()
            .expect("kind should be installed");
        let mut stdin = kind.stdin.take().unwrap();
        stdin.write_all(CONFIG.as_bytes()).unwrap();
        drop(stdin);
        assert!(kind.wait().unwrap().success(), "cannot create the cluster");
        cluster
    }

    fn kind(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new("kind");
        command
            .args(arguments)
            .args(["--name", CLUSTER])
            .env("KUBECONFIG", self.kubeconfig.path().join("config"));
        command
    }

    fn delete(&self) {
        let _ = self.kind(&["delete", "cluster"]).status();
    }

    fn copy_binary(&self, node: &str) {
        let binary = match env::var("PROREUS_BIN") {
            Ok(binary) => binary,
            Err(_) if cfg!(target_os = "linux") => env!("CARGO_BIN_EXE_proreus").into(),
            Err(_) => panic!("set PROREUS_BIN to the path of a Linux binary"),
        };
        let target = format!("{node}:/usr/local/bin/proreus");
        let mut copy = Command::new(&self.runtime);
        let status = copy.args(["cp", &binary, &target]).status().unwrap();
        assert!(status.success(), "cannot copy {binary}");
    }

    fn try_run(&self, node: &str, script: &str) -> Output {
        Command::new(&self.runtime)
            .args(["exec", "--env=KUBECONFIG=/etc/kubernetes/admin.conf", node])
            .args(["sh", "-c", script])
            .output()
            .unwrap()
    }

    fn run(&self, node: &str, script: &str) -> String {
        let output = self.try_run(node, script);
        assert!(output.status.success(), "{node}: {script}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// Runs a command that must fail, and returns its error.
    fn refused(&self, node: &str, script: &str) -> String {
        let output = self.try_run(node, script);
        assert!(!output.status.success(), "{node}: {script}: {output:?}");
        String::from_utf8(output.stderr).unwrap()
    }

    fn wait_for(&self, node: &str, script: &str, expected: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let output = self.try_run(node, script);
            if str::from_utf8(&output.stdout).unwrap().trim() == expected {
                return;
            }
            assert!(Instant::now() < deadline, "{node}: {script}: {output:?}");
            thread::sleep(Duration::from_secs(1));
        }
    }

    /// Waits until all of the program's API server connections go to `address`.
    fn wait_for_connections(&self, node: &str, program: &str, address: &str) {
        let script = format!(
            "ss -Htnp state established | grep '\"{program}\"' | awk '{{print $4}}' \
                | grep -E ':(6443|6543)$' | sort --unique"
        );
        self.wait_for(node, &script, address);
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        self.delete();
    }
}

#[test]
#[ignore = "needs kind"]
fn installs_switches_and_uninstalls() {
    const PROREUS: &str = "127.0.0.1:6543";
    let cluster = Cluster::create();
    let kubelet_confs = NODES.map(|node| cluster.run(node, KUBELET_CONF));
    let kube_proxy_config = cluster.run(CONTROL_PLANE, KUBE_PROXY_CONFIG);

    for node in NODES {
        cluster.copy_binary(node);
    }
    cluster.run(CONTROL_PLANE, "proreus install");
    let error = cluster.refused(CONTROL_PLANE, "proreus enable kube-proxy");
    assert!(error.contains(WORKER), "{error}");
    cluster.run(WORKER, "proreus install");
    for node in NODES {
        cluster.wait_for_connections(node, "kubelet", PROREUS);
    }
    for program in ["kube-scheduler", "kube-controller"] {
        cluster.wait_for_connections(CONTROL_PLANE, program, PROREUS);
    }

    cluster.run(CONTROL_PLANE, "proreus enable kube-proxy");
    for node in NODES {
        cluster.wait_for_connections(node, "kube-proxy", PROREUS);
        let error = cluster.refused(node, "proreus uninstall");
        assert!(error.contains("disable kube-proxy"), "{error}");
    }

    cluster.run(CONTROL_PLANE, "proreus disable kube-proxy");
    assert_eq!(
        cluster.run(CONTROL_PLANE, KUBE_PROXY_CONFIG),
        kube_proxy_config
    );
    for (node, kubelet_conf) in NODES.into_iter().zip(kubelet_confs) {
        cluster.run(node, "proreus uninstall");
        assert_eq!(cluster.run(node, KUBELET_CONF), kubelet_conf);
        cluster.refused(node, "systemctl is-active proreus");
    }
    cluster.wait_for(CONTROL_PLANE, READY_NODES, "2");
}
