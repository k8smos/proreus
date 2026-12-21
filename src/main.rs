use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use proreus::config::Config;
use proreus::credentials::Loader;
use proreus::pool::{Policy, Pool};
use proreus::{discovery, health, proxy};
use tokio::net::TcpListener;
use tokio::signal::unix::{self, SignalKind};
use tracing::{Level, info};

const DEFAULT_CONFIG: &str = "/etc/proreus/config.toml";

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let path = args.next().map_or(DEFAULT_CONFIG.into(), PathBuf::from);
    if args.next().is_some() {
        bail!("usage: proreus [CONFIG_FILE]");
    }
    let config = Config::load(&path)?;
    let level: Level = config.log_level.parse().context("invalid `log_level`")?;
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(false)
        .init();

    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("installed only once");

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run(config))
}

async fn run(config: Config) -> Result<()> {
    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("cannot listen on {}", config.listen))?;
    info!(listen = %config.listen, "started");

    let pool = Arc::new(Pool::new(Policy {
        failure_threshold: config.health.failure_threshold,
        success_threshold: config.health.success_threshold,
        grace: config.connection.grace(),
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

    let mut terminate = unix::signal(SignalKind::terminate())?;
    let mut interrupt = unix::signal(SignalKind::interrupt())?;
    tokio::select! {
        () = loader.run() => {}
        () = discovery => {}
        () = health::run(pool.clone(), config.health, credentials) => {}
        () = proxy::serve(listener, pool, config.connection) => {}
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
    info!("stopped");
    Ok(())
}
