//! The node clients that proreus takes over: restarting them, and proving that they are connected.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use tokio::time;

use crate::takeover::policy::OpenConnections;

/// A static Pod that crashed before may only restart after a back-off.
const RESTART_LIMIT: Duration = Duration::from_secs(180);

/// Where kubeadm writes the kubeconfigs of node clients.
pub const KUBECONFIG_DIR: &str = "/etc/kubernetes";

/// A process that reaches the API server through its own kubeconfig.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NodeClient {
    Kubelet,
    Scheduler,
    ControllerManager,
}

impl NodeClient {
    /// In the order to take them over.
    pub const ALL: [Self; 3] = [Self::Kubelet, Self::Scheduler, Self::ControllerManager];

    /// The node clients on this node, in the order to take them over.
    pub fn on_this_node() -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|node_client| node_client.kubeconfig().exists())
            .collect()
    }

    pub fn kubeconfig(self) -> PathBuf {
        Path::new(KUBECONFIG_DIR).join(self.file_name())
    }

    pub fn file_name(self) -> &'static str {
        match self {
            Self::Kubelet => "kubelet.conf",
            Self::Scheduler => "scheduler.conf",
            Self::ControllerManager => "controller-manager.conf",
        }
    }

    pub fn process(self) -> &'static str {
        match self {
            Self::Kubelet => "kubelet",
            Self::Scheduler => "kube-scheduler",
            Self::ControllerManager => "kube-controller-manager",
        }
    }

    /// Waits for a node client that has not started yet, such as just after joining.
    pub async fn wait_until_running(self) -> Result<()> {
        ensure!(
            wait_until(RESTART_LIMIT, || !self.pids().is_empty()).await,
            "{} is not running, and did not start within {} s",
            self.process(),
            RESTART_LIMIT.as_secs()
        );
        Ok(())
    }

    /// Whether the node client is connected to `server` right now.
    pub fn is_connected(self, server: SocketAddr) -> Result<bool> {
        let connected = established(&fs::read_to_string("/proc/self/net/tcp")?, &[server]);
        let mut open = self.pids().into_iter().flat_map(sockets);
        Ok(open.any(|inode| connected.contains(&inode)))
    }

    /// Restarts the node client and waits until it holds a connection to one of `servers`.
    pub async fn restart(self, servers: &[SocketAddr]) -> Result<()> {
        let old = self.pids();
        if self == Self::Kubelet {
            systemctl(&["restart", "kubelet"])?;
        } else {
            // kubelet starts a static Pod's container again when its process ends.
            for pid in &old {
                run("kill", &[&pid.to_string()])?;
            }
        }
        self.wait_until_connected(&old, servers).await
    }

    async fn wait_until_connected(self, old: &HashSet<u32>, servers: &[SocketAddr]) -> Result<()> {
        let deadline = Instant::now() + RESTART_LIMIT;
        let mut connections = OpenConnections::default();
        while Instant::now() < deadline {
            let table = fs::read_to_string("/proc/self/net/tcp")?;
            let connected = established(&table, servers);
            let open: HashSet<u64> = self
                .pids()
                .difference(old)
                .flat_map(|&pid| sockets(pid))
                .filter(|inode| connected.contains(inode))
                .collect();
            connections.update(&open, Instant::now());
            if connections.any_stable(Instant::now()) {
                return Ok(());
            }
            time::sleep(Duration::from_secs(1)).await;
        }
        bail!(
            "{} did not keep a connection to {servers:?} within {} s",
            self.process(),
            RESTART_LIMIT.as_secs()
        )
    }

    fn pids(self) -> HashSet<u32> {
        let argument = format!("--kubeconfig={}", self.kubeconfig().display());
        local_pids()
            .into_iter()
            .filter(|pid| {
                fs::read(format!("/proc/{pid}/cmdline"))
                    .is_ok_and(|cmdline| is_node_client(&cmdline, self.process(), &argument))
            })
            .collect()
    }
}

/// Returns whether the condition became true in time. Checks it at least once.
async fn wait_until(limit: Duration, mut condition: impl FnMut() -> bool) -> bool {
    const INTERVAL: Duration = Duration::from_millis(500);
    let deadline = Instant::now() + limit;
    while !condition() {
        if Instant::now() >= deadline {
            return false;
        }
        time::sleep(INTERVAL).await;
    }
    true
}

fn is_node_client(cmdline: &[u8], process: &str, argument: &str) -> bool {
    let mut arguments = cmdline.split(|&byte| byte == 0).skip(1);
    program(cmdline) == process.as_bytes() && arguments.any(|other| other == argument.as_bytes())
}

/// The inodes of the sockets that a process has open.
fn sockets(pid: u32) -> Vec<u64> {
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let target = fs::read_link(entry.path()).ok()?;
            let inode = target
                .to_str()?
                .strip_prefix("socket:[")?
                .strip_suffix(']')?;
            inode.parse().ok()
        })
        .collect()
}

/// The inodes of established connections to `servers`, from `/proc/net/tcp`.
fn established(table: &str, servers: &[SocketAddr]) -> HashSet<u64> {
    const ESTABLISHED: &str = "01";
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let connected =
                *fields.get(3)? == ESTABLISHED && servers.contains(&parse_address(fields.get(2)?)?);
            connected.then(|| fields.get(9)?.parse().ok())?
        })
        .collect()
}

/// Parses an address such as `0100007F:198F`, whose IP is in the byte order of the machine.
fn parse_address(text: &str) -> Option<SocketAddr> {
    let (ip, port) = text.split_once(':')?;
    let ip = Ipv4Addr::from(u32::from_str_radix(ip, 16).ok()?.to_ne_bytes());
    Some((ip, u16::from_str_radix(port, 16).ok()?).into())
}

/// The names of other programs in this network namespace that are connected to
/// `server`, such as kube-proxy or the Cilium agent.
pub fn other_clients(server: SocketAddr) -> Result<Vec<String>> {
    let connected = established(&fs::read_to_string("/proc/self/net/tcp")?, &[server]);
    let mut names = BTreeSet::new();
    for pid in local_pids() {
        if sockets(pid).iter().any(|inode| connected.contains(inode)) {
            let cmdline = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            names.insert(String::from_utf8_lossy(program(&cmdline)).into_owned());
        }
    }
    let own = [
        "proreus",
        NodeClient::Kubelet.process(),
        NodeClient::Scheduler.process(),
        NodeClient::ControllerManager.process(),
    ];
    Ok(names
        .into_iter()
        .filter(|name| !own.contains(&name.as_str()))
        .collect())
}

/// The processes in this network namespace, which leaves out those of clusters
/// that run in containers on this machine.
fn local_pids() -> Vec<u32> {
    let network = fs::read_link("/proc/self/ns/net").ok();
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter(|pid| fs::read_link(format!("/proc/{pid}/ns/net")).ok() == network)
        .collect()
}

/// The name of the program in a command line, without its directory.
fn program(cmdline: &[u8]) -> &[u8] {
    let path = cmdline.split(|&byte| byte == 0).next().unwrap_or_default();
    path.rsplit(|&byte| byte == b'/').next().unwrap_or_default()
}

pub fn systemctl(arguments: &[&str]) -> Result<()> {
    run("systemctl", arguments).map(drop)
}

/// Returns what the program prints.
pub fn run(program: &str, arguments: &[&str]) -> Result<String> {
    let command = format!("{program} {}", arguments.join(" "));
    let output = Command::new(program)
        .args(arguments)
        .output()
        .with_context(|| format!("running {command}"))?;
    ensure!(
        output.status.success(),
        "{command} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn waits_until_the_limit() {
        let mut checks = 0;
        let third_time = || {
            checks += 1;
            checks == 3
        };
        assert!(wait_until(Duration::from_secs(60), third_time).await);
        assert!(wait_until(Duration::ZERO, || true).await);
        assert!(!wait_until(Duration::from_millis(1), || false).await);
    }

    #[test]
    fn recognizes_a_node_client() {
        let argument = "--kubeconfig=/etc/kubernetes/scheduler.conf";
        let matches = |cmdline: &str| {
            let cmdline = cmdline.replace(' ', "\0") + "\0";
            is_node_client(cmdline.as_bytes(), "kube-scheduler", argument)
        };
        assert!(matches(&format!(
            "kube-scheduler --leader-elect=true {argument}"
        )));
        assert!(matches(&format!(
            "/usr/local/bin/kube-scheduler {argument}"
        )));
        assert!(!matches("kube-scheduler --kubeconfig=/etc/other.conf"));
        assert!(!matches(&format!("grep kube-scheduler {argument}")));
        assert!(!matches(""));
    }

    #[test]
    #[cfg(target_endian = "little")]
    fn finds_established_connections() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:198F 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 100 1
   1: 0100007F:B1A2 0100007F:198F 01 00000000:00000000 00:00000000 00000000     0        0 101 1
   2: 0100007F:B1A3 0100007F:198F 06 00000000:00000000 00:00000000 00000000     0        0 0 1
   3: 0401A8C0:B1A4 0101A8C0:192B 01 00000000:00000000 00:00000000 00000000     0        0 103 1
";
        let find = |server: &str| established(table, &[server.parse().unwrap()]);
        assert_eq!(find("127.0.0.1:6543"), HashSet::from([101]));
        assert_eq!(find("192.168.1.1:6443"), HashSet::from([103]));
        assert!(find("192.168.1.2:6443").is_empty());
    }
}
