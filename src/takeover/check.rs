//! Checks whether the node clients on this node still go through proreus. Only reads and reports.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use tokio::sync::watch;
use tokio::time;
use tracing::{debug, info, warn};

use crate::metrics;
use crate::takeover::kubeconfig::{self, Address};
use crate::takeover::node_client::NodeClient;
use crate::takeover::policy::{self, SeenSwitch, SwitchHistory, TakeoverState};
use crate::takeover::{cluster, kube_proxy};

pub const CHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub struct TakeoverStates {
    /// The node clients whose kubeconfig exists.
    node_clients: BTreeMap<NodeClient, TakeoverState>,
    /// Only on a CP node that has seen the switch. `Unknown` if it may no longer read it.
    kube_proxy: Option<TakeoverState>,
}

/// Follows whether the kubeconfigs of the node clients point at the local endpoint, and
/// on a CP node also whether something has reset the switch of kube-proxy.
pub struct Checker {
    kubeconfig_dir: PathBuf,
    listen: SocketAddr,
    /// The modification time of each kubeconfig at the last successful read.
    last_modified: BTreeMap<NodeClient, SystemTime>,
    /// Kept while a kubeconfig is missing, unlike `states`.
    last_reported: BTreeMap<NodeClient, TakeoverState>,
    switch: SwitchHistory,
    /// Kept while kube-proxy is not switched.
    last_reported_switch: Option<TakeoverState>,
    states: watch::Sender<TakeoverStates>,
}

impl Checker {
    pub fn new(
        kubeconfig_dir: &Path,
        listen: SocketAddr,
    ) -> (Self, watch::Receiver<TakeoverStates>) {
        let (states, receiver) = watch::channel(TakeoverStates::default());
        let checker = Self {
            kubeconfig_dir: kubeconfig_dir.into(),
            listen,
            last_modified: BTreeMap::new(),
            last_reported: BTreeMap::new(),
            switch: SwitchHistory::default(),
            last_reported_switch: None,
            states,
        };
        (checker, receiver)
    }

    /// Checks at once and then periodically, forever.
    pub async fn run(mut self, interval: Duration) {
        loop {
            for node_client in NodeClient::ALL {
                self.check(node_client);
            }
            self.check_kube_proxy().await;
            time::sleep(interval).await;
        }
    }

    /// Skips a file that does not exist, as on a node that has not joined yet.
    fn check(&mut self, node_client: NodeClient) {
        let path = self.kubeconfig_dir.join(node_client.file_name());
        let modified = std::fs::metadata(&path).and_then(|metadata| metadata.modified());
        let address = match modified {
            Ok(modified) if self.last_modified.get(&node_client) == Some(&modified) => return,
            Ok(modified) => {
                let address = kubeconfig::read(&path);
                if address.is_ok() {
                    self.last_modified.insert(node_client, modified);
                } else {
                    self.last_modified.remove(&node_client);
                }
                address
            }
            Err(error) => {
                self.last_modified.remove(&node_client);
                if error.kind() == ErrorKind::NotFound {
                    self.states.send_modify(|states| {
                        states.node_clients.remove(&node_client);
                    });
                    return;
                }
                Err(error.into())
            }
        };
        self.report(node_client, &path, &address);
    }

    fn report(&mut self, node_client: NodeClient, path: &Path, address: &Result<Address>) {
        let state = policy::takeover_state(address.as_ref().ok(), self.listen);
        self.states.send_modify(|states| {
            states.node_clients.insert(node_client, state);
        });
        let previous = self.last_reported.insert(node_client, state);
        if !policy::is_news(previous, state) {
            return;
        }
        let (name, path) = (node_client.process(), path.display());
        match address {
            Err(error) => {
                warn!(kubeconfig = %path, "cannot tell whether {name} bypasses proreus: {error:#}");
            }
            Ok(address) if state == TakeoverState::Bypassed => {
                warn!(kubeconfig = %path, "{name} bypasses proreus: it uses {}", address.server);
            }
            Ok(_) => info!(kubeconfig = %path, "{name} uses proreus"),
        }
    }

    async fn check_kube_proxy(&mut self) {
        let seen = match self.read_switch().await {
            Ok(seen) => Some(seen),
            Err(error) => {
                debug!("cannot tell whether kube-proxy was reset: {error:#}");
                None
            }
        };
        let state = self.switch.update(seen);
        self.states.send_modify(|states| states.kube_proxy = state);
        let Some(state) = state else { return };
        let previous = self.last_reported_switch.replace(state);
        if !policy::is_news(previous, state) {
            return;
        }
        match state {
            TakeoverState::Bypassed => warn!(
                "kube-proxy was reset and bypasses proreus on this node: \
                run `proreus enable kube-proxy` on one CP node"
            ),
            TakeoverState::Unknown => info!(
                "cannot tell any more whether kube-proxy uses proreus: this node may not \
                read the ConfigMap proreus-kube-proxy, as after `proreus disable kube-proxy`"
            ),
            TakeoverState::InPlace => info!("kube-proxy uses proreus"),
        }
    }

    /// All nodes share the switch, so workers send no requests, and have nothing to report.
    async fn read_switch(&self) -> Result<SeenSwitch> {
        let path = |node_client: NodeClient| self.kubeconfig_dir.join(node_client.file_name());
        let is_cp_node = path(NodeClient::ControllerManager).exists();
        if !is_cp_node {
            return Ok(SeenSwitch::NotComplete);
        }
        let local = cluster::local_endpoint(self.listen);
        kube_proxy::read_switch(&path(NodeClient::Kubelet), &local).await
    }
}

/// The metrics of Takeover.
pub fn render_metrics(states: &TakeoverStates) -> String {
    let node_clients = states.node_clients.iter();
    let node_clients = node_clients.map(|(node_client, &state)| (node_client.process(), state));
    let kube_proxy = states.kube_proxy;
    let kube_proxy = kube_proxy.filter(|&state| state != TakeoverState::Unknown);
    let kube_proxy = kube_proxy.map(|state| (kube_proxy::NAME, state));
    let samples: Vec<_> = node_clients
        .chain(kube_proxy)
        .map(|(name, state)| {
            let label = format!("{{node_client=\"{name}\"}}");
            (label, (state == TakeoverState::InPlace).into())
        })
        .collect();
    metrics::format(
        "proreus_takeover_in_place",
        "gauge",
        "Whether the node client is set to use the local endpoint.",
        &samples,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_kube_proxy_only_while_its_state_is_known() {
        for (kube_proxy, expected) in [
            (Some(TakeoverState::InPlace), Some("1")),
            (Some(TakeoverState::Bypassed), Some("0")),
            (Some(TakeoverState::Unknown), None),
            (None, None),
        ] {
            let states = TakeoverStates {
                kube_proxy,
                ..TakeoverStates::default()
            };
            let metrics = render_metrics(&states);
            let sample = "proreus_takeover_in_place{node_client=\"kube-proxy\"} ";
            let value = metrics.lines().find_map(|line| line.strip_prefix(sample));
            assert_eq!(value, expected, "{kube_proxy:?}");
        }
    }
}
