//! Access to the API with the credentials in this node's kubeconfigs.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use http::Request;
use k8s_openapi::api::authentication::v1::SelfSubjectReview;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::api::PostParams;
use kube::config::{AuthInfo, KubeConfigOptions, Kubeconfig};
use kube::{Api, Client, Config};

use crate::local_endpoint::SERVER_NAME;
use crate::takeover::kubeconfig::{self, Address};
use crate::takeover::node_client::NodeClient;

/// Only exists on CP nodes.
pub const ADMIN_KUBECONFIG: &str = "/etc/kubernetes/admin.conf";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// How node clients reach proreus.
pub fn local_endpoint(listen: SocketAddr) -> Address {
    Address {
        server: format!("https://{listen}"),
        tls_server_name: Some(SERVER_NAME.into()),
    }
}

/// Uses the identity in `path`, but connects to `address`.
pub async fn client(path: &Path, address: &Address) -> Result<Client> {
    Ok(Client::try_from(config(path, address).await?)?)
}

async fn config(path: &Path, address: &Address) -> Result<Config> {
    let options = KubeConfigOptions::default();
    let mut config = Config::from_custom_kubeconfig(Kubeconfig::read_from(path)?, &options).await?;
    config.cluster_url = address.server.parse()?;
    config.tls_server_name = address.tls_server_name.clone();
    config.proxy_url = None;
    config.connect_timeout = Some(REQUEST_TIMEOUT);
    config.read_timeout = Some(REQUEST_TIMEOUT);
    Ok(config)
}

/// Asks the API server who it thinks we are, which proves that the address,
/// the server certificate and the client certificate all work.
pub async fn user_name(path: &Path, address: &Address) -> Result<String> {
    let client = client(path, address).await?;
    let review = Api::<SelfSubjectReview>::all(client)
        .create(&PostParams::default(), &SelfSubjectReview::default())
        .await?;
    let user = review.status.and_then(|status| status.user_info);
    user.and_then(|user| user.username)
        .context("the API server did not recognize the client certificate")
}

/// The node that a user name from `user_name` belongs to.
pub fn node_of(user: &str) -> Result<&str> {
    let name = user.strip_prefix("system:node:");
    name.with_context(|| format!("{user} is not a node"))
}

/// The address in `cluster-info`, which kubeadm only lets anonymous users read.
pub async fn cluster_endpoint(local: &Address) -> Result<Address> {
    let mut config = config(&NodeClient::Kubelet.kubeconfig(), local).await?;
    config.auth_info = AuthInfo::default();
    let api = Api::<ConfigMap>::namespaced(Client::try_from(config)?, "kube-public");
    let cluster_info = api
        .get("cluster-info")
        .await
        .context("reading cluster-info")?;
    let data = cluster_info.data.unwrap_or_default();
    let text = data.get("kubeconfig").context("cluster-info is empty")?;
    kubeconfig::parse(text).context("in cluster-info")
}

/// Applies a manifest with a Role and its RoleBinding, which are both called `name`.
/// The API server parses the YAML itself.
pub async fn apply_rbac(
    client: &Client,
    namespace: &str,
    name: &str,
    manifest: &'static str,
) -> Result<()> {
    let (role, binding) = split_rbac(manifest)?;
    for (resource, manifest) in [("roles", role), ("rolebindings", binding)] {
        let path = format!(
            "/apis/rbac.authorization.k8s.io/v1/namespaces/{namespace}/{resource}/{name}?fieldManager=proreus"
        );
        let request = Request::patch(path)
            .header("Content-Type", "application/apply-patch+yaml")
            .body(manifest.into())?;
        client.request_text(request).await?;
    }
    Ok(())
}

fn split_rbac(manifest: &str) -> Result<(&str, &str)> {
    manifest.split_once("\n---\n").context("unexpected layout")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_the_rbac_manifests() {
        for manifest in [
            include_str!("../../deploy/rbac.yaml"),
            include_str!("../../deploy/kube-proxy-rbac.yaml"),
        ] {
            let (role, binding) = split_rbac(manifest).unwrap();
            assert!(role.contains("\nkind: Role\n"));
            assert!(binding.contains("\nkind: RoleBinding\n"));
            assert!(!binding.contains("\n---\n"));
        }
    }
}
