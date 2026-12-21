//! Access to the API with the credentials in this node's kubeconfigs.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use k8s_openapi::api::authentication::v1::SelfSubjectReview;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::api::PostParams;
use kube::config::{AuthInfo, KubeConfigOptions, Kubeconfig};
use kube::{Api, Client, Config};

use crate::component::Component;
use crate::health::SERVER_NAME;
use crate::kubeconfig::{self, Endpoint};

/// Only exists on CP nodes.
pub const ADMIN_KUBECONFIG: &str = "/etc/kubernetes/admin.conf";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// How node clients reach proreus.
pub fn local_endpoint(listen: SocketAddr) -> Endpoint {
    Endpoint {
        server: format!("https://{listen}"),
        tls_server_name: Some(SERVER_NAME.into()),
    }
}

/// Uses the identity in `path`, but connects to `endpoint`.
pub async fn client(path: &Path, endpoint: &Endpoint) -> Result<Client> {
    Ok(Client::try_from(config(path, endpoint).await?)?)
}

async fn config(path: &Path, endpoint: &Endpoint) -> Result<Config> {
    let options = KubeConfigOptions::default();
    let mut config = Config::from_custom_kubeconfig(Kubeconfig::read_from(path)?, &options).await?;
    config.cluster_url = endpoint.server.parse()?;
    config.tls_server_name = endpoint.tls_server_name.clone();
    config.proxy_url = None;
    config.connect_timeout = Some(REQUEST_TIMEOUT);
    config.read_timeout = Some(REQUEST_TIMEOUT);
    Ok(config)
}

/// Asks the API server who it thinks we are, which proves that the address,
/// the server certificate and the client certificate all work.
pub async fn user_name(path: &Path, endpoint: &Endpoint) -> Result<String> {
    let client = client(path, endpoint).await?;
    let review = Api::<SelfSubjectReview>::all(client)
        .create(&PostParams::default(), &SelfSubjectReview::default())
        .await?;
    let user = review.status.and_then(|status| status.user_info);
    user.and_then(|user| user.username)
        .context("the API server did not recognize the client certificate")
}

/// The address in `cluster-info`, which kubeadm only lets anonymous users read.
pub async fn cluster_endpoint(local: &Endpoint) -> Result<Endpoint> {
    let mut config = config(&Component::Kubelet.kubeconfig(), local).await?;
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
