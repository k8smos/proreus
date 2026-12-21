//! `proreus enable kube-proxy` and `proreus disable kube-proxy`.
//!
//! All kube-proxy Pods share one ConfigMap, so they can only switch together,
//! once every node has proreus.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use k8s_openapi::api::apps::v1::DaemonSet;
use k8s_openapi::api::core::v1::{ConfigMap, Node};
use kube::api::{ListParams, Patch, PatchParams, PostParams};
use kube::{Api, Client};
use serde_json::json;
use tokio::time;

use crate::config::Config;
use crate::kubeconfig::{self, Endpoint};
use crate::{cluster, component, install};

/// The annotation of a node that has proreus. Its value is the local endpoint.
pub const NODE_MARK: &str = "proreus/listen";
/// The annotation of the ConfigMap that holds the address before the switch.
const ORIGINAL: &str = "proreus/original";
/// The annotation of the Pods that holds the address they started with.
const SERVER: &str = "proreus/server";

const NAME: &str = "kube-proxy";
const NAMESPACE: &str = "kube-system";
const KUBECONFIG: &str = "kubeconfig.conf";
const ROLLOUT_LIMIT: Duration = Duration::from_secs(600);
const CONNECT_LIMIT: Duration = Duration::from_secs(60);

/// Points kube-proxy at proreus on all nodes. Run it on a CP node, and again
/// after each `kubeadm upgrade`, which resets the address.
pub async fn enable() -> Result<()> {
    let (client, listen) = connect().await?;
    let local = cluster::local_endpoint(listen);
    let maps = Api::<ConfigMap>::namespaced(client.clone(), NAMESPACE);
    let mut map = get_map(&maps).await?;

    let nodes = Api::<Node>::all(client.clone());
    check_nodes(&nodes.list(&ListParams::default()).await?.items, listen)?;

    let original = read(&map)?;
    let switched = !original.uses(listen);
    if switched {
        let annotations = map.metadata.annotations.get_or_insert_default();
        annotations.insert(ORIGINAL.into(), original.to_toml());
        write(&maps, &mut map, &local).await?;
    }
    restart(&client, &local).await?;
    if let Err(error) = wait_for_this_node(listen, true).await {
        ensure!(switched, error);
        eprintln!("Failed: {error:#}");
        eprintln!("Restoring kube-proxy to {} ...", original.server);
        let mut map = get_map(&maps).await?;
        map.metadata
            .annotations
            .get_or_insert_default()
            .remove(ORIGINAL);
        write(&maps, &mut map, &original).await?;
        restart(&client, &original).await?;
        bail!("kube-proxy could not use proreus, and was restored");
    }
    println!("Done. kube-proxy uses proreus on all nodes.");
    println!("Every new node needs proreus too. Run this again after `kubeadm upgrade`.");
    Ok(())
}

/// Points kube-proxy at its original address again.
pub async fn disable() -> Result<()> {
    let (client, listen) = connect().await?;
    let local = cluster::local_endpoint(listen);
    let maps = Api::<ConfigMap>::namespaced(client.clone(), NAMESPACE);
    let mut map = get_map(&maps).await?;

    let mut original = read(&map)?;
    if original.uses(listen) {
        let annotations = map.metadata.annotations.get_or_insert_default();
        original = match annotations.remove(ORIGINAL) {
            Some(text) => toml::from_str(&text)?,
            None => cluster::cluster_endpoint(&local).await?,
        };
        ensure!(!original.uses(listen), "the original address is unknown");
        cluster::user_name(Path::new(cluster::ADMIN_KUBECONFIG), &original)
            .await
            .with_context(|| {
                format!(
                    "cannot use the original address {}; nothing was changed",
                    original.server
                )
            })?;
        write(&maps, &mut map, &original).await?;
    } else if started_with(&client).await?.as_ref() != Some(&local.server) {
        println!("kube-proxy does not use proreus.");
        return Ok(());
    }
    restart(&client, &original).await?;
    wait_for_this_node(listen, false).await?;
    println!("Done. kube-proxy uses {} again.", original.server);
    Ok(())
}

/// Where kube-proxy is configured to connect, as far as this node can tell.
///
/// kubelet may only read the ConfigMap while a kube-proxy Pod runs on its node.
pub async fn endpoint(kubelet: &Path, endpoint: &Endpoint) -> Result<Option<Endpoint>> {
    let client = cluster::client(kubelet, endpoint).await?;
    match Api::<ConfigMap>::namespaced(client, NAMESPACE)
        .get(NAME)
        .await
    {
        Ok(map) => read(&map).map(Some),
        Err(kube::Error::Api(status)) if matches!(status.code, 403 | 404) => Ok(None),
        Err(error) => Err(error).context("reading the kube-proxy ConfigMap"),
    }
}

async fn connect() -> Result<(Client, SocketAddr)> {
    let admin = Path::new(cluster::ADMIN_KUBECONFIG);
    ensure!(
        admin.exists(),
        "{} does not exist: run this on a CP node",
        admin.display()
    );
    let config = Config::load(Path::new(install::CONFIG)).context("run `proreus install` first")?;
    let local = cluster::local_endpoint(config.listen);
    cluster::user_name(admin, &local)
        .await
        .context("cannot use the API through proreus")?;
    Ok((cluster::client(admin, &local).await?, config.listen))
}

async fn get_map(maps: &Api<ConfigMap>) -> Result<ConfigMap> {
    let map = maps.get_opt(NAME).await?;
    map.context("this cluster has no kube-proxy that kubeadm installed")
}

fn read(map: &ConfigMap) -> Result<Endpoint> {
    let text = map.data.as_ref().and_then(|data| data.get(KUBECONFIG));
    kubeconfig::endpoint(text.context("it has no kubeconfig")?)
        .context("in the kube-proxy ConfigMap")
}

/// Fails if something else changed the ConfigMap since it was read.
async fn write(maps: &Api<ConfigMap>, map: &mut ConfigMap, endpoint: &Endpoint) -> Result<()> {
    let data: &mut BTreeMap<_, _> = map.data.get_or_insert_default();
    let text = data.get(KUBECONFIG).context("it has no kubeconfig")?;
    let text = kubeconfig::with_endpoint(text, endpoint).context("in the kube-proxy ConfigMap")?;
    data.insert(KUBECONFIG.into(), text);
    maps.replace(NAME, &PostParams::default(), map)
        .await
        .context("changing the kube-proxy ConfigMap")?;
    Ok(())
}

/// Checks that no node would lose kube-proxy's connection to the API.
fn check_nodes(nodes: &[Node], listen: SocketAddr) -> Result<()> {
    let names = |unfit: &dyn Fn(&Node) -> bool| {
        let unfit = nodes.iter().filter(|node| unfit(node));
        let names: Vec<_> = unfit
            .filter_map(|node| node.metadata.name.as_deref())
            .collect();
        names.join(", ")
    };
    let missing = names(&|node| {
        let annotations = node.metadata.annotations.as_ref();
        let mark = annotations.and_then(|annotations| annotations.get(NODE_MARK));
        mark != Some(&listen.to_string())
    });
    ensure!(
        missing.is_empty(),
        "nothing was changed: run `proreus install` on these nodes first, with the address {listen}: {missing}"
    );
    let silent = names(&|node| {
        let conditions = node.status.iter().flat_map(|status| &status.conditions);
        conditions
            .flatten()
            .any(|condition| condition.type_ == "Ready" && condition.status == "Unknown")
    });
    ensure!(
        silent.is_empty(),
        "nothing was changed: these nodes do not respond: {silent}"
    );
    Ok(())
}

async fn started_with(client: &Client) -> Result<Option<String>> {
    let sets = Api::<DaemonSet>::namespaced(client.clone(), NAMESPACE);
    let template = sets.get(NAME).await?.spec.template;
    let annotations = template.metadata.and_then(|metadata| metadata.annotations);
    Ok(annotations.and_then(|mut annotations| annotations.remove(SERVER)))
}

/// Restarts kube-proxy node by node, unless it already runs with `endpoint`.
async fn restart(client: &Client, endpoint: &Endpoint) -> Result<()> {
    println!(
        "Restarting kube-proxy on all nodes to use {} ...",
        endpoint.server
    );
    let sets = Api::<DaemonSet>::namespaced(client.clone(), NAMESPACE);
    let patch =
        json!({"spec": {"template": {"metadata": {"annotations": {SERVER: endpoint.server}}}}});
    sets.patch(NAME, &PatchParams::default(), &Patch::Merge(patch))
        .await
        .context("restarting kube-proxy")?;

    let deadline = Instant::now() + ROLLOUT_LIMIT;
    loop {
        let waiting = sets.get(NAME).await.ok().and_then(|set| outdated(&set));
        match waiting {
            Some(0) => return Ok(()),
            _ if Instant::now() < deadline => time::sleep(Duration::from_secs(2)).await,
            Some(count) => bail!(
                "kube-proxy has not restarted on {count} nodes yet. Kubernetes goes on with it; run this again to check"
            ),
            None => bail!("cannot see whether kube-proxy has restarted; run this again to check"),
        }
    }
}

/// The number of nodes without an updated Pod that runs, if it is known yet.
fn outdated(set: &DaemonSet) -> Option<i32> {
    let status = set.status.as_ref()?;
    if status.observed_generation < set.metadata.generation {
        return None;
    }
    let done = status
        .updated_number_scheduled
        .unwrap_or(0)
        .min(status.number_available.unwrap_or(0));
    Some(status.desired_number_scheduled - done)
}

/// Waits until kube-proxy on this node does, or does not, use proreus.
async fn wait_for_this_node(listen: SocketAddr, expected: bool) -> Result<()> {
    let deadline = Instant::now() + CONNECT_LIMIT;
    while Instant::now() < deadline {
        let clients = component::other_clients(listen)?;
        if clients.iter().any(|client| client == NAME) == expected {
            return Ok(());
        }
        time::sleep(Duration::from_secs(1)).await;
    }
    let state = if expected { "is not" } else { "is still" };
    bail!("kube-proxy on this node {state} connected to proreus")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, mark: Option<&str>, ready: &str) -> Node {
        serde_json::from_value(json!({
            "metadata": {"name": name, "annotations": {NODE_MARK: mark.unwrap_or("none")}},
            "status": {"conditions": [{"type": "Ready", "status": ready}]},
        }))
        .unwrap()
    }

    #[test]
    fn needs_proreus_on_every_node() {
        let listen = "127.0.0.1:6543".parse().unwrap();
        let here = Some("127.0.0.1:6543");
        let check = |nodes: &[Node]| check_nodes(nodes, listen).map_err(|error| error.to_string());

        assert_eq!(
            check(&[node("a", here, "True"), node("b", here, "False")]),
            Ok(())
        );
        for mark in [None, Some("127.0.0.1:7000")] {
            let error = check(&[node("a", here, "True"), node("b", mark, "True")]).unwrap_err();
            assert!(error.ends_with(": b"), "{error}");
        }
        let error = check(&[node("a", here, "Unknown")]).unwrap_err();
        assert!(error.contains("do not respond: a"), "{error}");
    }

    #[test]
    fn follows_a_rollout() {
        let set = |observed: i64, updated: i32, available: i32| -> DaemonSet {
            serde_json::from_value(json!({
                "metadata": {"generation": 2},
                "status": {
                    "observedGeneration": observed,
                    "desiredNumberScheduled": 3,
                    "currentNumberScheduled": 3,
                    "numberMisscheduled": 0,
                    "numberReady": available,
                    "updatedNumberScheduled": updated,
                    "numberAvailable": available,
                },
            }))
            .unwrap()
        };
        assert_eq!(outdated(&set(1, 3, 3)), None);
        assert_eq!(outdated(&set(2, 1, 3)), Some(2));
        assert_eq!(outdated(&set(2, 3, 2)), Some(1));
        assert_eq!(outdated(&set(2, 3, 3)), Some(0));
    }
}
