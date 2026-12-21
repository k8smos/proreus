use std::{path::PathBuf, sync::Arc};

use anyhow::{Context, Result, bail};
use proreus::{
    config::Config,
    health,
    pool::{Policy, Pool},
    proxy, seeds,
};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};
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
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::select! {
        () = seeds::run(pool.clone(), config.seeds) => {}
        () = health::run(pool.clone(), config.health, config.ca_file) => {}
        () = proxy::serve(listener, pool, config.connection) => {}
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
    info!("stopped");
    Ok(())
}
