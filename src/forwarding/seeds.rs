//! Turns the configured seeds into backend addresses.

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use tokio::{net, time};
use tracing::warn;

use crate::forwarding::backends::Backends;

const DEFAULT_PORT: u16 = 6443;
const REFRESH: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(1);

/// Resolves the seeds periodically and adds them to the `known` backends.
pub async fn run(backends: &Backends, seeds: &[String], known: &[SocketAddr]) {
    backends.update(known, Instant::now());
    loop {
        let lookups = resolve_all(seeds).await;
        let addrs = combine(known, lookups, &backends.addrs());
        backends.update(&addrs, Instant::now());
        time::sleep(if addrs.is_empty() { RETRY } else { REFRESH }).await;
    }
}

/// Resolves the seeds again while no known backend is healthy, so that a wrong
/// backend list cannot cut off the node for good.
pub async fn retry(backends: &Backends, seeds: &[String]) {
    loop {
        backends.no_healthy_backend().await;
        if backends.any_healthy() {
            continue;
        }
        let addrs = resolve_all(seeds).await.into_iter().flatten().flatten();
        let addrs: Vec<_> = addrs.collect();
        backends.add_unproven(&addrs, Instant::now());
        time::sleep(if addrs.is_empty() { RETRY } else { REFRESH }).await;
    }
}

/// The addresses of each seed, or `None` if its lookup failed.
async fn resolve_all(seeds: &[String]) -> Vec<Option<Vec<SocketAddr>>> {
    let mut lookups = Vec::new();
    for seed in seeds {
        let resolved = resolve(seed).await;
        lookups.push(
            resolved
                .inspect_err(|error| warn!(seed, "cannot use seed: {error:#}"))
                .ok(),
        );
    }
    lookups
}

async fn resolve(seed: &str) -> Result<Vec<SocketAddr>> {
    let addrs: Vec<_> = match seed.parse::<IpAddr>() {
        Ok(ip) => vec![(ip, DEFAULT_PORT).into()],
        Err(_) if has_port(seed) => net::lookup_host(seed)
            .await
            .context("lookup failed")?
            .collect(),
        Err(_) => net::lookup_host((seed, DEFAULT_PORT))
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

/// The backends to use: the `known` ones and what the lookups found.
///
/// A failed lookup, `None`, says nothing about the backends found earlier, so
/// the `current` ones stay.
fn combine(
    known: &[SocketAddr],
    lookups: Vec<Option<Vec<SocketAddr>>>,
    current: &[SocketAddr],
) -> Vec<SocketAddr> {
    let mut addrs = known.to_vec();
    for lookup in lookups {
        addrs.extend(lookup.unwrap_or_else(|| current.to_vec()));
    }
    addrs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_current_backends_only_after_a_failed_lookup() {
        let [known, found, current] =
            ["10.0.0.1:6443", "10.0.0.2:6443", "10.0.0.3:6443"].map(|a| a.parse().unwrap());
        let combine = |lookups| combine(&[known], lookups, &[current]);
        assert_eq!(combine(vec![Some(vec![found])]), [known, found]);
        assert_eq!(
            combine(vec![Some(vec![found]), None]),
            [known, found, current]
        );
    }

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
