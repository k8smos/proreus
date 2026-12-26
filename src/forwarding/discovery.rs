//! Keeps the backend list up to date.
//!
//! The `default/kubernetes` EndpointSlice is the source of truth. Until it can
//! be read, the seeds and the saved list are used instead. After that, the seeds
//! are only tried again while no known backend is healthy.

use std::future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result};
use k8s_openapi::api::discovery::v1::EndpointSlice;
use kube::runtime::watcher;
use kube::{Api, Client, Config};
use tokio::sync::Notify;
use tracing::{info, warn};

use crate::forwarding::backends::Backends;
use crate::forwarding::credentials::Credentials;
use crate::forwarding::saved_list::SavedList;
use crate::forwarding::seeds;
use crate::local_endpoint::SERVER_NAME;

const DEFAULT_PORT: u16 = 6443;

/// The watch goes through `local_endpoint`, proreus's own listener, so that it
/// fails over like any other node client.
pub async fn run(
    backends: Arc<Backends>,
    seeds: Vec<String>,
    saved_list: PathBuf,
    credentials: Credentials,
    local_endpoint: SocketAddr,
) {
    let saved = SavedList::load(saved_list);
    let known = saved.addrs().to_vec();
    let listed = Notify::new();
    let use_seeds = async {
        tokio::select! {
            // First, so that the seeds never replace a list that was just received.
            biased;
            () = listed.notified() => {}
            () = seeds::run(&backends, &seeds, &known) => {}
        }
        seeds::retry(&backends, &seeds).await;
    };
    tokio::select! {
        () = use_seeds => {}
        () = follow(&backends, saved, credentials, local_endpoint, &listed) => {}
    }
}

/// Watches the EndpointSlice, starting over whenever the credentials change.
async fn follow(
    backends: &Backends,
    mut saved: SavedList,
    mut credentials: Credentials,
    local_endpoint: SocketAddr,
    listed: &Notify,
) {
    loop {
        let config = credentials.borrow_and_update().clone();
        let watch = async {
            if let Some(config) = config
                && let Err(error) =
                    watch(backends, &mut saved, config, local_endpoint, listed).await
            {
                warn!("cannot watch the API servers: {error:#}");
            }
            future::pending::<()>().await;
        };
        tokio::select! {
            () = watch => {}
            changed = credentials.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

/// Applies every version of the EndpointSlice to the backends.
///
/// The RBAC rule covers this one object only, so requests must select it by
/// name, which `watch_object` does.
async fn watch(
    backends: &Backends,
    saved: &mut SavedList,
    mut config: Config,
    local_endpoint: SocketAddr,
    listed: &Notify,
) -> Result<()> {
    use futures::StreamExt;
    use kube::runtime::WatchStreamExt;

    // The kubeconfig's own server may be proreus or a load balancer; never use it.
    config.cluster_url = format!("https://{local_endpoint}").parse()?;
    config.tls_server_name = Some(SERVER_NAME.into());
    config.proxy_url = None;
    let client = Client::try_from(config).context("creating the client")?;

    let api = Api::<EndpointSlice>::namespaced(client, "default");
    let mut events = pin!(watcher::watch_object(api, "kubernetes").default_backoff());
    while let Some(event) = events.next().await {
        match event {
            Ok(Some(slice)) => {
                let addrs = addresses(&slice);
                if addrs.is_empty() {
                    warn!("the API server list is empty; keeping the current one");
                    continue;
                }
                info!(?addrs, "received the API server list");
                backends.update(&addrs, Instant::now());
                backends.set_list_received(SystemTime::now());
                saved.store(&addrs);
                listed.notify_one();
            }
            Ok(None) => warn!("the API server list does not exist; keeping the current one"),
            Err(error) => warn!("watching the API servers failed, retrying: {error}"),
        }
    }
    Ok(())
}

fn addresses(slice: &EndpointSlice) -> Vec<SocketAddr> {
    let ports = slice.ports.iter().flatten();
    let port = ports
        .filter(|p| p.name.as_deref() == Some("https"))
        .find_map(|p| p.port.and_then(|port| u16::try_from(port).ok()))
        .unwrap_or(DEFAULT_PORT);
    slice
        .endpoints
        .iter()
        .flatten()
        .filter(|e| e.conditions.as_ref().and_then(|c| c.ready) != Some(false))
        .flat_map(|e| &e.addresses)
        .filter_map(|address| address.parse::<IpAddr>().ok())
        .filter(|ip| !ip.is_loopback())
        .map(|ip| (ip, port).into())
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reads_ready_addresses() {
        let slice = serde_json::from_value(json!({
            "addressType": "IPv4",
            "endpoints": [
                {"addresses": ["10.0.0.1"], "conditions": {"ready": true}},
                {"addresses": ["10.0.0.2"]},
                {"addresses": ["10.0.0.3"], "conditions": {"ready": false}},
                {"addresses": ["127.0.0.1"]},
            ],
            "ports": [{"name": "https", "port": 7443}],
        }))
        .unwrap();
        let expected = ["10.0.0.1:7443", "10.0.0.2:7443"].map(|a| a.parse().unwrap());
        assert_eq!(addresses(&slice), expected);
    }
}
