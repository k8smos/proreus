//! `proreus takeover` and `proreus restore`: change the node clients of this node
//! and its Node object. `install` and `uninstall` build on them.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use k8s_openapi::api::coordination::v1::Lease;
use k8s_openapi::api::core::v1::Node;
use kube::Api;
use kube::api::{Patch, PatchParams};
use serde_json::json;
use tokio::{net, time};

use crate::config::{CONFIG, Config};
use crate::takeover::failures::Failures;
use crate::takeover::kubeconfig::{self, Address};
use crate::takeover::node_client::{self, NodeClient};
use crate::takeover::policy::{Dependents, Step};
use crate::takeover::{cluster, kube_proxy, original, policy};

pub const START_LIMIT: Duration = Duration::from_secs(30);
const READY_LIMIT: Duration = Duration::from_secs(120);

/// Takes over this node's node clients. Proreus must already be running.
///
/// Running it again continues an interrupted takeover. If a step fails,
/// everything that this run changed is restored.
pub async fn takeover() -> Result<()> {
    let kubelet = joined_kubelet()?;
    let config = Config::load(Path::new(CONFIG))?;
    check_listen(&config)?;
    wait_for_api(&kubelet, &cluster::local_endpoint(config.listen))
        .await
        .context("proreus does not work yet; nothing was changed")?;

    let mut taken_over = TakenOver::default();
    let Err(error) = take_over_node(config.listen, &mut taken_over).await else {
        println!("Done. This node now reaches the API servers through proreus.");
        return Ok(());
    };
    eprintln!("Failed: {error:#}");
    eprintln!("Restoring the node ...");
    let mut failures = Failures::default();
    taken_over.restore_addresses();
    taken_over.restore(&mut failures).await;
    match failures.into_result() {
        Ok(()) => bail!("the takeover failed and was undone"),
        Err(undo_error) => bail!(
            "the takeover failed, and not everything recovered: {undo_error:#}\n\
            Run `proreus restore` once the cause is gone."
        ),
    }
}

/// Restores this node's node clients. Proreus keeps running.
pub async fn restore() -> Result<()> {
    let config = Config::load(Path::new(CONFIG))?;
    restore_node(config.listen).await?;
    println!("Done. This node no longer uses proreus, which is still running.");
    Ok(())
}

/// The kubeconfig of kubelet, which only exists after joining.
pub fn joined_kubelet() -> Result<PathBuf> {
    let kubelet = NodeClient::Kubelet.kubeconfig();
    ensure!(
        kubelet.exists(),
        "{} does not exist: join the cluster first",
        kubelet.display()
    );
    Ok(kubelet)
}

pub fn check_listen(config: &Config) -> Result<()> {
    ensure!(
        config.listen.is_ipv4(),
        "the takeover only supports an IPv4 `listen` address"
    );
    Ok(())
}

/// What one run changed on the node clients.
#[derive(Default)]
pub struct TakenOver {
    was_ready: bool,
    originals: Vec<(NodeClient, Address)>,
}

impl TakenOver {
    /// Changes all files before any restart: a node client that keeps crashing
    /// then recovers on its own. `restore` tries again, and reports, what fails here.
    pub fn restore_addresses(&self) {
        for (node_client, original) in &self.originals {
            let _ = restore_address(*node_client, original);
        }
    }

    pub async fn restore(&self, failures: &mut Failures) {
        for (node_client, original) in self.originals.iter().rev() {
            let restored = restore_node_client(*node_client, original, self.was_ready).await;
            failures.check(node_client.process(), restored);
            if points_at(*node_client, original) {
                let record = original::remove(*node_client);
                failures.check("the record of the original address", record);
            }
        }
    }
}

/// Takes over the node clients one after the other, then marks the Node object.
/// Records in `taken_over` what has to be undone if it fails.
pub async fn take_over_node(listen: SocketAddr, taken_over: &mut TakenOver) -> Result<()> {
    let kubelet = NodeClient::Kubelet.kubeconfig();
    let local = cluster::local_endpoint(listen);
    let node = get_node(&kubelet, &local).await?;
    taken_over.was_ready = is_ready(&node);
    let name = node.metadata.name.context("this node has no name")?;
    let annotations = node.metadata.annotations.unwrap_or_default();
    let was_marked = annotations.contains_key(kube_proxy::NODE_MARK);

    let node_clients = NodeClient::on_this_node();
    for node_client in &node_clients {
        node_client.wait_until_running().await?;
        cluster::user_name(&node_client.kubeconfig(), &local)
            .await
            .with_context(|| {
                format!(
                    "{} cannot use the API through proreus",
                    node_client.process()
                )
            })?;
    }

    for node_client in node_clients {
        let path = node_client.kubeconfig();
        let original = kubeconfig::read(&path)?;
        let connected = original.uses(listen) && node_client.is_connected(listen)?;
        match policy::takeover_step(&original, listen, connected) {
            Step::ChangeAddress => {}
            step @ (Step::OnlyRestart | Step::Nothing) => {
                if step == Step::OnlyRestart {
                    node_client.restart(&[listen]).await?;
                }
                println!("{} already uses proreus.", node_client.process());
                continue;
            }
        }
        println!("Taking over {} ...", node_client.process());
        original::save(node_client, &original)?;
        taken_over.originals.push((node_client, original));
        kubeconfig::write(&path, &local)?;
        node_client.restart(&[listen]).await?;
        if node_client == NodeClient::Kubelet {
            wait_for_kubelet(&path, taken_over.was_ready).await?;
        }
    }
    let kube_proxy_bypasses = kube_proxy::bypasses(&kubelet, &local, &name, listen).await?;
    // Last, so that a failed takeover leaves no mark.
    if let Err(error) = mark_node(&kubelet, Some(listen)).await {
        if !was_marked {
            // Only the answer may have been lost.
            let _ = mark_node(&kubelet, None).await;
        }
        return Err(error);
    }
    if !taken_over.was_ready {
        println!("The node is still not Ready, as before. Does it have a CNI plugin?");
    }
    if kube_proxy_bypasses {
        println!("kube-proxy still bypasses proreus. Once all nodes have proreus, run");
        println!("`proreus enable kube-proxy` on a CP node.");
    }
    Ok(())
}

/// Restores the node clients and removes the mark and the records.
///
/// Refuses before it changes anything. Stops at the first failure after that, so
/// that it can be run again.
pub async fn restore_node(listen: SocketAddr) -> Result<()> {
    let local = cluster::local_endpoint(listen);
    let kubelet = NodeClient::Kubelet.kubeconfig();
    let mut was_ready = false;
    if kubelet.exists() {
        let address = kubeconfig::read(&kubelet)?;
        was_ready = is_ready(&get_node(&kubelet, &address).await?);
        ensure!(
            !kube_proxy::switched_to(&kubelet, &address)
                .await?
                .is_some_and(|address| address.uses(listen)),
            "kube-proxy is switched to proreus: run `proreus disable kube-proxy` on a CP node first"
        );
    }
    let others = node_client::other_clients(listen)?;
    ensure!(
        others.is_empty(),
        "these programs still use proreus, change their API server address first: {}",
        others.join(", ")
    );

    for (node_client, original) in &originals_to_restore(listen, &local).await? {
        println!(
            "Restoring {} to {} ...",
            node_client.process(),
            original.server
        );
        restore_node_client(*node_client, original, was_ready)
            .await
            .context("proreus is still running, so nothing is cut off: run this command again")?;
    }
    if kubelet.exists() {
        mark_node(&kubelet, None).await?;
    }
    original::remove_all()
}

/// The node clients that are left to restore, whose original address works.
async fn originals_to_restore(
    listen: SocketAddr,
    local: &Address,
) -> Result<Vec<(NodeClient, Address)>> {
    let mut originals = Vec::new();
    for node_client in NodeClient::on_this_node() {
        let path = node_client.kubeconfig();
        let current = kubeconfig::read(&path)?;
        let connected = !current.uses(listen) && node_client.is_connected(listen)?;
        let original = match policy::restore_step(&current, listen, connected) {
            // A node that joined through proreus has no record.
            Step::ChangeAddress => match original::load(node_client)? {
                Some(original) => original,
                None => cluster::cluster_endpoint(local).await?,
            },
            Step::OnlyRestart => current,
            Step::Nothing => continue,
        };
        ensure!(
            !original.uses(listen),
            "the original address of {} is unknown",
            node_client.process()
        );
        cluster::user_name(&path, &original)
            .await
            .with_context(|| {
                format!(
                    "{} cannot use its original address {}; nothing was changed",
                    node_client.process(),
                    original.server
                )
            })?;
        originals.push((node_client, original));
    }
    Ok(originals)
}

/// Finds out which node clients on this node depend on the local endpoint.
pub async fn dependents(listen: SocketAddr) -> Dependents {
    let mut dependents = Dependents::default();
    for node_client in NodeClient::on_this_node() {
        let address = kubeconfig::read(&node_client.kubeconfig()).ok();
        let configured = address.map(|address| address.uses(listen));
        let connected = node_client.is_connected(listen).ok();
        dependents.add(node_client.process(), configured, connected);
    }

    let others = node_client::other_clients(listen).ok();
    let is_kube_proxy = |name: &String| name == kube_proxy::NAME;
    let connected = others.as_ref().map(|names| names.iter().any(is_kube_proxy));
    dependents.add(kube_proxy::NAME, kube_proxy_uses(listen).await, connected);
    match others {
        Some(names) => {
            for name in names.iter().filter(|name| !is_kube_proxy(name)) {
                dependents.add(name, None, Some(true));
            }
        }
        None => dependents.add("other programs", None, None),
    }
    dependents
}

/// Whether kube-proxy was switched to the local endpoint. `None` if the
/// cluster does not tell.
async fn kube_proxy_uses(listen: SocketAddr) -> Option<bool> {
    let kubelet = NodeClient::Kubelet.kubeconfig();
    let address = kubeconfig::read(&kubelet).ok()?;
    let kube_proxy = kube_proxy::switched_to(&kubelet, &address).await.ok()?;
    Some(kube_proxy.is_some_and(|address| address.uses(listen)))
}

async fn restore_node_client(
    node_client: NodeClient,
    original: &Address,
    was_ready: bool,
) -> Result<()> {
    let path = node_client.kubeconfig();
    restore_address(node_client, original)?;
    let servers: Vec<SocketAddr> = net::lookup_host(original.host_and_port()?).await?.collect();
    node_client.restart(&servers).await?;
    if node_client == NodeClient::Kubelet {
        wait_for_kubelet(&path, was_ready).await?;
    }
    Ok(())
}

fn restore_address(node_client: NodeClient, original: &Address) -> Result<()> {
    if points_at(node_client, original) {
        return Ok(());
    }
    kubeconfig::write(&node_client.kubeconfig(), original)
}

fn points_at(node_client: NodeClient, address: &Address) -> bool {
    kubeconfig::read(&node_client.kubeconfig()).is_ok_and(|current| current == *address)
}

pub async fn wait_for_api(kubelet: &Path, address: &Address) -> Result<String> {
    let deadline = Instant::now() + START_LIMIT;
    loop {
        let error = match cluster::user_name(kubelet, address).await {
            Ok(name) => return Ok(name),
            Err(error) => error,
        };
        if Instant::now() > deadline {
            return Err(error).context(format!("cannot use the API at {}", address.server));
        }
        time::sleep(Duration::from_secs(1)).await;
    }
}

/// Waits until kubelet reports to the API again, and is `Ready` if it was before.
async fn wait_for_kubelet(kubelet: &Path, was_ready: bool) -> Result<()> {
    let address = kubeconfig::read(kubelet)?;
    let name = node_name(kubelet, &address).await?;
    let client = cluster::client(kubelet, &address).await?;
    let leases = Api::<Lease>::namespaced(client.clone(), "kube-node-lease");
    let nodes = Api::<Node>::all(client);
    let renewed_at = async || {
        let lease = leases.get(&name).await.ok()?;
        lease.spec?.renew_time
    };

    let before = renewed_at().await;
    let deadline = Instant::now() + READY_LIMIT;
    while Instant::now() < deadline {
        time::sleep(Duration::from_secs(2)).await;
        let reports = renewed_at().await.is_some_and(|time| Some(time) != before);
        if reports && (!was_ready || nodes.get(&name).await.is_ok_and(|node| is_ready(&node))) {
            return Ok(());
        }
    }
    bail!("node {name} did not recover")
}

async fn node_name(kubelet: &Path, address: &Address) -> Result<String> {
    let user = wait_for_api(kubelet, address).await?;
    let name = user.strip_prefix("system:node:");
    Ok(name
        .with_context(|| format!("{user} is not a node"))?
        .into())
}

async fn get_node(kubelet: &Path, address: &Address) -> Result<Node> {
    let name = node_name(kubelet, address).await?;
    let nodes = Api::<Node>::all(cluster::client(kubelet, address).await?);
    nodes.get(&name).await.context("reading this node")
}

/// Records on the Node object where proreus listens, or that it is gone.
async fn mark_node(kubelet: &Path, listen: Option<SocketAddr>) -> Result<()> {
    let address = kubeconfig::read(kubelet)?;
    let name = node_name(kubelet, &address).await?;
    let nodes = Api::<Node>::all(cluster::client(kubelet, &address).await?);
    let patch = json!({"metadata": {"annotations": {kube_proxy::NODE_MARK: listen}}});
    nodes
        .patch(&name, &PatchParams::default(), &Patch::Merge(patch))
        .await
        .context("marking this node")?;
    Ok(())
}

fn is_ready(node: &Node) -> bool {
    let conditions = node.status.iter().flat_map(|status| &status.conditions);
    conditions
        .flatten()
        .any(|condition| condition.type_ == "Ready" && condition.status == "True")
}
