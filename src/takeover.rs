//! Checks whether the node clients on this node still go through proreus.

use std::net::SocketAddr;
use std::path::Path;

use anyhow::{Result, ensure};
use tracing::warn;

use crate::component::Component;
use crate::kubeconfig;

/// Logs a warning for each kubeconfig that does not point at `listen`.
///
/// Skips files that do not exist, as on a node that has not joined yet.
pub fn check(listen: SocketAddr) {
    for component in Component::on_this_node() {
        let path = component.kubeconfig();
        if let Err(error) = points_at(&path, listen) {
            warn!(kubeconfig = %path.display(), "{} bypasses proreus: {error:#}", component.process());
        }
    }
}

fn points_at(kubeconfig: &Path, listen: SocketAddr) -> Result<()> {
    let endpoint = kubeconfig::read(kubeconfig)?;
    ensure!(
        endpoint.host_and_port()? == listen.to_string(),
        "it uses {}",
        endpoint.server
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_a_changed_kubeconfig() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kubelet.conf");
        let listen = "127.0.0.1:6543".parse().unwrap();
        for (server, expected) in [
            ("https://127.0.0.1:6543", true),
            ("https://127.0.0.1:6443", false),
            ("https://api.example.com:6443", false),
        ] {
            let text = format!("clusters: [{{name: a, cluster: {{server: '{server}'}}}}]");
            std::fs::write(&path, text).unwrap();
            assert_eq!(points_at(&path, listen).is_ok(), expected, "{server}");
        }
    }
}
