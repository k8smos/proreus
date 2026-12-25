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
    kubeconfigs: PathBuf,
    listen: SocketAddr,
    /// When each kubeconfig was modified that was read successfully.
    modified: BTreeMap<NodeClient, SystemTime>,
    states: watch::Sender<TakeoverStates>,
}

impl Checker {
    /// `kubeconfigs` is the directory that contains them.
    pub fn new(kubeconfigs: &Path, listen: SocketAddr) -> (Self, watch::Receiver<TakeoverStates>) {
        let (states, receiver) = watch::channel(TakeoverStates::new());
        let checker = Self {
            kubeconfigs: kubeconfigs.into(),
            listen,
            modified: BTreeMap::new(),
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
        let path = self.kubeconfigs.join(node_client.file_name());
        let modified = std::fs::metadata(&path).and_then(|metadata| metadata.modified());
        if matches!(&modified, Err(error) if error.kind() == ErrorKind::NotFound) {
            self.modified.remove(&node_client);
            self.states.send_modify(|states| {
                states.remove(&node_client);
            });
            return;
        }
        let last_modified = self.modified.get(&node_client);
        if last_modified.is_some() && last_modified == modified.as_ref().ok() {
            return;
        }

        let address = modified.map_err(Into::into).and_then(|modified| {
            let address = kubeconfig::read(&path)?;
            Ok((modified, address))
        });
        let address = match address {
            Ok((modified, address)) => {
                self.modified.insert(node_client, modified);
                Ok(address)
            }
            Err(error) => {
                self.modified.remove(&node_client);
                Err(error)
            }
        };
        self.report(node_client, &path, &address);
    }

    fn report(&self, node_client: NodeClient, path: &Path, address: &Result<Address>) {
        let state = policy::takeover_state(address.as_ref().ok(), self.listen);
        let mut previous = None;
        self.states
            .send_modify(|states| previous = states.insert(node_client, state));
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
