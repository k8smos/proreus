//! `proreus install` and `proreus uninstall`: change this node, and nothing else
//! except for the permissions in `deploy/rbac.yaml`.

use std::fs;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use http::Request;
use k8s_openapi::api::coordination::v1::Lease;
use k8s_openapi::api::core::v1::Node;
use k8s_openapi::api::discovery::v1::EndpointSlice;
use kube::api::{ListParams, Patch, PatchParams};
use kube::{Api, Client};
use serde_json::json;
use tokio::{net, time};

use crate::config::{CONFIG, Config};
use crate::takeover::kubeconfig::{self, Address};
use crate::takeover::node_client::{self, NodeClient};
use crate::takeover::policy::Step;
use crate::takeover::{cluster, kube_proxy, policy};

const UNIT: &str = "/etc/systemd/system/proreus.service";
const UNIT_TEXT: &str = include_str!("../../deploy/proreus.service");
const RBAC: &str = include_str!("../../deploy/rbac.yaml");
const UNIT_BINARY: &str = "/usr/local/bin/proreus";
const STATE: &str = "/var/lib/proreus";
/// Holds one file per node client: where its kubeconfig pointed before the takeover.
const ORIGINALS: &str = "/var/lib/proreus/original";

/// Lower ports need the capability `CAP_NET_BIND_SERVICE`.
const FIRST_UNPRIVILEGED_PORT: u16 = 1024;

const START_LIMIT: Duration = Duration::from_secs(30);
const READY_LIMIT: Duration = Duration::from_secs(120);

/// Installs the service and takes over this node's node clients.
///
/// Running it again continues an interrupted installation, or restarts the
/// service with this binary. If a step fails, everything that this run changed
/// is restored. That does not include the binary, which was replaced before.
pub async fn install(seeds: &[String]) -> Result<()> {
    let mut undo = Undo::default();
    let Err(error) = try_install(seeds, &mut undo).await else {
        println!("Done. This node now reaches the API servers through proreus.");
        return Ok(());
    };
    eprintln!("Failed: {error:#}");
    eprintln!("Restoring the node ...");
    match undo.run().await {
        Ok(()) => bail!("the installation failed and was undone"),
        Err(undo_error) => {
            bail!("the installation failed, and not everything recovered: {undo_error:#}")
        }
    }
}

async fn try_install(seeds: &[String], undo: &mut Undo) -> Result<()> {
    let kubelet = NodeClient::Kubelet.kubeconfig();
    ensure!(
        kubelet.exists(),
        "{} does not exist: join the cluster first",
        kubelet.display()
    );

    if !Path::new(CONFIG).exists() {
        let text = new_config(seeds, &kubeconfig::read(&kubelet)?)?;
        undo.config = true;
        create(Path::new(CONFIG), &text)?;
    } else if !seeds.is_empty() {
        bail!("{CONFIG} already exists: change the seeds there");
    }
    let config = Config::load(Path::new(CONFIG))?;
    ensure!(
        config.listen.is_ipv4(),
        "the installer only supports an IPv4 `listen` address"
    );
    check_sandbox_allows(&config).with_context(|| format!("in {CONFIG}"))?;
    let local = cluster::local_endpoint(config.listen);

    println!("Starting the service ...");
    let running = node_client::systemctl(&["is-active", "--quiet", "proreus"]).is_ok();
    if !running {
        net::TcpListener::bind(config.listen)
            .await
            .with_context(|| format!("{} is not free", config.listen))?;
    }
    let binary = std::env::current_exe()?;
    undo.service = Some(match read_if_exists(Path::new(UNIT))? {
        Some(text) => ServiceChange::Replaced {
            text,
            local: local.clone(),
        },
        None => ServiceChange::Created,
    });
    create(Path::new(UNIT), &unit(&binary)?)?;
    node_client::systemctl(&["daemon-reload"])?;
    node_client::systemctl(&["enable", "--quiet", "proreus"])?;
    node_client::systemctl(&["restart", "proreus"])?;
    wait_for_api(&kubelet, &local).await?;
    ensure_permission(&kubelet, &local).await?;

    undo.was_ready = is_ready(&get_node(&kubelet, &local).await?);

    let node_clients = NodeClient::on_this_node();
    for node_client in &node_clients {
        ensure!(
            node_client.is_running(),
            "{} is not running",
            node_client.process()
        );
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
        let connected = original.uses(config.listen) && node_client.is_connected(config.listen)?;
        match policy::takeover_step(&original, config.listen, connected) {
            Step::ChangeAddress => {}
            step @ (Step::OnlyRestart | Step::Nothing) => {
                if step == Step::OnlyRestart {
                    node_client.restart(&[config.listen]).await?;
                }
                println!("{} already uses proreus.", node_client.process());
                continue;
            }
        }
        println!("Taking over {} ...", node_client.process());
        create(&original_path(node_client), &original.to_toml())?;
        undo.node_clients.push((node_client, original));
        kubeconfig::write(&path, &local)?;
        node_client.restart(&[config.listen]).await?;
        if node_client == NodeClient::Kubelet {
            wait_for_kubelet(&path, undo.was_ready).await?;
        }
    }
    mark_node(&kubelet, Some(config.listen)).await?;
    if !undo.was_ready {
        println!("The node is still not Ready, as before. Does it have a CNI plugin?");
    }
    if kube_proxy::address(&kubelet, &local)
        .await?
        .is_some_and(|address| !address.uses(config.listen))
    {
        println!("kube-proxy still bypasses proreus. Once all nodes have proreus, run");
        println!("`proreus enable kube-proxy` on a CP node.");
    }
    Ok(())
}

/// What one run of `install` changed.
#[derive(Default)]
struct Undo {
    config: bool,
    service: Option<ServiceChange>,
    was_ready: bool,
    node_clients: Vec<(NodeClient, Address)>,
}

enum ServiceChange {
    Created,
    /// Holds the previous service file.
    Replaced {
        text: String,
        local: Address,
    },
}

impl Undo {
    /// Restores as much as possible: a step that fails does not stop the others.
    /// Reports all failures together.
    async fn run(self) -> Result<()> {
        let mut failures = Failures::default();
        // All files first: a node client that keeps crashing then recovers on its own.
        // Those that fail are tried again, and reported, below.
        for (node_client, original) in &self.node_clients {
            let _ = restore_address(*node_client, original);
        }
        // Before the restarts: node clients of an earlier run already depend on it.
        if let Some(ServiceChange::Replaced { text, local }) = &self.service {
            restore_service(text, local, &mut failures).await;
            eprintln!("The proreus binary was not restored. If you replaced it, put the");
            eprintln!("previous version back and run `systemctl restart proreus`.");
        }
        let mut all_restored = true;
        for (node_client, original) in self.node_clients.iter().rev() {
            let process = node_client.process();
            let restored = restore(*node_client, original, self.was_ready).await;
            failures.check(process, restored);
            if points_at(*node_client, original) {
                let record = remove_file(&original_path(*node_client));
                failures.check("the record of the original address", record);
            } else {
                all_restored = false;
            }
        }
        let created = matches!(self.service, Some(ServiceChange::Created));
        if created && !all_restored {
            failures.add(
                "the service was kept, because a node client still uses it: \
                run `proreus uninstall` once the cause is gone"
                    .into(),
            );
            return failures.into_result();
        }
        if created {
            let disabled = node_client::systemctl(&["disable", "--quiet", "--now", "proreus"]);
            failures.check("the service", disabled);
            failures.check("the service file", remove_file(Path::new(UNIT)));
            failures.check("the service", node_client::systemctl(&["daemon-reload"]));
            failures.check("the state directory", remove_dir(Path::new(STATE)));
        }
        if self.config {
            failures.check("the configuration", remove_file(Path::new(CONFIG)));
        }
        failures.into_result()
    }
}

/// Collects what failed, so that the remaining steps still run.
#[derive(Default)]
struct Failures(Vec<String>);

impl Failures {
    fn check(&mut self, what: &str, result: Result<()>) {
        if let Err(error) = result {
            self.add(format!("{what}: {error:#}"));
        }
    }

    fn add(&mut self, failure: String) {
        self.0.push(failure);
    }

    fn into_result(self) -> Result<()> {
        ensure!(self.0.is_empty(), "\n- {}", self.0.join("\n- "));
        Ok(())
    }
}

/// Restores this node's node clients and removes the service.
///
/// The configuration file and the binary stay.
pub async fn uninstall() -> Result<()> {
    let config = Config::load(Path::new(CONFIG))?;
    let local = cluster::local_endpoint(config.listen);

    let kubelet = NodeClient::Kubelet.kubeconfig();
    let mut was_ready = false;
    if kubelet.exists() {
        let address = kubeconfig::read(&kubelet)?;
        was_ready = is_ready(&get_node(&kubelet, &address).await?);
        ensure!(
            !kube_proxy::address(&kubelet, &address)
                .await?
                .is_some_and(|address| address.uses(config.listen)),
            "kube-proxy uses proreus: run `proreus disable kube-proxy` on a CP node first"
        );
    }
    let others = node_client::other_clients(config.listen)?;
    ensure!(
        others.is_empty(),
        "these programs still use proreus, change their API server address first: {}",
        others.join(", ")
    );

    let mut originals = Vec::new();
    for node_client in NodeClient::on_this_node() {
        let path = node_client.kubeconfig();
        let current = kubeconfig::read(&path)?;
        let connected = !current.uses(config.listen) && node_client.is_connected(config.listen)?;
        let original = match policy::restore_step(&current, config.listen, connected) {
            Step::ChangeAddress => original(node_client, &local).await?,
            Step::OnlyRestart => current,
            Step::Nothing => continue,
        };
        ensure!(
            !original.uses(config.listen),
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

    for (node_client, original) in &originals {
        println!(
            "Restoring {} to {} ...",
            node_client.process(),
            original.server
        );
        restore(*node_client, original, was_ready).await.context(
            "proreus is still running, so nothing is cut off: run `proreus uninstall` again",
        )?;
    }
    if kubelet.exists() {
        mark_node(&kubelet, None).await?;
    }
    println!("Removing the service ...");
    remove_service()?;
    remove_dir(Path::new(STATE))?;
    println!("Done. {CONFIG}, the binary and the cluster permissions were kept.");
    Ok(())
}

async fn restore(node_client: NodeClient, original: &Address, was_ready: bool) -> Result<()> {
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

/// Puts the previous service file back, and checks that the service works with it.
async fn restore_service(text: &str, local: &Address, failures: &mut Failures) {
    failures.check("the service file", create(Path::new(UNIT), text));
    for arguments in [&["daemon-reload"][..], &["restart", "proreus"]] {
        failures.check("the service", node_client::systemctl(arguments));
    }
    let works = wait_for_api(&NodeClient::Kubelet.kubeconfig(), local).await;
    failures.check("the service", works.map(drop));
}

/// Stops at the first failure, so that `uninstall` can be run again.
fn remove_service() -> Result<()> {
    node_client::systemctl(&["disable", "--quiet", "--now", "proreus"])?;
    remove_file(Path::new(UNIT))?;
    node_client::systemctl(&["daemon-reload"])
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            Err(error).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn remove_dir(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            Err(error).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn original_path(node_client: NodeClient) -> PathBuf {
    Path::new(ORIGINALS)
        .join(node_client.file_name())
        .with_extension("toml")
}

/// Where the node client pointed before the takeover. A node that joined through
/// proreus has no record of that, and gets the cluster endpoint.
async fn original(node_client: NodeClient, local: &Address) -> Result<Address> {
    let path = original_path(node_client);
    match read_if_exists(&path)? {
        Some(text) => toml::from_str(&text).with_context(|| format!("in {}", path.display())),
        None => cluster::cluster_endpoint(local).await,
    }
}

fn read_if_exists(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Uses the seeds, or else the address that kubelet uses now.
fn new_config(seeds: &[String], kubelet: &Address) -> Result<String> {
    let seeds = if seeds.is_empty() {
        vec![kubelet.host_and_port()?]
    } else {
        seeds.to_vec()
    };
    let text = format!("seeds = {seeds:?}\n");
    let config = Config::parse(&text)?;
    ensure!(
        !kubelet.uses(config.listen) || seeds != [config.listen.to_string()],
        "kubelet already uses the local endpoint: name the API servers with --seed"
    );
    Ok(text)
}

/// The proxy would only log a warning for some of these, or not start at all.
fn check_sandbox_allows(config: &Config) -> Result<()> {
    let listen = [
        ("listen", Some(config.listen)),
        ("metrics_listen", config.metrics_listen),
    ];
    for (key, address) in listen {
        ensure!(
            address.is_none_or(|address| address.port() >= FIRST_UNPRIVILEGED_PORT),
            "`{key}` must use port {FIRST_UNPRIVILEGED_PORT} or higher: \
            the service has no capabilities, and lower ports need one"
        );
    }
    let below_state = config.saved_list.strip_prefix(STATE).is_ok_and(|rest| {
        let mut parts = rest.components().peekable();
        parts.peek().is_some() && parts.all(|part| matches!(part, Component::Normal(_)))
    });
    ensure!(
        below_state,
        "`saved_list` must be below {STATE}: the service cannot write anywhere else"
    );
    Ok(())
}

fn unit(binary: &Path) -> Result<String> {
    let binary = binary
        .to_str()
        .context("the path of this binary is not UTF-8")?;
    ensure!(
        !binary.contains(|c: char| c.is_whitespace() || "%$\"'\\".contains(c)),
        "systemd cannot run {binary}: move it to a path without special characters"
    );
    Ok(UNIT_TEXT.replace(UNIT_BINARY, binary))
}

fn create(path: &Path, text: &str) -> Result<()> {
    let write = || {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(path, text)
    };
    write().with_context(|| format!("writing {}", path.display()))
}

async fn wait_for_api(kubelet: &Path, address: &Address) -> Result<String> {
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

/// Lets all nodes read the API server list, if this one may not yet.
///
/// Only a CP node has the administrator's credentials that this needs, so
/// install proreus there first. Permissions that work already are not changed.
async fn ensure_permission(kubelet: &Path, local: &Address) -> Result<()> {
    let client = cluster::client(kubelet, local).await?;
    let Err(error) = list_api_servers(&client).await else {
        return Ok(());
    };
    let forbidden = matches!(&error, kube::Error::Api(status) if status.code == 403);
    let admin = Path::new(cluster::ADMIN_KUBECONFIG);
    if !forbidden || !admin.exists() {
        let reason = match error {
            kube::Error::Api(status) => status.message,
            other => other.to_string(),
        };
        eprintln!("Warning: proreus cannot read the API server list: {reason}");
        eprintln!("Until it can, it only uses the seeds. This needs deploy/rbac.yaml.");
        return Ok(());
    }
    println!("Allowing all nodes to read the API server list ...");
    apply_rbac(admin, local)
        .await
        .context("applying deploy/rbac.yaml")?;
    let deadline = Instant::now() + START_LIMIT;
    while let Err(error) = list_api_servers(&client).await {
        ensure!(
            Instant::now() < deadline,
            "proreus still cannot read the API server list: {error}"
        );
        time::sleep(Duration::from_secs(1)).await;
    }
    Ok(())
}

async fn list_api_servers(client: &Client) -> kube::Result<()> {
    let api = Api::<EndpointSlice>::namespaced(client.clone(), "default");
    let only_kubernetes = ListParams::default().fields("metadata.name=kubernetes");
    api.list(&only_kubernetes).await.map(drop)
}

/// The API server parses the YAML itself.
async fn apply_rbac(admin: &Path, local: &Address) -> Result<()> {
    let client = cluster::client(admin, local).await?;
    for (resource, manifest) in rbac_manifests()? {
        let path = format!(
            "/apis/rbac.authorization.k8s.io/v1/namespaces/default/{resource}/proreus?fieldManager=proreus"
        );
        let request = Request::patch(path)
            .header("Content-Type", "application/apply-patch+yaml")
            .body(manifest.into())?;
        client.request_text(request).await?;
    }
    Ok(())
}

fn rbac_manifests() -> Result<[(&'static str, &'static str); 2]> {
    let (role, binding) = RBAC.split_once("\n---\n").context("unexpected layout")?;
    Ok([("roles", role), ("rolebindings", binding)])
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

#[cfg(test)]
mod tests {
    use super::*;

    fn address(server: &str) -> Address {
        Address {
            server: server.into(),
            tls_server_name: None,
        }
    }

    #[test]
    fn takes_seeds_from_kubelet_by_default() {
        let kubelet = address("https://api.example.com:6443");
        assert_eq!(
            new_config(&[], &kubelet).unwrap(),
            "seeds = [\"api.example.com:6443\"]\n"
        );
        let seeds = ["10.0.0.1".to_string(), "10.0.0.2".to_string()];
        assert_eq!(
            new_config(&seeds, &kubelet).unwrap(),
            "seeds = [\"10.0.0.1\", \"10.0.0.2\"]\n"
        );
    }

    #[test]
    fn needs_seeds_when_kubelet_already_uses_proreus() {
        // A node that joined with a discovery file has no `tls-server-name`.
        let joined_through_proreus = address("https://127.0.0.1:6543");
        let taken_over = cluster::local_endpoint(([127, 0, 0, 1], 6543).into());
        for kubelet in [joined_through_proreus, taken_over] {
            assert!(new_config(&[], &kubelet).is_err());
            assert!(new_config(&["10.0.0.1".into()], &kubelet).is_ok());
        }
    }

    #[test]
    fn refuses_settings_that_the_sandbox_does_not_allow() {
        for (setting, expected) in [
            ("", true),
            ("listen = '127.0.0.1:1024'", true),
            ("listen = '127.0.0.1:1023'", false),
            ("metrics_listen = '0.0.0.0:9100'", true),
            ("metrics_listen = '0.0.0.0:80'", false),
            ("saved_list = '/var/lib/proreus/a/b'", true),
            ("saved_list = '/var/lib/proreus'", false),
            ("saved_list = '/var/lib/proreus-old/backends'", false),
            ("saved_list = '/var/lib/proreus/../backends'", false),
            ("saved_list = 'backends'", false),
        ] {
            let config = Config::parse(&format!("seeds = ['a']\n{setting}")).unwrap();
            assert_eq!(check_sandbox_allows(&config).is_ok(), expected, "{setting}");
        }
    }

    #[test]
    fn reports_all_failures_together() {
        let mut failures = Failures::default();
        failures.check("first", Err(anyhow::anyhow!("broken")));
        failures.check("second", Ok(()));
        failures.check("third", Err(anyhow::anyhow!("gone")));
        let error = failures.into_result().unwrap_err().to_string();
        assert_eq!(error, "\n- first: broken\n- third: gone");
        assert!(Failures::default().into_result().is_ok());
    }

    #[test]
    fn splits_the_rbac_manifests() {
        let [role, binding] = rbac_manifests().unwrap();
        assert!(role.1.contains("\nkind: Role\n"));
        assert!(binding.1.contains("\nkind: RoleBinding\n"));
        assert!(!binding.1.contains("\n---\n"));
    }

    #[test]
    fn runs_the_binary_where_it_is() {
        let text = unit(Path::new("/opt/bin/proreus")).unwrap();
        assert!(text.contains("\nExecStart=/opt/bin/proreus\n"), "{text}");
        assert!(unit(Path::new("/opt/my tools/proreus")).is_err());
    }
}
