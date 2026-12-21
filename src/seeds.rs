//! Turns the configured seeds into backend addresses.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use tokio::{net::lookup_host, time::sleep};
use tracing::warn;

use crate::pool::Pool;

const DEFAULT_PORT: u16 = 6443;
const REFRESH: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(1);

/// Resolves the seeds periodically and keeps the pool up to date.
pub async fn run(pool: Arc<Pool>, seeds: Vec<String>) {
    loop {
        let mut addrs = Vec::new();
        let mut complete = true;
        for seed in &seeds {
            match resolve(seed).await {
                Ok(resolved) => addrs.extend(resolved),
                Err(error) => {
                    warn!(seed, "cannot use seed: {error:#}");
                    complete = false;
                }
            }
        }
        if !complete {
            // A failed lookup says nothing about the backends found earlier.
            addrs.extend(pool.addrs());
        }
        pool.update(&addrs, Instant::now());
        sleep(if addrs.is_empty() { RETRY } else { REFRESH }).await;
    }
}

async fn resolve(seed: &str) -> Result<Vec<SocketAddr>> {
    let addrs: Vec<_> = match seed.parse::<IpAddr>() {
        Ok(ip) => vec![(ip, DEFAULT_PORT).into()],
        Err(_) if has_port(seed) => lookup_host(seed).await.context("lookup failed")?.collect(),
        Err(_) => lookup_host((seed, DEFAULT_PORT))
            .await
            .context("lookup failed")?
            .collect(),
    };
    ensure!(!addrs.is_empty(), "no addresses found");
    ensure!(
        !addrs.iter().any(|a| a.ip().is_loopback()),
        "it resolves to a loopback address, which could be proreus itself"
    );
    Ok(addrs)
}

fn has_port(seed: &str) -> bool {
    seed.rsplit_once(':')
        .is_some_and(|(_, port)| port.parse::<u16>().is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resolves_addresses() {
        for (seed, expected) in [
            ("10.0.0.1", "10.0.0.1:6443"),
            ("10.0.0.1:7443", "10.0.0.1:7443"),
            ("fd00::1", "[fd00::1]:6443"),
            ("[fd00::1]:7443", "[fd00::1]:7443"),
        ] {
            assert_eq!(resolve(seed).await.unwrap(), [expected.parse().unwrap()]);
        }
    }

    #[tokio::test]
    async fn rejects_loopback() {
        for seed in ["127.0.0.1", "localhost", "localhost:6543", "::1"] {
            let error = resolve(seed).await.unwrap_err();
            assert!(error.to_string().contains("loopback"), "{seed}: {error:#}");
        }
    }
}
