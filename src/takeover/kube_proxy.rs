//! `proreus enable kube-proxy` and `proreus disable kube-proxy`.
//!
//! All kube-proxy Pods share one DaemonSet, so they can only switch together,
//! once every node has proreus. kubeadm's ConfigMap is not changed: the switch is a
//! ConfigMap that belongs to proreus, and a patch that makes the DaemonSet use it.

use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use k8s_openapi::api::apps::v1::DaemonSet;
use k8s_openapi::api::core::v1::{ConfigMap, Node, Pod, PodSpec};
use k8s_openapi::api::rbac::v1::{Role, RoleBinding};
use kube::api::{DeleteParams, ListParams, Patch, PatchParams};
use kube::{Api, Client};
use serde_json::{Value, json};
use tokio::time;

use crate::config::{CONFIG, Config};
use crate::takeover::kubeconfig::{self, Address};
use crate::takeover::{cluster, node_client};

/// The annotation of a node that has proreus. Its value is the local endpoint.
pub const NODE_MARK: &str = "proreus/listen";
/// The annotation of the ConfigMap of proreus while the switch is complete. If
/// kube-proxy does not use proreus then, something else has reset it.
const SWITCHED: &str = "proreus/switched";
/// The annotation of the Pods that holds the address they started with. Changing
/// it restarts them.
const SERVER: &str = "proreus/server";

pub const NAME: &str = "kube-proxy";
/// The ConfigMap of proreus, and the Role and RoleBinding that let all nodes read it.
const OWN_NAME: &str = "proreus-kube-proxy";
const NAMESPACE: &str = "kube-system";
const KUBECONFIG: &str = "kubeconfig.conf";
/// Also for `kubeadm upgrade --patches`.
const PATCH: &str = include_str!("../../deploy/kubeadm-patches/kubeproxydaemonset+strategic.json");
const RBAC: &str = include_str!("../../deploy/kube-proxy-rbac.yaml");
/// Without the Role, which only exists while kube-proxy is switched, kubelet may not
/// read the ConfigMap. But an API server that just started also forbids it for a moment.
const FORBIDDEN_LIMIT: Duration = Duration::from_secs(3);
const ROLLOUT_LIMIT: Duration = Duration::from_secs(600);
const CONNECT_LIMIT: Duration = Duration::from_secs(60);

/// Points kube-proxy at proreus on all nodes. Run it on a CP node, and again
/// after a `kubeadm upgrade` without the patch, which resets the DaemonSet.
pub async fn enable() -> Result<()> {
    let (client, listen) = connect().await?;
    let local = cluster::local_endpoint(listen);
    let kubeadm_kubeconfig = kubeadm_kubeconfig(&client).await?;
    let original = original_address(&kubeadm_kubeconfig, listen)?;
    let kubeconfig = kubeconfig::with_address(&kubeadm_kubeconfig, &local)
        .context("in the kube-proxy ConfigMap")?;

    let nodes = Api::<Node>::all(client.clone());
    check_nodes(&nodes.list(&ListParams::default()).await?.items, listen)?;

    let map = config_maps(&client).get_opt(OWN_NAME).await?;
    let set = daemon_sets(&client).get(NAME).await?;
    if is_complete(map.as_ref(), &kubeconfig, &set) {
        println!("kube-proxy is already switched. Checking it ...");
        allow_reading(&client).await?;
        wait_for_rollout(&client).await?;
        wait_for_this_node(listen, true).await?;
    } else {
        println!(
            "Restarting kube-proxy on all nodes to use {} ...",
            local.server
        );
        let mut result = switch(&client, &kubeconfig, &local).await;
        if result.is_ok() {
            wait_for_rollout(&client).await?;
            result = wait_for_this_node(listen, true).await;
        }
        if let Err(error) = result {
            eprintln!("Failed: {error:#}");
            switch_back(&client, listen, &original)
                .await
                .context("kube-proxy could not use proreus, and was not restored: run `proreus disable kube-proxy`")?;
            bail!("kube-proxy could not use proreus, and was restored\n{REMOVE_PATCH}");
        }
        set_mark(&client, true)
            .await
            .context("recording that kube-proxy was switched")?;
    }
    println!("Done. kube-proxy uses proreus on all nodes.");
    println!("Every new node needs proreus too. `kubeadm upgrade` resets kube-proxy, unless it");
    println!(
        "uses the kubeadm patch for proreus (from Kubernetes 1.37). Run this again after a reset."
    );
    Ok(())
}

const REMOVE_PATCH: &str = "\
If you use the kubeadm patch for proreus, remove it from every CP node now. Otherwise
the next `kubeadm upgrade` makes kube-proxy wait for a ConfigMap that does not exist.";

/// Points kube-proxy at its original address again.
pub async fn disable() -> Result<()> {
    let (client, listen) = connect().await?;
    let original = original_address(&kubeadm_kubeconfig(&client).await?, listen)?;
    let map = config_maps(&client).get_opt(OWN_NAME).await?;
    let set = daemon_sets(&client).get(NAME).await?;
    // The ConfigMap is deleted last, so without it nothing is left to do.
    if map.is_none() && !is_patched(&set) {
        println!("kube-proxy does not use proreus.");
        return Ok(());
    }
    cluster::user_name(Path::new(cluster::ADMIN_KUBECONFIG), &original)
        .await
        .with_context(|| {
            format!(
                "cannot use the original address {}; nothing was changed",
                original.server
            )
        })?;
    switch_back(&client, listen, &original).await?;
    println!("Done. kube-proxy uses {} again.", original.server);
    println!("{REMOVE_PATCH}");
    Ok(())
}

/// Creates what kube-proxy needs to use proreus, then makes the DaemonSet use it.
async fn switch(client: &Client, kubeconfig: &str, local: &Address) -> Result<()> {
    // While the Pods restart, some do not use proreus yet, which is not a reset.
    remove_mark(client).await?;
    let map = json!({
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "metadata": {"name": OWN_NAME},
        "data": {KUBECONFIG: kubeconfig},
    });
    let force = PatchParams::apply("proreus").force();
    config_maps(client)
        .patch(OWN_NAME, &force, &Patch::Apply(map))
        .await
        .with_context(|| format!("creating the {OWN_NAME} ConfigMap"))?;
    allow_reading(client).await?;

    let mut patch: Value = serde_json::from_str(PATCH)?;
    patch["spec"]["template"]["metadata"] = json!({"annotations": {SERVER: local.server}});
    patch_daemon_set(client, patch).await
}

/// Lets all nodes read the ConfigMap of proreus.
async fn allow_reading(client: &Client) -> Result<()> {
    cluster::apply_rbac(client, NAMESPACE, OWN_NAME, RBAC)
        .await
        .context("applying deploy/kube-proxy-rbac.yaml")
}

/// Undoes `switch`. The ConfigMap goes last: Pods that still use it cannot start
/// without it, and it shows that this has to be run again after an interruption.
async fn switch_back(client: &Client, listen: SocketAddr, original: &Address) -> Result<()> {
    println!(
        "Restarting kube-proxy on all nodes to use {} ...",
        original.server
    );
    remove_mark(client).await?;
    let volume = json!({"name": NAME, "projected": null, "configMap": {"name": NAME}});
    let patch = json!({"spec": {"template": {
        "metadata": {"annotations": {SERVER: null}},
        "spec": {"volumes": [volume]},
    }}});
    patch_daemon_set(client, patch).await?;
    wait_for_rollout(client).await?;
    wait_for_this_node(listen, false).await?;

    let params = DeleteParams::default();
    let bindings = Api::<RoleBinding>::namespaced(client.clone(), NAMESPACE);
    unless_missing(bindings.delete(OWN_NAME, &params).await)?;
    let roles = Api::<Role>::namespaced(client.clone(), NAMESPACE);
    unless_missing(roles.delete(OWN_NAME, &params).await)?;
    unless_missing(config_maps(client).delete(OWN_NAME, &params).await)
}

async fn remove_mark(client: &Client) -> Result<()> {
    unless_missing(set_mark(client, false).await)
}

/// Fails if the ConfigMap does not exist.
async fn set_mark(client: &Client, switched: bool) -> kube::Result<ConfigMap> {
    let value = switched.then_some("true");
    let patch = Patch::Merge(json!({"metadata": {"annotations": {SWITCHED: value}}}));
    let maps = config_maps(client);
    maps.patch(OWN_NAME, &PatchParams::default(), &patch).await
}

fn unless_missing<T>(result: kube::Result<T>) -> Result<()> {
    match result {
        Err(kube::Error::Api(status)) if status.code == 404 => Ok(()),
        result => result
            .map(drop)
            .with_context(|| format!("changing {OWN_NAME}")),
    }
}

/// Whether `enable` finished before, and nothing has changed since.
fn is_complete(map: Option<&ConfigMap>, kubeconfig: &str, set: &DaemonSet) -> bool {
    let Some(map) = map else { return false };
    let annotations = map.metadata.annotations.as_ref();
    let marked = annotations.is_some_and(|annotations| annotations.contains_key(SWITCHED));
    let data = map.data.as_ref().and_then(|data| data.get(KUBECONFIG));
    marked && data.is_some_and(|data| data == kubeconfig) && is_patched(set)
}

fn is_patched(set: &DaemonSet) -> bool {
    set.spec
        .template
        .spec
        .as_ref()
        .is_some_and(uses_own_config_map)
}

fn uses_own_config_map(pod: &PodSpec) -> bool {
    let volumes = pod.volumes.iter().flatten();
    let projected = volumes.filter_map(|volume| volume.projected.as_ref());
    let mut sources = projected.flat_map(|projected| projected.sources.iter().flatten());
    sources.any(|source| {
        let map = source.config_map.as_ref();
        map.is_some_and(|map| map.name == OWN_NAME)
    })
}

/// Whether kube-proxy was switched to `listen` and not switched back, also if
/// something has reset it since.
pub async fn was_switched(kubelet: &Path, address: &Address, listen: SocketAddr) -> Result<bool> {
    let maps = config_maps(&cluster::client(kubelet, address).await?);
    let deadline = Instant::now() + FORBIDDEN_LIMIT;
    loop {
        match maps.get(OWN_NAME).await {
            Ok(map) => {
                let address = kubeconfig_of(&map).and_then(kubeconfig::parse);
                let address = address.with_context(|| format!("in the {OWN_NAME} ConfigMap"))?;
                return Ok(address.uses(listen));
            }
            Err(kube::Error::Api(status)) if status.code == 404 => return Ok(false),
            Err(kube::Error::Api(status)) if status.code == 403 => {
                if Instant::now() >= deadline {
                    return Ok(false);
                }
                time::sleep(Duration::from_secs(1)).await;
            }
            Err(error) => {
                return Err(error).with_context(|| format!("reading the {OWN_NAME} ConfigMap"));
            }
        }
    }
}

/// Whether kube-proxy runs on this node, but does not use `listen`.
pub async fn bypasses(
    kubelet: &Path,
    address: &Address,
    node: &str,
    listen: SocketAddr,
) -> Result<bool> {
    let pods = Api::<Pod>::namespaced(cluster::client(kubelet, address).await?, NAMESPACE);
    let on_this_node = ListParams::default()
        .labels("k8s-app=kube-proxy")
        .fields(&format!("spec.nodeName={node}"));
    let pods = pods
        .list(&on_this_node)
        .await
        .context("reading the kube-proxy Pod of this node")?;
    let was_switched = was_switched(kubelet, address, listen).await?;
    Ok(any_bypasses(&pods.items, was_switched))
}

/// A Pod can use the ConfigMap before it exists: kubeadm can apply the patch first.
fn any_bypasses(pods: &[Pod], was_switched: bool) -> bool {
    let mut specs = pods.iter().filter_map(|pod| pod.spec.as_ref());
    specs.any(|pod| !was_switched || !uses_own_config_map(pod))
}

async fn connect() -> Result<(Client, SocketAddr)> {
    let admin = Path::new(cluster::ADMIN_KUBECONFIG);
    ensure!(
        admin.exists(),
        "{} does not exist: run this on a CP node",
        admin.display()
    );
    let config = Config::load(Path::new(CONFIG)).context("run `proreus install` first")?;
    let local = cluster::local_endpoint(config.listen);
    cluster::user_name(admin, &local)
        .await
        .context("cannot use the API through proreus")?;
    Ok((cluster::client(admin, &local).await?, config.listen))
}

fn config_maps(client: &Client) -> Api<ConfigMap> {
    Api::namespaced(client.clone(), NAMESPACE)
}

fn daemon_sets(client: &Client) -> Api<DaemonSet> {
    Api::namespaced(client.clone(), NAMESPACE)
}

async fn kubeadm_kubeconfig(client: &Client) -> Result<String> {
    let map = config_maps(client).get_opt(NAME).await?;
    let map = map.context("this cluster has no kube-proxy that kubeadm installed")?;
    let text = kubeconfig_of(&map).context("in the kube-proxy ConfigMap")?;
    Ok(text.into())
}

fn kubeconfig_of(map: &ConfigMap) -> Result<&str> {
    let text = map.data.as_ref().and_then(|data| data.get(KUBECONFIG));
    text.map(String::as_str).context("it has no kubeconfig")
}

/// The address in kubeadm's ConfigMap.
fn original_address(kubeadm_kubeconfig: &str, listen: SocketAddr) -> Result<Address> {
    let original = kubeconfig::parse(kubeadm_kubeconfig).context("in the kube-proxy ConfigMap")?;
    ensure!(
        !original.uses(listen),
        "nothing was changed: the kube-proxy ConfigMap itself points at proreus, so the original \
        address is unknown. If an older version of proreus changed it, run `proreus disable \
        kube-proxy` with that version first"
    );
    Ok(original)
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

async fn patch_daemon_set(client: &Client, patch: Value) -> Result<()> {
    daemon_sets(client)
        .patch(NAME, &PatchParams::default(), &Patch::Strategic(patch))
        .await
        .context("restarting kube-proxy")?;
    Ok(())
}

/// Waits until kube-proxy has restarted node by node, if it has to.
async fn wait_for_rollout(client: &Client) -> Result<()> {
    let sets = daemon_sets(client);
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
        let clients = node_client::other_clients(listen)?;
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

    fn set_with(volume: &Value) -> DaemonSet {
        serde_json::from_value(json!({"spec": {
            "selector": {},
            "template": {"spec": {"containers": [], "volumes": [volume]}},
        }}))
        .unwrap()
    }

    #[test]
    fn only_a_complete_switch_needs_no_change() {
        let patch: Value = serde_json::from_str(PATCH).unwrap();
        let switched = set_with(&patch["spec"]["template"]["spec"]["volumes"][0]);
        let reset = set_with(&json!({"name": NAME, "configMap": {"name": NAME}}));
        let map = |mark: Option<&str>, kubeconfig: &str| -> ConfigMap {
            let annotations = mark.map(|mark| json!({SWITCHED: mark}));
            serde_json::from_value(json!({
                "metadata": {"annotations": annotations},
                "data": {KUBECONFIG: kubeconfig},
            }))
            .unwrap()
        };
        let marked = map(Some("true"), "current");
        for (case, map, set, expected) in [
            ("complete", Some(&marked), &switched, true),
            ("never switched", None, &reset, false),
            ("reset", Some(&marked), &reset, false),
            ("created with the patch", None, &switched, false),
            ("interrupted", Some(&map(None, "current")), &switched, false),
            (
                "another address",
                Some(&map(Some("true"), "old")),
                &switched,
                false,
            ),
        ] {
            assert_eq!(is_complete(map, "current", set), expected, "{case}");
        }
    }

    #[test]
    fn notices_a_pod_that_bypasses_proreus() {
        let patch: Value = serde_json::from_str(PATCH).unwrap();
        let pod = |volume: &Value| -> Pod {
            serde_json::from_value(json!({"spec": {"containers": [], "volumes": [volume]}}))
                .unwrap()
        };
        let switched = pod(&patch["spec"]["template"]["spec"]["volumes"][0]);
        let reset = pod(&json!({"name": NAME, "configMap": {"name": NAME}}));
        for (case, pods, was_switched, expected) in [
            ("no kube-proxy", vec![], false, false),
            ("switched", vec![switched.clone()], true, false),
            ("created with the patch", vec![switched], false, true),
            ("never switched", vec![reset.clone()], false, true),
            ("reset", vec![reset], true, true),
        ] {
            assert_eq!(any_bypasses(&pods, was_switched), expected, "{case}");
        }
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
