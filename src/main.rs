use std::future;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use proreus::config::Config;
use proreus::credentials::Loader;
use proreus::pool::{Policy, Pool};
use proreus::{discovery, health, install, kube_proxy, logging, metrics, proxy, takeover};
use tokio::net::TcpListener;
use tokio::signal::unix::{self, SignalKind};
use tracing::{Level, info};

const USAGE: &str = "\
usage: proreus [CONFIG_FILE]                run the proxy
       proreus install [--seed ADDRESS]...  install it as a service and take over this node
       proreus uninstall                    restore this node and remove the service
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
        ["install", options @ ..] => runtime.block_on(install::install(&parse_seeds(options)?)),
        ["uninstall"] => runtime.block_on(install::uninstall()),
        ["enable", "kube-proxy"] => runtime.block_on(kube_proxy::enable()),
        ["disable", "kube-proxy"] => runtime.block_on(kube_proxy::disable()),
        [] => runtime.block_on(run(install::CONFIG)),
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
    takeover::check(config.listen);

    let pool = Arc::new(Pool::new(Policy {
        failure_threshold: config.health.failure_threshold,
        success_threshold: config.health.success_threshold,
        not_ready_grace: config.connection.not_ready_grace(),
        removed_grace: config.connection.removed_grace(),
    }));
    let (mut loader, credentials) = Loader::new(config.kubeconfig);
    loader.reload().await;
    let discovery = discovery::run(
        pool.clone(),
        config.seeds,
        config.saved_list,
        credentials.clone(),
        config.listen,
    );

    let metrics = async {
        match config.metrics_listen {
            Some(listen) => metrics::run(listen, pool.clone()).await,
            None => future::pending().await,
        }
    };

    let mut terminate = unix::signal(SignalKind::terminate())?;
    let mut interrupt = unix::signal(SignalKind::interrupt())?;
    tokio::select! {
        () = loader.run() => {}
        () = discovery => {}
        () = health::run(pool.clone(), config.health, credentials) => {}
        () = metrics => {}
        () = proxy::serve(listener, pool.clone(), config.connection) => {}
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
    info!("stopped");
    Ok(())
}
