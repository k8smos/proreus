//! `proreus install` and `proreus uninstall`: change this node, and nothing else
//! except for the permissions in `deploy/rbac.yaml`.

use std::fs;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use http::Request;
use k8s_openapi::api::authentication::v1::SelfSubjectReview;
use k8s_openapi::api::core::v1::{ConfigMap, Node};
use k8s_openapi::api::discovery::v1::EndpointSlice;
use kube::api::{ListParams, PostParams};
use kube::config::{AuthInfo, KubeConfigOptions, Kubeconfig};
use kube::{Api, Client};
use tokio::{net, time};

use crate::component::{self, Component};
use crate::config::Config;
use crate::health::SERVER_NAME;
use crate::kubeconfig::{self, Endpoint};

pub const CONFIG: &str = "/etc/proreus/config.toml";
const UNIT: &str = "/etc/systemd/system/proreus.service";
const UNIT_TEXT: &str = include_str!("../deploy/proreus.service");
const RBAC: &str = include_str!("../deploy/rbac.yaml");
const ADMIN_KUBECONFIG: &str = "/etc/kubernetes/admin.conf";
const UNIT_BINARY: &str = "/usr/local/bin/proreus";
const STATE: &str = "/var/lib/proreus";
/// Holds one file per component: where its kubeconfig pointed before the takeover.
const ORIGINALS: &str = "/var/lib/proreus/original";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const START_LIMIT: Duration = Duration::from_secs(30);
const READY_LIMIT: Duration = Duration::from_secs(120);

/// Installs the service and takes over this node's components.
///
/// Running it again continues an interrupted installation, or restarts the
/// service with this binary. If a step fails, everything that this run changed
/// is restored.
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
    let kubelet = Component::Kubelet.kubeconfig();
    ensure!(
        kubelet.exists(),
        "{} does not exist: join the cluster first",
        kubelet.display()
    );

    if !Path::new(CONFIG).exists() {
        let text = new_config(seeds, &kubeconfig::read(&kubelet)?)?;
        create(Path::new(CONFIG), &text)?;
        undo.config = true;
    } else if !seeds.is_empty() {
        bail!("{CONFIG} already exists: change the seeds there");
    }
    let config = Config::load(Path::new(CONFIG))?;
    ensure!(
        config.listen.is_ipv4(),
        "the installer only supports an IPv4 `listen` address"
    );
    let local = local_endpoint(config.listen);

    println!("Starting the service ...");
    let running = component::systemctl(&["is-active", "--quiet", "proreus"]).is_ok();
    if !running {
        net::TcpListener::bind(config.listen)
            .await
            .with_context(|| format!("{} is not free", config.listen))?;
    }
    let binary = std::env::current_exe()?;
    undo.service = !Path::new(UNIT).exists();
    create(Path::new(UNIT), &unit(&binary)?)?;
    component::systemctl(&["daemon-reload"])?;
    component::systemctl(&["enable", "--quiet", "proreus"])?;
    component::systemctl(&["restart", "proreus"])?;
    wait_for_api(&kubelet, &local).await?;
    ensure_permission(&kubelet, &local).await?;

    let components = Component::on_this_node();
    for component in &components {
        ensure!(
            component.is_running(),
            "{} is not running",
            component.process()
        );
        user_name(&component.kubeconfig(), &local)
            .await
            .with_context(|| {
                format!("{} cannot use the API through proreus", component.process())
            })?;
    }

    for component in components {
        let path = component.kubeconfig();
        let original = kubeconfig::read(&path)?;
        if original == local {
            // An interrupted run may have changed the file without a restart.
            if !component.is_connected(config.listen)? {
                component.restart(&[config.listen]).await?;
            }
            println!("{} already uses proreus.", component.process());
            continue;
        }
        println!("Taking over {} ...", component.process());
        create(&original_path(component), &original.to_toml())?;
        undo.components.push((component, original));
        kubeconfig::write(&path, &local)?;
        component.restart(&[config.listen]).await?;
        if component == Component::Kubelet {
            wait_until_ready(&path).await?;
        }
    }
    Ok(())
}

/// What one run of `install` changed.
#[derive(Default)]
struct Undo {
    config: bool,
    service: bool,
    components: Vec<(Component, Endpoint)>,
}

impl Undo {
    /// Restores as much as possible, and reports what did not work.
    async fn run(self) -> Result<()> {
        // All files first: a component that keeps crashing then recovers on its own.
        for (component, original) in &self.components {
            kubeconfig::write(&component.kubeconfig(), original)?;
        }
        let mut failed = Vec::new();
        for (component, original) in self.components.iter().rev() {
            if let Err(error) = restore(*component, original).await {
                eprintln!("{} did not recover yet: {error:#}", component.process());
                failed.push(component.process());
            }
        }
        if self.service {
            remove_service()?;
            remove_dir(Path::new(STATE))?;
        } else {
            for (component, _) in &self.components {
                fs::remove_file(original_path(*component))?;
            }
        }
        if self.config {
            fs::remove_file(CONFIG)?;
        }
        ensure!(failed.is_empty(), "check {}", failed.join(" and "));
        Ok(())
    }
}

/// Restores this node's components and removes the service.
///
/// The configuration file and the binary stay.
pub async fn uninstall() -> Result<()> {
    let config = Config::load(Path::new(CONFIG))?;
    let local = local_endpoint(config.listen);

    let mut originals = Vec::new();
    for component in Component::on_this_node() {
        let path = component.kubeconfig();
        let current = kubeconfig::read(&path)?;
        let original = if current == local {
            original(component, &local).await?
        } else if component.is_connected(config.listen)? {
            // An interrupted run may have changed the file without a restart.
            current
        } else {
            continue;
        };
        ensure!(
            original != local,
            "the original address of {} is unknown",
            component.process()
        );
        user_name(&path, &original).await.with_context(|| {
            format!(
                "{} cannot use its original address {}; nothing was changed",
                component.process(),
                original.server
            )
        })?;
        originals.push((component, original));
    }

    for (component, original) in &originals {
        println!(
            "Restoring {} to {} ...",
            component.process(),
            original.server
        );
        restore(*component, original).await.context(
            "proreus is still running, so nothing is cut off: run `proreus uninstall` again",
        )?;
    }
    println!("Removing the service ...");
    remove_service()?;
    remove_dir(Path::new(STATE))?;
    println!("Done. {CONFIG}, the binary and the cluster permissions were kept.");
    Ok(())
}

async fn restore(component: Component, original: &Endpoint) -> Result<()> {
    let path = component.kubeconfig();
    kubeconfig::write(&path, original)?;
    let servers: Vec<SocketAddr> = net::lookup_host(original.host_and_port()?).await?.collect();
    component.restart(&servers).await?;
    if component == Component::Kubelet {
        wait_until_ready(&path).await?;
    }
    Ok(())
}

fn remove_service() -> Result<()> {
    component::systemctl(&["disable", "--quiet", "--now", "proreus"])?;
    fs::remove_file(UNIT).with_context(|| format!("removing {UNIT}"))?;
    component::systemctl(&["daemon-reload"])
}

fn remove_dir(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            Err(error).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn local_endpoint(listen: SocketAddr) -> Endpoint {
    Endpoint {
        server: format!("https://{listen}"),
        tls_server_name: Some(SERVER_NAME.into()),
    }
}

fn original_path(component: Component) -> PathBuf {
    Path::new(ORIGINALS)
        .join(component.file_name())
        .with_extension("toml")
}

/// Where the component pointed before the takeover. A node that joined through
/// proreus has no record of that, and gets the cluster endpoint.
async fn original(component: Component, local: &Endpoint) -> Result<Endpoint> {
    let path = original_path(component);
    match fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("in {}", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => cluster_endpoint(local).await,
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// The address in `cluster-info`, which kubeadm only lets anonymous users read.
async fn cluster_endpoint(local: &Endpoint) -> Result<Endpoint> {
    let mut config = client_config(&Component::Kubelet.kubeconfig(), local).await?;
    config.auth_info = AuthInfo::default();
    let api = Api::<ConfigMap>::namespaced(Client::try_from(config)?, "kube-public");
    let cluster_info = api
        .get("cluster-info")
        .await
        .context("reading cluster-info")?;
    let data = cluster_info.data.unwrap_or_default();
    let text = data.get("kubeconfig").context("cluster-info is empty")?;
    kubeconfig::endpoint(text).context("in cluster-info")
}

/// Uses the seeds, or else the address that kubelet uses now.
fn new_config(seeds: &[String], kubelet: &Endpoint) -> Result<String> {
    let seeds = if seeds.is_empty() {
        vec![kubelet.host_and_port()?]
    } else {
        seeds.to_vec()
    };
    let text = format!("seeds = {seeds:?}\n");
    let config = Config::parse(&text)?;
    ensure!(
        *kubelet != local_endpoint(config.listen) || seeds != [config.listen.to_string()],
        "kubelet already uses the local endpoint: name the API servers with --seed"
    );
    Ok(text)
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

/// Uses the identity in `path`, but connects to `endpoint`.
async fn client_config(path: &Path, endpoint: &Endpoint) -> Result<kube::Config> {
    let options = KubeConfigOptions::default();
    let mut config =
        kube::Config::from_custom_kubeconfig(Kubeconfig::read_from(path)?, &options).await?;
    config.cluster_url = endpoint.server.parse()?;
    config.tls_server_name = endpoint.tls_server_name.clone();
    config.proxy_url = None;
    config.connect_timeout = Some(REQUEST_TIMEOUT);
    config.read_timeout = Some(REQUEST_TIMEOUT);
    Ok(config)
}

/// Asks the API server who it thinks we are, which proves that the address,
/// the server certificate and the client certificate all work.
async fn user_name(path: &Path, endpoint: &Endpoint) -> Result<String> {
    let client = Client::try_from(client_config(path, endpoint).await?)?;
    let review = Api::<SelfSubjectReview>::all(client)
        .create(&PostParams::default(), &SelfSubjectReview::default())
        .await?;
    let user = review.status.and_then(|status| status.user_info);
    user.and_then(|user| user.username)
        .context("the API server did not recognize the client certificate")
}

async fn wait_for_api(kubelet: &Path, endpoint: &Endpoint) -> Result<String> {
    let deadline = Instant::now() + START_LIMIT;
    loop {
        let error = match user_name(kubelet, endpoint).await {
            Ok(name) => return Ok(name),
            Err(error) => error,
        };
        if Instant::now() > deadline {
            return Err(error).context(format!("cannot use the API at {}", endpoint.server));
        }
        time::sleep(Duration::from_secs(1)).await;
    }
}

/// Lets all nodes read the API server list, if this one may not yet.
///
/// Only a CP node has the administrator's credentials that this needs, so
/// install proreus there first. Permissions that work already are not changed.
async fn ensure_permission(kubelet: &Path, local: &Endpoint) -> Result<()> {
    let client = Client::try_from(client_config(kubelet, local).await?)?;
    let Err(error) = list_api_servers(&client).await else {
        return Ok(());
    };
    let forbidden = matches!(&error, kube::Error::Api(status) if status.code == 403);
    let admin = Path::new(ADMIN_KUBECONFIG);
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
async fn apply_rbac(admin: &Path, local: &Endpoint) -> Result<()> {
    let client = Client::try_from(client_config(admin, local).await?)?;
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

async fn wait_until_ready(kubelet: &Path) -> Result<()> {
    let endpoint = kubeconfig::read(kubelet)?;
    let user = wait_for_api(kubelet, &endpoint).await?;
    let name = user
        .strip_prefix("system:node:")
        .with_context(|| format!("{user} is not a node"))?;
    let client = Client::try_from(client_config(kubelet, &endpoint).await?)?;
    let api = Api::<Node>::all(client);
    let deadline = Instant::now() + READY_LIMIT;
    while Instant::now() < deadline {
        if api.get(name).await.is_ok_and(|node| is_ready(&node)) {
            return Ok(());
        }
        time::sleep(Duration::from_secs(2)).await;
    }
    bail!("node {name} did not become Ready")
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

    fn endpoint(server: &str) -> Endpoint {
        Endpoint {
            server: server.into(),
            tls_server_name: None,
        }
    }

    #[test]
    fn takes_seeds_from_kubelet_by_default() {
        let kubelet = endpoint("https://api.example.com:6443");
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
        let kubelet = local_endpoint(([127, 0, 0, 1], 6543).into());
        assert!(new_config(&[], &kubelet).is_err());
        assert!(new_config(&["10.0.0.1".into()], &kubelet).is_ok());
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
