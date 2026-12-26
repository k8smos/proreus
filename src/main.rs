use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use proreus::config::{CONFIG, Config};
use proreus::forwarding::FixedValues;
use proreus::takeover::kube_proxy;
use proreus::{logging, takeover};
use tokio::net::TcpListener;
use tokio::signal::unix::{self, SignalKind};
use tracing::{Level, info};

const USAGE: &str = "\
usage: proreus [CONFIG_FILE]                run the proxy
       proreus install [--seed ADDRESS]...  install it as a service and take over this node
       proreus uninstall                    restore this node and remove the service
       proreus takeover                     only take over this node, with proreus already running
       proreus restore                      only restore this node, and leave proreus running
       proreus enable kube-proxy            make kube-proxy use proreus, on all nodes
       proreus disable kube-proxy           restore kube-proxy, on all nodes
       proreus --help | --version";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    match args.as_slice() {
        ["--help"] => {
            println!("{USAGE}");
            return Ok(());
        }
        ["--version"] => {
            println!("proreus {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => {}
    }

    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("installed only once");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    match args.as_slice() {
        ["install", options @ ..] => runtime.block_on(takeover::install(&parse_seeds(options)?)),
        ["uninstall"] => runtime.block_on(takeover::uninstall()),
        ["takeover"] => runtime.block_on(takeover::takeover()),
        ["restore"] => runtime.block_on(takeover::restore()),
        ["enable", "kube-proxy"] => runtime.block_on(kube_proxy::enable()),
        ["disable", "kube-proxy"] => runtime.block_on(kube_proxy::disable()),
        [] => runtime.block_on(run(CONFIG)),
        [path] if !path.starts_with('-') => runtime.block_on(run(path)),
        _ => bail!("{USAGE}"),
    }
}

fn parse_seeds(options: &[&str]) -> Result<Vec<String>> {
    let (pairs, []) = options.as_chunks::<2>() else {
        bail!("{USAGE}");
    };
    pairs
        .iter()
        .map(|[name, value]| {
            ensure!(*name == "--seed", "{USAGE}");
            Ok(value.to_string())
        })
        .collect()
}

async fn run(path: &str) -> Result<()> {
    let config = Config::load(Path::new(path))?;
    let level: Level = config.log_level.parse().context("invalid `log_level`")?;
    logging::init(level, config.log_format);

    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("cannot listen on {}", config.listen))?;
    info!(listen = %config.listen, "started");

    let mut terminate = unix::signal(SignalKind::terminate())?;
    let mut interrupt = unix::signal(SignalKind::interrupt())?;
    let fixed = FixedValues::default();
    let kubeconfig_dir = Path::new(takeover::KUBECONFIG_DIR);
    tokio::select! {
        result = proreus::run(listener, config, fixed, kubeconfig_dir, takeover::CHECK_INTERVAL) => result?,
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
    info!("stopped");
    Ok(())
}
