//! Checks whether the node clients on this node still go through proreus. Only reads and reports.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use tokio::sync::watch;
use tokio::time;
use tracing::{info, warn};

use crate::metrics;
use crate::takeover::kubeconfig::{self, Address};
use crate::takeover::node_client::NodeClient;
use crate::takeover::policy::{self, TakeoverState};

pub const CHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// The node clients whose kubeconfig exists.
pub type TakeoverStates = BTreeMap<NodeClient, TakeoverState>;

/// Follows whether the kubeconfigs of the node clients point at the local endpoint.
pub struct Checker {
    kubeconfig_dir: PathBuf,
    listen: SocketAddr,
    /// The modification time of each kubeconfig at the last successful read.
    last_modified: BTreeMap<NodeClient, SystemTime>,
    /// Kept while a kubeconfig is missing, unlike `states`.
    last_reported: BTreeMap<NodeClient, TakeoverState>,
    states: watch::Sender<TakeoverStates>,
}

impl Checker {
    pub fn new(
        kubeconfig_dir: &Path,
        listen: SocketAddr,
    ) -> (Self, watch::Receiver<TakeoverStates>) {
        let (states, receiver) = watch::channel(TakeoverStates::new());
        let checker = Self {
            kubeconfig_dir: kubeconfig_dir.into(),
            listen,
            last_modified: BTreeMap::new(),
            last_reported: BTreeMap::new(),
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
                        states.remove(&node_client);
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
            states.insert(node_client, state);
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
}

/// The metrics of Takeover.
pub fn render_metrics(states: &TakeoverStates) -> String {
    let samples: Vec<_> = states
        .iter()
        .map(|(node_client, &state)| {
            let label = format!("{{node_client=\"{}\"}}", node_client.process());
            (label, (state == TakeoverState::InPlace).into())
        })
        .collect();
    metrics::format(
        "proreus_takeover_in_place",
        "gauge",
        "Whether the kubeconfig of the node client points at the local endpoint.",
        &samples,
    )
}
