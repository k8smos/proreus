//! Breaks CP nodes of a real cluster, and checks that node clients keep
//! working through proreus.
//!
//! Takes about 15 minutes and 4 GB of memory, so it runs every day instead of on
//! pull requests, and on request: `cargo test --test kind_failures -- --ignored
//! --nocapture`. `tests/kind.rs` explains how to use Podman, or a system other than
//! Linux.
//!
//! A failure is never tried again. The other failures are still tested, and all
//! results are reported at the end, so that an unreliable one is noticed.

#![allow(clippy::unwrap_used)]

use std::cell::RefCell;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use std::{env, thread};

/// An existing cluster and network with this name are deleted.
const CLUSTER: &str = "proreus-failures";
/// The API is observed from here, so only a restart of all CP nodes affects it.
const OBSERVER: &str = "proreus-failures-control-plane";
const BROKEN: &str = "proreus-failures-control-plane2";
const REPLACED: &str = "proreus-failures-control-plane3";
const CP_NODES: [&str; 3] = [OBSERVER, BROKEN, REPLACED];
const WORKERS: [&str; 2] = ["proreus-failures-worker", "proreus-failures-worker2"];
const CONFIG: &str = "
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
nodes:
- role: control-plane
- role: control-plane
- role: control-plane
- role: worker
- role: worker
";
/// Docker only accepts fixed addresses in a network with a chosen subnet.
const SUBNET: &str = "10.133.6.0/24";

const LOCAL_ENDPOINT: &str = "127.0.0.1:6543";
/// Uses the API server of the same node, without proreus or the load balancer of kind.
const KUBECTL: &str = "kubectl --server=https://127.0.0.1:6443 --request-timeout=5s";
const METRICS: &str = "curl --silent --max-time 3 http://127.0.0.1:6544/metrics";

const STOP_API_SERVER: &str = "mv /etc/kubernetes/manifests/kube-apiserver.yaml /root/";
const START_API_SERVER: &str = "mv /root/kube-apiserver.yaml /etc/kubernetes/manifests/";
const PAUSE_ETCD: &str = "pkill --signal STOP --exact etcd";
const RESUME_ETCD: &str = "pkill --signal CONT --exact etcd";
/// Drops packets instead of disconnecting the container, which would change its address.
const CUT_NETWORK: &str = "iptables --insert INPUT --in-interface eth0 --jump DROP
    iptables --insert OUTPUT --out-interface eth0 --jump DROP";
const RESTORE_NETWORK: &str = "iptables --delete INPUT --in-interface eth0 --jump DROP
    iptables --delete OUTPUT --out-interface eth0 --jump DROP";

/// For everything that has no limit in the design, such as the start of a CP node.
const RECOVERY_LIMIT: Duration = Duration::from_secs(240);
/// How long connections to a failed backend may last: up to 25 seconds until it is
/// unhealthy, 15 more if it still responds, and some time to look.
const CUT_LIMIT: Duration = Duration::from_secs(60);
/// A node becomes `NotReady` 50 seconds after its last heartbeat. If the leading
/// controller-manager fails as well, it takes about 15 seconds longer.
const FAILURE_DURATION: Duration = Duration::from_secs(90);
/// A worker may use the load balancer of kind, its seed, for the first 30 seconds.
const SPREAD_LIMIT: Duration = Duration::from_secs(45);
/// Long enough that every backend is unhealthy.
const OUTAGE: Duration = Duration::from_secs(30);

/// The Ready condition of a node.
#[derive(Clone, Debug, PartialEq)]
struct Readiness {
    node: String,
    status: String,
    since: String,
}

struct Cluster {
    /// `docker` or `podman`.
    runtime: String,
    kubeconfig: tempfile::TempDir,
}

impl Cluster {
    fn create() -> Self {
        use std::io::Write;

        let cluster = Self {
            runtime: env::var("KIND_EXPERIMENTAL_PROVIDER").unwrap_or("docker".into()),
            kubeconfig: tempfile::tempdir().unwrap(),
        };
        cluster.delete();
        cluster.runtime(&["network", "create", "--subnet", SUBNET, CLUSTER]);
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
            .env("KUBECONFIG", self.kubeconfig.path().join("config"))
            .env("KIND_EXPERIMENTAL_DOCKER_NETWORK", CLUSTER)
            .env("KIND_EXPERIMENTAL_PODMAN_NETWORK", CLUSTER);
        command
    }

    fn delete(&self) {
        let _ = self.kind(&["delete", "cluster"]).status();
        let _ = Command::new(&self.runtime)
            .args(["network", "rm", CLUSTER])
            .output();
    }

    fn runtime(&self, arguments: &[&str]) -> String {
        let mut command = Command::new(&self.runtime);
        let output = command.args(arguments).output().unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn try_run(&self, node: &str, script: &str) -> Output {
        Command::new(&self.runtime)
            .args(["exec", "--env=KUBECONFIG=/etc/kubernetes/admin.conf", node])
            .args(["sh", "-ec", script])
            .output()
            .unwrap()
    }

    fn run(&self, node: &str, script: &str) -> String {
        let output = self.try_run(node, script);
        assert!(output.status.success(), "{node}: {script}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// Installs proreus on all nodes, and lets kube-proxy use it.
    fn install(&self) {
        let binary = match env::var("PROREUS_BIN") {
            Ok(binary) => binary,
            Err(_) if cfg!(target_os = "linux") => env!("CARGO_BIN_EXE_proreus").into(),
            Err(_) => panic!("set PROREUS_BIN to the path of a Linux binary"),
        };
        for node in nodes() {
            self.runtime(&["cp", &binary, &format!("{node}:/usr/local/bin/proreus")]);
        }
        for node in CP_NODES {
            self.run(node, "proreus install");
        }
        for_each(WORKERS, |node| {
            self.run(node, "proreus install");
        });
        for_each(nodes(), |node| {
            self.run(
                node,
                "echo 'metrics_listen = \"127.0.0.1:6544\"' >> /etc/proreus/config.toml
                systemctl restart proreus",
            );
            wait_until(RECOVERY_LIMIT, || {
                let output = self.try_run(node, METRICS);
                check(output.status.success(), format!("{node}: {output:?}"))
            });
        });
        self.run(OBSERVER, "proreus enable kube-proxy");
    }

    fn address(&self, node: &str) -> String {
        let format = "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}";
        let address = self.runtime(&["inspect", "--format", format, node]);
        address.trim().into()
    }

    fn try_readiness(&self) -> Result<Vec<Readiness>, String> {
        let condition = |field| format!("{{.status.conditions[?(@.type==\"Ready\")].{field}}}");
        let script = format!(
            "{KUBECTL} get nodes --output jsonpath='{{range .items[*]}}{{.metadata.name}} {} {}\
                {{\"\\n\"}}{{end}}'",
            condition("status"),
            condition("lastTransitionTime"),
        );
        let output = self.try_run(OBSERVER, &script);
        check(output.status.success(), format!("{output:?}"))?;
        let lines = String::from_utf8(output.stdout).unwrap();
        let readiness = lines.lines().map(|line| {
            let fields: Vec<_> = line.split(' ').map(String::from).collect();
            let [node, status, since] = fields.try_into().unwrap();
            Readiness {
                node,
                status,
                since,
            }
        });
        Ok(readiness.collect())
    }

    fn readiness(&self) -> Vec<Readiness> {
        self.try_readiness().unwrap()
    }

    fn wait_until_ready(&self) {
        wait_until(RECOVERY_LIMIT, || {
            let readiness = self.try_readiness()?;
            let ready = readiness.iter().filter(|node| node.status == "True");
            let all = ready.count() == nodes().count();
            check(all, format!("not all nodes are ready: {readiness:?}"))
        });
    }

    /// Fails if a node was not `Ready` in between, even if it is again.
    fn assert_stayed_ready(&self, before: &[Readiness], except: Option<&str>) {
        let now = self.readiness();
        for node in before {
            if Some(node.node.as_str()) != except {
                assert_eq!(node.status, "True", "{before:?}");
                assert!(now.contains(node), "before: {node:?}, now: {now:?}");
            }
        }
    }

    /// Waits until every kubelet has renewed the Lease of its node. A node stays
    /// `Ready` for a while without this.
    fn wait_for_heartbeats(&self) {
        let leases = || {
            let script = format!(
                "{KUBECTL} get leases --namespace kube-node-lease \
                    --output jsonpath='{{range .items[*]}}{{.metadata.name}} {{.spec.renewTime}}\
                    {{\"\\n\"}}{{end}}'"
            );
            let output = self.try_run(OBSERVER, &script);
            let leases = String::from_utf8(output.stdout).unwrap();
            let leases: Vec<_> = leases.lines().map(String::from).collect();
            let complete = output.status.success() && leases.len() == nodes().count();
            check(complete, format!("{leases:?}, {:?}", output.stderr))?;
            Ok::<_, String>(leases)
        };
        let before = RefCell::new(None);
        wait_until(RECOVERY_LIMIT, || {
            let now = leases()?;
            let mut before = before.borrow_mut();
            let before = before.get_or_insert_with(|| now.clone());
            let renewed = before.iter().all(|lease| !now.contains(lease));
            check(renewed, format!("before: {before:?}, now: {now:?}"))
        });
    }

    /// Waits until all connections of the node clients go to the local endpoint.
    fn wait_for_node_clients(&self, node: &str) {
        let mut programs = vec!["kubelet", "kube-proxy"];
        if CP_NODES.contains(&node) {
            programs.extend(["kube-scheduler", "kube-controller"]);
        }
        for program in programs {
            let script = format!(
                "ss -Htnp state established | grep '\"{program}\"' | awk '{{print $4}}' \
                    | grep -E ':(6443|6543)$' | sort --unique"
            );
            wait_until(RECOVERY_LIMIT, || {
                let addresses = self.run(node, &script);
                let expected = addresses.trim() == LOCAL_ENDPOINT;
                check(
                    expected,
                    format!("{node}: {program} uses {}", addresses.trim()),
                )
            });
        }
    }

    /// Waits until the backend list has exactly these addresses, and all are healthy.
    /// One that returns to the list is not used before.
    fn wait_for_backends(&self, node: &str, addresses: &[String]) {
        wait_until(RECOVERY_LIMIT, || {
            let backends = parse_backends(&self.run(node, METRICS), "healthy");
            let expected = backends.len() == addresses.len()
                && backends
                    .iter()
                    .all(|(address, healthy)| *healthy == 1 && addresses.contains(address));
            check(expected, format!("{node}: healthy: {backends:?}"))
        });
    }

    /// Waits until proreus has no connection to `address` left. Health checks only
    /// have one for a moment.
    fn wait_for_cut(&self, node: &str, address: &str) {
        let script = format!("ss -Htnp state established dst {address} | grep '\"proreus\"'");
        wait_until(CUT_LIMIT, || {
            let output = self.try_run(node, &script);
            let none = output.stdout.is_empty() && output.stderr.is_empty();
            check(none, format!("{node}: {output:?}"))
        });
    }

    /// Checks that health checks made proreus cut the connections of the workers.
    /// `TCP_USER_TIMEOUT` would also have ended them, only later.
    fn assert_cut_without_response(&self, address: &str) {
        for node in WORKERS {
            let log = self.run(
                node,
                "journalctl --sync
                journalctl --output cat _SYSTEMD_INVOCATION_ID=$(systemctl show \
                    --property InvocationID --value proreus)",
            );
            let cut = log.lines().any(|line| {
                line.contains("cutting connections")
                    && line.contains(&format!("backend={address}:6443 "))
                    && line.contains("reason=\"no response\"")
            });
            assert!(cut, "{node}: not cut by health checks: {log}");
        }
    }

    /// Opens a connection to the local endpoint, and checks that `address` is in use
    /// then. Restarting a node client would prove less: it opens several connections,
    /// and may only keep one to another backend.
    fn assert_new_connections_use(&self, node: &str, address: &str) {
        let script = format!(
            "exec bash -ec 'exec 3<>/dev/tcp/{}; sleep 1; {METRICS}'",
            LOCAL_ENDPOINT.replace(':', "/")
        );
        let metrics = self.run(node, &script);
        let backends = parse_backends(&metrics, "connections");
        let used = backends.iter().any(|(a, n)| a == address && *n > 0);
        assert!(used, "{node}: {address} is not used: {backends:?}");
    }

    /// Prepares a test: spreads all connections again, so that every failure hits some
    /// of them. CP nodes use their local backend, and workers use all backends.
    fn settle(&self) {
        self.wait_until_ready();
        for_each(nodes(), |node| {
            // The balance is only statistical, so a worker may need several starts.
            wait_until(RECOVERY_LIMIT, || {
                self.run(node, "systemctl restart proreus");
                poll(SPREAD_LIMIT, || self.check_spread(node))
            });
            self.wait_for_node_clients(node);
        });
        self.wait_for_heartbeats();
    }

    fn check_spread(&self, node: &str) -> Result<(), String> {
        let local = self.address(node);
        let output = self.try_run(node, METRICS);
        let metrics = String::from_utf8(output.stdout).unwrap();
        let backends = parse_backends(&metrics, "connections");
        let expected = backends.len() == CP_NODES.len()
            && backends.iter().all(|(address, connections)| {
                (*connections > 0) == (WORKERS.contains(&node) || *address == local)
            });
        check(expected, format!("{node}: connections: {backends:?}"))
    }

    /// Checks that `BROKEN` is in use again after its failure.
    fn assert_recovers(&self) {
        // Its API server may have failed so often that kubelet waits for minutes
        // before it starts it again. A new kubelet does not know that.
        self.run(BROKEN, "systemctl restart kubelet");
        let addresses = CP_NODES.map(|node| self.address(node));
        for_each(nodes(), |node| {
            self.wait_for_backends(node, &addresses);
        });
        self.assert_new_connections_use(BROKEN, &self.address(BROKEN));
        self.wait_until_ready();
    }

    /// Breaks the backend on `BROKEN` with a script while all nodes stay `Ready`.
    fn check_failed_backend(&self, script: &str) {
        let readiness = self.readiness();
        let address = self.address(BROKEN);
        let start = Instant::now();
        self.run(BROKEN, script);
        for_each(nodes(), |node| self.wait_for_cut(node, &address));

        thread::sleep(FAILURE_DURATION.saturating_sub(start.elapsed()));
        self.assert_stayed_ready(&readiness, None);
        for_each(nodes(), |node| {
            self.wait_for_cut(node, &address);
            self.wait_for_node_clients(node);
        });
    }

    fn check_stopped_api_server(&self) {
        self.check_failed_backend(STOP_API_SERVER);
        self.run(BROKEN, START_API_SERVER);
        self.assert_recovers();
    }

    fn check_paused_etcd(&self) {
        self.check_failed_backend(PAUSE_ETCD);
        self.run(BROKEN, RESUME_ETCD);
        self.assert_recovers();
    }

    /// The other nodes do not notice. The CP node itself is lost until the network
    /// is back.
    fn check_cut_network(&self) {
        let readiness = self.readiness();
        let address = self.address(BROKEN);
        self.run(BROKEN, CUT_NETWORK);
        for_each(nodes().filter(|node| *node != BROKEN), |node| {
            self.wait_for_cut(node, &address);
        });
        self.assert_cut_without_response(&address);
        // By now, any other node that lost the API would not be ready either.
        wait_until(RECOVERY_LIMIT, || {
            let readiness = self.try_readiness()?;
            let lost = readiness
                .iter()
                .any(|node| node.node == BROKEN && node.status != "True");
            check(lost, format!("{BROKEN} is still ready: {readiness:?}"))
        });
        self.assert_stayed_ready(&readiness, Some(BROKEN));

        self.run(BROKEN, RESTORE_NETWORK);
        self.wait_until_ready();
        self.wait_for_node_clients(BROKEN);
        self.assert_recovers();
        for_each(nodes(), |node| self.wait_for_node_clients(node));
        self.assert_stayed_ready(&readiness, Some(BROKEN));
    }

    fn check_replaced_cp_node(&self) {
        let readiness = self.readiness();
        let mut addresses = CP_NODES.map(|node| self.address(node)).to_vec();
        let address = addresses.pop().unwrap();
        // Every CP node needs the same keys. kind copies them in the same way.
        self.run(
            REPLACED,
            "mkdir --parents /root/pki/etcd && cd /etc/kubernetes/pki
            cp ca.* sa.* front-proxy-ca.* /root/pki/ && cp etcd/ca.* /root/pki/etcd/
            kubeadm reset --force",
        );
        self.run(OBSERVER, &format!("{KUBECTL} delete node {REPLACED}"));
        for_each(nodes().filter(|node| *node != REPLACED), |node| {
            self.wait_for_backends(node, &addresses);
            self.wait_for_cut(node, &address);
        });

        self.run(
            REPLACED,
            "cp --recursive /root/pki /etc/kubernetes/ && rm --recursive /root/pki
            kubeadm join --config /kind/kubeadm.conf
            proreus install",
        );
        addresses.push(address.clone());
        for_each(nodes(), |node| {
            self.wait_for_backends(node, &addresses);
            self.wait_for_node_clients(node);
        });
        for node in WORKERS {
            self.assert_new_connections_use(node, &address);
        }
        self.wait_until_ready();
        self.assert_stayed_ready(&readiness, Some(REPLACED));
    }

    /// Kills all CP nodes at once and starts them again with the same addresses, as
    /// machines would have. A container gets a new one, which breaks etcd.
    fn check_restarted_cp_nodes(&self) {
        const KUBELET: &str = "systemctl show --property MainPID --value kubelet";
        let kubelets = WORKERS.map(|node| self.run(node, KUBELET));
        let addresses = CP_NODES.map(|node| self.address(node));
        self.runtime(&[["kill"].as_slice(), &CP_NODES].concat());
        for (node, address) in CP_NODES.into_iter().zip(&addresses) {
            self.runtime(&["network", "disconnect", CLUSTER, node]);
            self.runtime(&["network", "connect", "--ip", address, CLUSTER, node]);
        }
        thread::sleep(OUTAGE);
        self.runtime(&[["start"].as_slice(), &CP_NODES].concat());
        assert_eq!(CP_NODES.map(|node| self.address(node)), addresses);

        // The API may still show the state from before.
        self.wait_for_heartbeats();
        self.wait_until_ready();
        for_each(nodes(), |node| {
            self.wait_for_backends(node, &addresses);
            self.wait_for_node_clients(node);
        });
        assert_eq!(WORKERS.map(|node| self.run(node, KUBELET)), kubelets);
    }

    /// Runs a step in a thread, so that a panic does not end the whole test.
    fn passes(&self, step: impl Fn(&Self) + Send) -> bool {
        let result = thread::scope(|scope| scope.spawn(|| step(self)).join());
        if result.is_err() {
            self.print_state();
        }
        result.is_ok()
    }

    /// Repairs what a failed test left behind, so that it does not affect the next one.
    /// It cannot add a CP node again, so that test comes last.
    fn undo(&self) {
        let _ = Command::new(&self.runtime)
            .arg("start")
            .args(CP_NODES)
            .output();
        for script in [
            START_API_SERVER,
            RESUME_ETCD,
            RESTORE_NETWORK,
            "systemctl restart kubelet",
        ] {
            self.try_run(BROKEN, script);
        }
    }

    /// The cluster is deleted at the end, so this is all that is left to find a cause.
    fn print_state(&self) {
        let print = |node: &str, script: &str| {
            let output = self.try_run(node, script);
            println!("--- {node}: {script}");
            println!("{}", String::from_utf8_lossy(&output.stdout));
            println!("{}", String::from_utf8_lossy(&output.stderr));
        };
        for command in [
            "get nodes",
            "get pods --namespace kube-system --output wide",
            "get events --namespace kube-system --sort-by .lastTimestamp",
            "logs --namespace kube-system --selector k8s-app=kube-proxy --prefix",
        ] {
            print(OBSERVER, &format!("{KUBECTL} {command}"));
        }
        for node in nodes() {
            print(node, "ss -Htnp state established | grep -E ':(6443|6543) '");
            print(
                node,
                "journalctl --unit proreus --output cat --since -5min | tail --lines 50",
            );
        }
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        self.delete();
    }
}

fn nodes() -> impl Iterator<Item = &'static str> {
    CP_NODES.into_iter().chain(WORKERS)
}

/// A metric of every backend in the list, by address.
fn parse_backends(metrics: &str, metric: &str) -> Vec<(String, usize)> {
    let prefix = format!("proreus_backend_{metric}{{backend=\"");
    let backends = metrics.lines().filter_map(|line| {
        let (address, value) = line.strip_prefix(&prefix)?.split_once(":6443\"} ")?;
        Some((address.into(), value.parse().unwrap()))
    });
    backends.collect()
}

/// Runs `action` for all nodes at the same time.
fn for_each(nodes: impl IntoIterator<Item = &'static str>, action: impl Fn(&'static str) + Sync) {
    let action = &action;
    thread::scope(|scope| {
        for node in nodes {
            scope.spawn(move || action(node));
        }
    });
}

fn check(condition: bool, error: String) -> Result<(), String> {
    if condition { Ok(()) } else { Err(error) }
}

fn wait_until(limit: Duration, condition: impl Fn() -> Result<(), String>) {
    if let Err(error) = poll(limit, condition) {
        panic!("{error}");
    }
}

/// Checks a condition until it is met, or returns its last error after `limit`.
fn poll(limit: Duration, condition: impl Fn() -> Result<(), String>) -> Result<(), String> {
    let deadline = Instant::now() + limit;
    loop {
        let result = condition();
        if result.is_ok() || Instant::now() >= deadline {
            return result;
        }
        thread::sleep(Duration::from_secs(1));
    }
}

#[test]
#[ignore = "needs kind, and takes about 15 minutes"]
fn node_clients_survive_failures() {
    type Failure = (&'static str, fn(&Cluster));
    const FAILURES: [Failure; 5] = [
        ("API server stopped", Cluster::check_stopped_api_server),
        ("etcd paused", Cluster::check_paused_etcd),
        ("network of a CP node cut", Cluster::check_cut_network),
        ("all CP nodes restarted", Cluster::check_restarted_cp_nodes),
        ("CP node removed and added", Cluster::check_replaced_cp_node),
    ];
    let cluster = Cluster::create();
    assert!(cluster.passes(Cluster::install), "cannot install proreus");

    let results = FAILURES.map(|(name, test)| {
        println!("=== {name}");
        let start = Instant::now();
        let passed = cluster.passes(|cluster| {
            cluster.settle();
            test(cluster);
        });
        if !passed {
            cluster.undo();
        }
        (name, passed, start.elapsed().as_secs())
    });
    for (name, passed, seconds) in results {
        let result = if passed { "passed" } else { "FAILED" };
        println!("{result} after {seconds} s: {name}");
    }
    assert!(results.iter().all(|(_, passed, _)| *passed));
}
