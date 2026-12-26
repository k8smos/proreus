//! `proreus install` and `proreus uninstall`: the service around the takeover, and
//! the permissions in `deploy/rbac.yaml`.

use std::net::SocketAddr;
use std::path::{Component, Path};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use http::Request;
use k8s_openapi::api::discovery::v1::EndpointSlice;
use kube::api::ListParams;
use kube::{Api, Client};
use tokio::{net, time};

use crate::config::{CONFIG, Config};
use crate::takeover::failures::Failures;
use crate::takeover::kubeconfig::{self, Address};
use crate::takeover::node::{START_LIMIT, TakenOver};
use crate::takeover::node_client::{self, NodeClient};
use crate::takeover::policy::ServiceStep;
use crate::takeover::{cluster, files, node, policy};

const UNIT: &str = "/etc/systemd/system/proreus.service";
/// What `systemctl enable` creates for `UNIT_TEXT`.
const ENABLED: &str = "/etc/systemd/system/multi-user.target.wants/proreus.service";
const UNIT_TEXT: &str = include_str!("../../deploy/proreus.service");
const RBAC: &str = include_str!("../../deploy/rbac.yaml");
const UNIT_BINARY: &str = "/usr/local/bin/proreus";
const STATE: &str = "/var/lib/proreus";

/// Lower ports need the capability `CAP_NET_BIND_SERVICE`.
const FIRST_UNPRIVILEGED_PORT: u16 = 1024;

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
    let kubelet = node::joined_kubelet()?;
    if !Path::new(CONFIG).exists() {
        let text = new_config(seeds, &kubeconfig::read(&kubelet)?)?;
        undo.config = true;
        files::create(Path::new(CONFIG), &text)?;
    } else if !seeds.is_empty() {
        bail!("{CONFIG} already exists: change the seeds there");
    }
    let config = Config::load(Path::new(CONFIG))?;
    node::check_listen(&config)?;
    check_sandbox_allows(&config).with_context(|| format!("in {CONFIG}"))?;
    let local = cluster::local_endpoint(config.listen);

    let unit = unit(&std::env::current_exe()?)?;

    println!("Starting the service ...");
    let before = ServiceState::read()?;
    if !before.active {
        net::TcpListener::bind(config.listen)
            .await
            .with_context(|| format!("{} is not free", config.listen))?;
    }
    undo.service = Some(PreviousService {
        file: files::read_if_exists(Path::new(UNIT))?,
        state: before,
        listen: config.listen,
    });
    files::create(Path::new(UNIT), &unit)?;
    node_client::systemctl(&["daemon-reload"])?;
    node_client::systemctl(&["enable", "--quiet", "proreus"])?;
    node_client::systemctl(&["restart", "proreus"])?;
    node::wait_for_api(&kubelet, &local).await?;
    ensure_permission(&kubelet, &local).await?;

    node::take_over_node(config.listen, &mut undo.taken_over).await
}

/// What one run of `install` changed.
#[derive(Default)]
struct Undo {
    config: bool,
    service: Option<PreviousService>,
    taken_over: TakenOver,
}

/// The service before `install` changed it.
struct PreviousService {
    file: Option<String>,
    state: ServiceState,
    listen: SocketAddr,
}

/// What systemd knows about the service.
#[derive(Debug, PartialEq, Eq)]
struct ServiceState {
    /// Also if its file is not the one that `install` writes.
    exists: bool,
    active: bool,
    /// Active, or still trying to start.
    started: bool,
    enabled: bool,
}

impl ServiceState {
    fn read() -> Result<Self> {
        let properties = "--property=LoadState,ActiveState,UnitFileState";
        let output = node_client::run("systemctl", &["show", properties, "proreus"])?;
        Ok(Self::parse(&output))
    }

    fn parse(properties: &str) -> Self {
        let is = |name: &str, values: &[&str]| {
            properties
                .lines()
                .filter_map(|line| line.split_once('='))
                .any(|(key, value)| key == name && values.contains(&value))
        };
        Self {
            exists: !is("LoadState", &["not-found"]),
            active: is("ActiveState", &["active"]),
            started: is("ActiveState", &["active", "activating", "reloading"]),
            enabled: is("UnitFileState", &["enabled", "enabled-runtime"]),
        }
    }
}

impl Undo {
    /// Restores as much as possible, and reports all failures together.
    async fn run(self) -> Result<()> {
        let mut failures = Failures::default();
        self.taken_over.restore_addresses();
        if let Some(service) = &self.service
            && service.state.exists
        {
            service.restore_file(&mut failures);
            // Before the restarts: node clients of an earlier run already depend on it.
            if service.state.started {
                service.restart(&mut failures).await;
            }
            eprintln!("The proreus binary was not restored. If you replaced it, put the");
            eprintln!("previous version back and run `systemctl restart proreus`.");
        }
        self.taken_over.restore(&mut failures).await;

        if let Some(service) = &self.service {
            let dependents = node::dependents(service.listen).await;
            let ServiceState {
                exists, started, ..
            } = service.state;
            match policy::service_step(exists, started, !dependents.is_empty()) {
                ServiceStep::Nothing => {}
                ServiceStep::Keep => {
                    service.keep(&dependents, &mut failures).await;
                    return failures.into_result();
                }
                ServiceStep::Stop => {
                    let stopped = node_client::systemctl(&["stop", "proreus"]);
                    failures.check("the service", stopped);
                }
                ServiceStep::Remove => remove_new_service(&mut failures),
            }
        }
        if self.config {
            failures.check("the configuration", files::remove_file(Path::new(CONFIG)));
        }
        failures.into_result()
    }
}

impl PreviousService {
    /// Puts the previous service file back, and restores whether it starts at boot.
    fn restore_file(&self, failures: &mut Failures) {
        if !self.state.enabled {
            // `systemctl disable` would also remove a service file that is a symbolic link.
            failures.check("the service", files::remove_file(Path::new(ENABLED)));
        }
        let file = match &self.file {
            Some(text) => files::create(Path::new(UNIT), text),
            None => files::remove_file(Path::new(UNIT)),
        };
        failures.check("the service file", file);
        failures.check("the service", node_client::systemctl(&["daemon-reload"]));
        if self.state.enabled {
            let enabled = node_client::systemctl(&["enable", "--quiet", "proreus"]);
            failures.check("the service", enabled);
        }
    }

    /// Restarts the service, and checks that it works.
    async fn restart(&self, failures: &mut Failures) {
        let restarted = node_client::systemctl(&["restart", "proreus"]);
        failures.check("the service", restarted);
        let local = cluster::local_endpoint(self.listen);
        let works = node::wait_for_api(&NodeClient::Kubelet.kubeconfig(), &local).await;
        failures.check("the service", works.map(drop));
    }

    /// Keeps a service that did not run before, also after the next boot.
    async fn keep(&self, dependents: &[String], failures: &mut Failures) {
        let enabled = node_client::systemctl(&["enable", "--quiet", "proreus"]);
        failures.check("the service", enabled);
        if self.state.exists {
            self.restart(failures).await;
        }
        failures.add(format!(
            "the service was kept, because {} still needs it. \
            Once the cause is gone, run `proreus install` again. Or run `proreus uninstall`, \
            after switching back kube-proxy and other programs that use proreus",
            dependents.join(", ")
        ));
    }
}

fn remove_new_service(failures: &mut Failures) {
    let disabled = node_client::systemctl(&["disable", "--quiet", "--now", "proreus"]);
    failures.check("the service", disabled);
    failures.check("the service file", files::remove_file(Path::new(UNIT)));
    failures.check("the service", node_client::systemctl(&["daemon-reload"]));
    failures.check("the state directory", files::remove_dir(Path::new(STATE)));
}

/// Restores this node's node clients and removes the service.
///
/// The configuration file and the binary stay.
pub async fn uninstall() -> Result<()> {
    let config = Config::load(Path::new(CONFIG))?;
    node::restore_node(config.listen).await?;
    println!("Removing the service ...");
    remove_service()?;
    files::remove_dir(Path::new(STATE))?;
    println!("Done. {CONFIG}, the binary and the cluster permissions were kept.");
    Ok(())
}

/// Stops at the first failure, so that `uninstall` can be run again.
fn remove_service() -> Result<()> {
    node_client::systemctl(&["disable", "--quiet", "--now", "proreus"])?;
    files::remove_file(Path::new(UNIT))?;
    node_client::systemctl(&["daemon-reload"])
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
    fn reads_the_state_of_the_service() {
        let state = |load, active, file| {
            let state = ServiceState::parse(&format!(
                "LoadState={load}\nActiveState={active}\nUnitFileState={file}\n"
            ));
            (state.exists, state.active, state.started, state.enabled)
        };
        for (properties, expected) in [
            (("loaded", "active", "enabled"), (true, true, true, true)),
            (("loaded", "active", "static"), (true, true, true, false)),
            (
                ("loaded", "inactive", "enabled"),
                (true, false, false, true),
            ),
            (
                ("loaded", "failed", "disabled"),
                (true, false, false, false),
            ),
            // It keeps crashing.
            (
                ("loaded", "activating", "enabled"),
                (true, false, true, true),
            ),
            (("not-found", "inactive", ""), (false, false, false, false)),
        ] {
            let (load, active, file) = properties;
            assert_eq!(state(load, active, file), expected, "{properties:?}");
        }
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
