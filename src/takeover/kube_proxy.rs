//! `proreus enable kube-proxy` and `proreus disable kube-proxy`.
//!
//! All kube-proxy Pods share one DaemonSet, so they can only switch together,
//! once every node has proreus. kubeadm's ConfigMap is not changed: the switch is a
//! ConfigMap that belongs to proreus, and a patch that makes the DaemonSet use it.

use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use aws_lc_rs::digest;
use k8s_openapi::api::apps::v1::DaemonSet;
use k8s_openapi::api::core::v1::{ConfigMap, Node, Pod, PodSpec};
use k8s_openapi::api::rbac::v1::{Role, RoleBinding};
use kube::api::{DeleteParams, ListParams, Patch, PatchParams};
use kube::{Api, Client};
use serde_json::{Value, json};
use tokio::time;

use crate::config::{CONFIG, Config};
use crate::takeover::kubeconfig::{self, Address};
use crate::takeover::policy::SeenSwitch;
use crate::takeover::{cluster, node_client};

/// The annotation of a node that has proreus. Its value is the local endpoint.
pub const NODE_MARK: &str = "proreus/listen";
/// The annotation of the ConfigMap of proreus while the switch is complete. If
/// kube-proxy does not use proreus then, something else has reset it.
const SWITCHED: &str = "proreus/switched";
/// The annotation of the Pods that holds a hash of the kubeconfig they started
/// with. Changing it restarts them.
const KUBECONFIG_HASH: &str = "proreus/kubeconfig-sha256";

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
        let mut result = switch(&client, &kubeconfig).await;
        if result.is_ok() {
            wait_for_rollout(&client).await?;
            result = wait_for_this_node(listen, true).await;
        }
        if let Err(error) = result {
            eprintln!("Failed: {error:#}");
            switch_back(&client, listen, &original)
                .await
                .context("kube-proxy could not use proreus, and was not switched back: run `proreus disable kube-proxy`")?;
            bail!("kube-proxy could not use proreus, and was switched back\n{REMOVE_PATCH}");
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
    let kubeadm_map = config_maps(&client).get_opt(NAME).await?;
    let map = config_maps(&client).get_opt(OWN_NAME).await?;
    let set = daemon_sets(&client).get_opt(NAME).await?;
    match disable_step(kubeadm_map.as_ref(), map.as_ref(), set.as_ref()) {
        DisableStep::Nothing => {
            if let Some(map) = &kubeadm_map {
                original_address(kubeconfig_of_kubeadm(map)?, listen)?;
            }
            println!("kube-proxy does not use proreus.");
        }
        DisableStep::SwitchBack(kubeadm_map) => {
            let original = original_address(kubeconfig_of_kubeadm(kubeadm_map)?, listen)?;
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
        }
        DisableStep::OnlyRemove { patched } => {
            if patched {
                patch_daemon_set(&client, unpatch()).await?;
            }
            delete_objects(&client).await?;
            println!("Done. Everything that `proreus enable kube-proxy` created was removed.");
            if set.is_some() {
                println!(
                    "But kubeadm's ConfigMap {NAME} does not exist, so new kube-proxy Pods cannot"
                );
                println!(
                    "start. Create it again, or delete the DaemonSet if you do not need kube-proxy."
                );
            }
        }
    }
    println!("{REMOVE_PATCH}");
    Ok(())
}

/// What is left to do for `disable`.
#[derive(Debug, PartialEq)]
enum DisableStep<'a> {
    Nothing,
    /// Holds kubeadm's ConfigMap, which has the original address.
    SwitchBack(&'a ConfigMap),
    /// kube-proxy cannot restart, because something of kubeadm is missing. `patched`
    /// is whether its DaemonSet still uses the ConfigMap of proreus.
    OnlyRemove {
        patched: bool,
    },
}

fn disable_step<'a>(
    kubeadm_map: Option<&'a ConfigMap>,
    map: Option<&ConfigMap>,
    set: Option<&DaemonSet>,
) -> DisableStep<'a> {
    let patched = set.is_some_and(is_patched);
    // The ConfigMap is deleted last, so without it nothing is left to do.
    if map.is_none() && !patched {
        return DisableStep::Nothing;
    }
    match (kubeadm_map, set) {
        (Some(kubeadm_map), Some(_)) => DisableStep::SwitchBack(kubeadm_map),
        _ => DisableStep::OnlyRemove { patched },
    }
}

/// Creates what kube-proxy needs to use proreus, then makes the DaemonSet use it.
async fn switch(client: &Client, kubeconfig: &str) -> Result<()> {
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

    patch_daemon_set(client, patch_for(kubeconfig)?).await
}

/// Makes the DaemonSet use the ConfigMap of proreus. Any change of `kubeconfig`
/// restarts the Pods, because kube-proxy only reads it at the start.
fn patch_for(kubeconfig: &str) -> Result<Value> {
    let hash = digest::digest(&digest::SHA256, kubeconfig.as_bytes());
    let hash: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    let mut patch: Value = serde_json::from_str(PATCH)?;
    patch["spec"]["template"]["metadata"] = json!({"annotations": {KUBECONFIG_HASH: hash}});
    Ok(patch)
}

/// Undoes `patch_for`.
fn unpatch() -> Value {
    let volume = json!({"name": NAME, "projected": null, "configMap": {"name": NAME}});
    json!({"spec": {"template": {
        "metadata": {"annotations": {KUBECONFIG_HASH: null}},
        "spec": {"volumes": [volume]},
    }}})
}

/// Lets all nodes read the ConfigMap of proreus.
async fn allow_reading(client: &Client) -> Result<()> {
    cluster::apply_rbac(client, NAMESPACE, OWN_NAME, RBAC)
        .await
        .context("applying deploy/kube-proxy-rbac.yaml")
}

/// Undoes `switch`.
async fn switch_back(client: &Client, listen: SocketAddr, original: &Address) -> Result<()> {
    println!(
        "Restarting kube-proxy on all nodes to use {} ...",
        original.server
    );
    remove_mark(client).await?;
    patch_daemon_set(client, unpatch()).await?;
    wait_for_rollout(client).await?;
    wait_for_this_node(listen, false).await?;
    delete_objects(client).await
}

/// The ConfigMap goes last: Pods that still use it cannot start without it, and it
/// shows that `disable` has to be run again after an interruption.
async fn delete_objects(client: &Client) -> Result<()> {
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
    let data = map.data.as_ref().and_then(|data| data.get(KUBECONFIG));
    is_marked(map) && data.is_some_and(|data| data == kubeconfig) && is_patched(set)
}

fn is_marked(map: &ConfigMap) -> bool {
    let annotations = map.metadata.annotations.as_ref();
    annotations.is_some_and(|annotations| annotations.contains_key(SWITCHED))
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

/// Which ConfigMaps point kube-proxy at the local endpoint.
#[derive(Debug, PartialEq, Eq)]
struct Switched {
    own: bool,
    /// Version 0.1.0-rc.1 changed kubeadm's ConfigMap instead.
    kubeadm: bool,
}

impl Switched {
    fn new(
        own: Option<&ConfigMap>,
        kubeadm: Option<&ConfigMap>,
        listen: SocketAddr,
    ) -> Result<Self> {
        let uses = |name: &str, map: Option<&ConfigMap>| -> Result<bool> {
            let Some(map) = map else { return Ok(false) };
            let address = kubeconfig_of(map).and_then(kubeconfig::parse);
            let address = address.with_context(|| format!("in the {name} ConfigMap"))?;
            Ok(address.uses(listen))
        };
        Ok(Self {
            own: uses(OWN_NAME, own)?,
            kubeadm: uses(NAME, kubeadm)?,
        })
    }

    /// Reads the ConfigMaps with the credentials of kubelet.
    async fn read(kubelet: &Path, address: &Address, listen: SocketAddr) -> Result<Self> {
        let maps = config_maps(&cluster::client(kubelet, address).await?);
        let deadline = Instant::now() + FORBIDDEN_LIMIT;
        let own = get_if_allowed(&maps, OWN_NAME, deadline).await?;
        // kubelet may only read it while a kube-proxy Pod is on its node.
        let kubeadm = get_if_allowed(&maps, NAME, deadline).await?;
        Self::new(own.as_ref(), kubeadm.as_ref(), listen)
    }
}

/// Whether kube-proxy was switched to `listen` and not switched back, also if
/// something has reset it since.
pub async fn was_switched(kubelet: &Path, address: &Address, listen: SocketAddr) -> Result<bool> {
    let switched = Switched::read(kubelet, address, listen).await?;
    Ok(switched.own || switched.kubeadm)
}

/// `None` if the ConfigMap does not exist, or is still forbidden at the deadline.
async fn get_if_allowed(
    maps: &Api<ConfigMap>,
    name: &str,
    deadline: Instant,
) -> Result<Option<ConfigMap>> {
    loop {
        match maps.get_opt(name).await {
            Err(kube::Error::Api(status)) if status.code == 403 => {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                time::sleep(Duration::from_secs(1)).await;
            }
            result => return result.with_context(|| format!("reading the {name} ConfigMap")),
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
    let client = cluster::client(kubelet, address).await?;
    let pods = pods_of_node(&client, node).await?;
    let switched = Switched::read(kubelet, address, listen).await?;
    Ok(any_bypasses(&pods, &switched))
}

async fn pods_of_node(client: &Client, node: &str) -> Result<Vec<Pod>> {
    let on_this_node = ListParams::default()
        .labels("k8s-app=kube-proxy")
        .fields(&format!("spec.nodeName={node}"));
    let pods = Api::<Pod>::namespaced(client.clone(), NAMESPACE)
        .list(&on_this_node)
        .await
        .context("reading the kube-proxy Pod of this node")?;
    Ok(pods.items)
}

/// A Pod can use the ConfigMap before it exists: kubeadm can apply the patch first.
fn any_bypasses(pods: &[Pod], switched: &Switched) -> bool {
    let mut specs = pods.iter().filter_map(|pod| pod.spec.as_ref());
    specs.any(|pod| {
        if uses_own_config_map(pod) {
            !switched.own
        } else {
            !switched.kubeadm
        }
    })
}

/// What this node shows of the switch, read with the credentials of kubelet. Fails if
/// the node cannot tell.
pub async fn read_switch(kubelet: &Path, address: &Address) -> Result<SeenSwitch> {
    let client = cluster::client(kubelet, address).await?;
    let map = match config_maps(&client).get_opt(OWN_NAME).await {
        Err(kube::Error::Api(status)) if status.code == 403 => return Ok(SeenSwitch::Forbidden),
        result => result.with_context(|| format!("reading the {OWN_NAME} ConfigMap"))?,
    };
    if !map.as_ref().is_some_and(is_marked) {
        return Ok(SeenSwitch::NotComplete);
    }
    let user = cluster::user_name(kubelet, address).await?;
    let pods = pods_of_node(&client, cluster::node_of(&user)?).await?;
    switch_of_pods(&pods).context("no kube-proxy Pod runs on this node")
}

/// What the Pods show while the switch is marked as complete. `None` without a
/// Pod. One that is terminating can still be from before the switch.
fn switch_of_pods(pods: &[Pod]) -> Option<SeenSwitch> {
    let staying = pods
        .iter()
        .filter(|pod| pod.metadata.deletion_timestamp.is_none());
    let specs: Vec<_> = staying.filter_map(|pod| pod.spec.as_ref()).collect();
    match specs.as_slice() {
        [] => None,
        specs if specs.iter().all(|pod| uses_own_config_map(pod)) => Some(SeenSwitch::InPlace),
        _ => Some(SeenSwitch::Reset),
    }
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
    Ok(kubeconfig_of_kubeadm(&map)?.into())
}

fn kubeconfig_of_kubeadm(map: &ConfigMap) -> Result<&str> {
    kubeconfig_of(map).context("in the kube-proxy ConfigMap")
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
        for (case, pods, own, kubeadm, expected) in [
            ("no kube-proxy", vec![], false, false, false),
            ("switched", vec![switched.clone()], true, false, false),
            ("created with the patch", vec![switched], false, false, true),
            ("never switched", vec![reset.clone()], false, false, true),
            ("reset", vec![reset.clone()], true, false, true),
            ("switched by 0.1.0-rc.1", vec![reset], false, true, false),
        ] {
            let switched = Switched { own, kubeadm };
            assert_eq!(any_bypasses(&pods, &switched), expected, "{case}");
        }
    }

    #[test]
    fn sees_a_reset_in_the_pods_that_stay() {
        let patch: Value = serde_json::from_str(PATCH).unwrap();
        let pod = |volume: &Value, deleted: Option<&str>| -> Pod {
            serde_json::from_value(json!({
                "metadata": {"deletionTimestamp": deleted},
                "spec": {"containers": [], "volumes": [volume]},
            }))
            .unwrap()
        };
        let own = &patch["spec"]["template"]["spec"]["volumes"][0];
        let kubeadm = &json!({"name": NAME, "configMap": {"name": NAME}});
        let deleted = Some("2026-01-01T00:00:00Z");
        for (case, pods, expected) in [
            ("switched", vec![pod(own, None)], Some(SeenSwitch::InPlace)),
            ("reset", vec![pod(kubeadm, None)], Some(SeenSwitch::Reset)),
            (
                "just switched",
                vec![pod(kubeadm, deleted), pod(own, None)],
                Some(SeenSwitch::InPlace),
            ),
            (
                "just reset",
                vec![pod(own, deleted), pod(kubeadm, None)],
                Some(SeenSwitch::Reset),
            ),
            ("between two Pods", vec![pod(kubeadm, deleted)], None),
            ("no kube-proxy", vec![], None),
        ] {
            assert_eq!(switch_of_pods(&pods), expected, "{case}");
        }
    }

    fn map_with(server: &str) -> ConfigMap {
        let kubeconfig = format!("clusters: [{{name: a, cluster: {{server: '{server}'}}}}]");
        serde_json::from_value(json!({"data": {KUBECONFIG: kubeconfig}})).unwrap()
    }

    #[test]
    fn finds_the_switch_in_both_config_maps() {
        let listen = "127.0.0.1:6543".parse().unwrap();
        let local = map_with("https://127.0.0.1:6543");
        let original = map_with("https://api.example.com:6443");
        for (case, own, kubeadm, expected) in [
            ("no kube-proxy", None, None, (false, false)),
            ("not switched", None, Some(&original), (false, false)),
            ("switched", Some(&local), Some(&original), (true, false)),
            (
                "another `listen`",
                Some(&original),
                Some(&original),
                (false, false),
            ),
            ("switched by 0.1.0-rc.1", None, Some(&local), (false, true)),
        ] {
            let switched = Switched::new(own, kubeadm, listen).unwrap();
            assert_eq!((switched.own, switched.kubeadm), expected, "{case}");
        }
        let broken = ConfigMap::default();
        assert!(Switched::new(Some(&broken), None, listen).is_err());
        assert!(Switched::new(None, Some(&broken), listen).is_err());
    }

    #[test]
    fn disable_does_not_need_what_kubeadm_created() {
        let patch: Value = serde_json::from_str(PATCH).unwrap();
        let patched = set_with(&patch["spec"]["template"]["spec"]["volumes"][0]);
        let reset = set_with(&json!({"name": NAME, "configMap": {"name": NAME}}));
        let kubeadm = &map_with("https://api.example.com:6443");
        let own = Some(&map_with("https://127.0.0.1:6543"));
        let remove = |patched| DisableStep::OnlyRemove { patched };
        for (case, kubeadm_map, map, set, expected) in [
            (
                "switched",
                Some(kubeadm),
                own,
                Some(&patched),
                DisableStep::SwitchBack(kubeadm),
            ),
            (
                "reset",
                Some(kubeadm),
                own,
                Some(&reset),
                DisableStep::SwitchBack(kubeadm),
            ),
            (
                "created with the patch",
                Some(kubeadm),
                None,
                Some(&patched),
                DisableStep::SwitchBack(kubeadm),
            ),
            (
                "not switched",
                Some(kubeadm),
                None,
                Some(&reset),
                DisableStep::Nothing,
            ),
            ("no DaemonSet", Some(kubeadm), own, None, remove(false)),
            ("no ConfigMap", None, own, Some(&patched), remove(true)),
            (
                "reset, no ConfigMap",
                None,
                own,
                Some(&reset),
                remove(false),
            ),
            ("no kube-proxy", None, own, None, remove(false)),
            ("nothing left", None, None, None, DisableStep::Nothing),
        ] {
            assert_eq!(disable_step(kubeadm_map, map, set), expected, "{case}");
        }
    }

    #[test]
    fn restarts_after_any_change_of_the_kubeconfig() {
        let hash = |kubeconfig: &str| {
            let patch = patch_for(kubeconfig).unwrap();
            let hash = &patch["spec"]["template"]["metadata"]["annotations"][KUBECONFIG_HASH];
            hash.as_str().unwrap().to_owned()
        };
        let kubeconfig = "server: https://127.0.0.1:6543\ncertificate-authority: old\n";
        assert_eq!(hash(kubeconfig), hash(kubeconfig));
        assert_ne!(hash(kubeconfig), hash(&kubeconfig.replace("old", "new")));
        assert_eq!(
            hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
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
