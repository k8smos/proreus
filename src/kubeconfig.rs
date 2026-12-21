//! Reads and changes where a kubeconfig points, without touching anything else.

use std::net::SocketAddr;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use kube::config::Kubeconfig;
use serde::Deserialize;

/// Where a kubeconfig points.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Endpoint {
    pub server: String,
    pub tls_server_name: Option<String>,
}

impl Endpoint {
    /// The server as `host:port`.
    pub fn host_and_port(&self) -> Result<String> {
        let rest = self
            .server
            .strip_prefix("https://")
            .with_context(|| format!("{} is not an https:// address", self.server))?
            .trim_end_matches('/');
        ensure!(!rest.contains('/'), "{} contains a path", self.server);
        let has_port = rest
            .rsplit_once(':')
            .is_some_and(|(_, port)| port.parse::<u16>().is_ok());
        Ok(if has_port {
            rest.into()
        } else {
            format!("{rest}:443")
        })
    }

    /// Whether this is proreus's own address, with or without a `tls-server-name`.
    pub fn uses(&self, listen: SocketAddr) -> bool {
        self.host_and_port()
            .is_ok_and(|address| address == listen.to_string())
    }

    pub fn to_toml(&self) -> String {
        let mut text = format!("server = {:?}\n", self.server);
        if let Some(name) = &self.tls_server_name {
            text += &format!("tls_server_name = {name:?}\n");
        }
        text
    }
}

pub fn read(path: &Path) -> Result<Endpoint> {
    let text = std::fs::read_to_string(path);
    text.map_err(Into::into)
        .and_then(|text| endpoint(&text))
        .with_context(|| format!("reading {}", path.display()))
}

/// Replaces the file atomically, keeping its owner and permissions.
pub fn write(path: &Path, endpoint: &Endpoint) -> Result<()> {
    let update = || {
        let path = path.canonicalize()?;
        let text = with_endpoint(&std::fs::read_to_string(&path)?, endpoint)?;
        let temporary = path.with_extension("proreus-tmp");
        // The file may hold a key: `copy` creates the new one with the same permissions.
        std::fs::copy(&path, &temporary)?;
        let metadata = std::fs::metadata(&path)?;
        let (user, group) = owner(&metadata);
        std::os::unix::fs::chown(&temporary, Some(user), Some(group))?;
        std::fs::write(&temporary, text)?;
        std::fs::File::open(&temporary)?.sync_all()?;
        std::fs::rename(&temporary, &path)?;
        anyhow::Ok(())
    };
    update().with_context(|| format!("changing {}", path.display()))
}

fn owner(metadata: &std::fs::Metadata) -> (u32, u32) {
    use std::os::unix::fs::MetadataExt;

    (metadata.uid(), metadata.gid())
}

pub fn endpoint(text: &str) -> Result<Endpoint> {
    let kubeconfig = Kubeconfig::from_yaml(text)?;
    let [cluster] = kubeconfig.clusters.as_slice() else {
        bail!("expected exactly one cluster");
    };
    let cluster = cluster.cluster.as_ref().context("the cluster is empty")?;
    Ok(Endpoint {
        server: cluster.server.clone().context("it has no server")?,
        tls_server_name: cluster.tls_server_name.clone(),
    })
}

/// Edits the lines instead of writing the parsed file, which could lose
/// fields that the parser does not know.
pub fn with_endpoint(text: &str, new: &Endpoint) -> Result<String> {
    let mut result = String::new();
    for line in text.lines() {
        let field = line.trim_start();
        if field.starts_with("tls-server-name:") {
            continue;
        }
        if field.starts_with("server:") {
            let indent = &line[..line.len() - field.len()];
            result += &format!("{indent}server: {}\n", new.server);
            if let Some(name) = &new.tls_server_name {
                result += &format!("{indent}tls-server-name: {name}\n");
            }
        } else {
            result += line;
            result.push('\n');
        }
    }
    if !text.ends_with('\n') {
        result.pop();
    }
    ensure!(
        endpoint(&result).is_ok_and(|endpoint| endpoint == *new),
        "its layout is not supported"
    );
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KUBELET_CONF: &str = "apiVersion: v1
clusters:
- cluster:
    certificate-authority-data: c2VydmVyOg==
    server: https://api.example.com:6443
  name: test
contexts:
- context:
    cluster: test
    user: node
  name: node@test
current-context: node@test
kind: Config
users:
- name: node
  user:
    client-certificate: /var/lib/kubelet/pki/kubelet-client-current.pem
    client-key: /var/lib/kubelet/pki/kubelet-client-current.pem
";

    fn local() -> Endpoint {
        Endpoint {
            server: "https://127.0.0.1:6543".into(),
            tls_server_name: Some("kubernetes".into()),
        }
    }

    #[test]
    fn changes_only_the_endpoint_and_back() {
        let original = endpoint(KUBELET_CONF).unwrap();
        let changed = with_endpoint(KUBELET_CONF, &local()).unwrap();
        assert_eq!(endpoint(&changed).unwrap(), local());
        assert_eq!(changed.lines().count(), KUBELET_CONF.lines().count() + 1);
        assert_eq!(with_endpoint(&changed, &local()).unwrap(), changed);
        assert_eq!(with_endpoint(&changed, &original).unwrap(), KUBELET_CONF);

        let no_newline = KUBELET_CONF.trim_end();
        let changed = with_endpoint(no_newline, &local()).unwrap();
        assert_eq!(with_endpoint(&changed, &original).unwrap(), no_newline);
    }

    #[test]
    fn refuses_unknown_layouts() {
        let two_clusters = KUBELET_CONF.replace(
            "contexts:",
            "- cluster:\n    server: https://other:6443\n  name: other\ncontexts:",
        );
        let inline = "clusters: [{name: a, cluster: {server: 'https://a:6443'}}]";
        for text in [two_clusters.as_str(), inline, ""] {
            assert!(with_endpoint(text, &local()).is_err(), "{text}");
        }
    }

    #[test]
    fn keeps_the_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kubelet.conf");
        std::fs::write(&path, KUBELET_CONF).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o600)).unwrap();
        write(&path, &local()).unwrap();
        assert_eq!(read(&path).unwrap(), local());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn finds_the_host_and_port() {
        for (server, expected) in [
            ("https://api.example.com:6443", Some("api.example.com:6443")),
            ("https://10.0.0.1:6443/", Some("10.0.0.1:6443")),
            ("https://api.example.com", Some("api.example.com:443")),
            ("https://[fd00::1]:6443", Some("[fd00::1]:6443")),
            ("https://[fd00::1]", Some("[fd00::1]:443")),
            ("http://10.0.0.1", None),
            ("https://proxy/cluster", None),
        ] {
            let endpoint = Endpoint {
                server: server.into(),
                tls_server_name: None,
            };
            assert_eq!(endpoint.host_and_port().ok().as_deref(), expected);
        }
    }

    #[test]
    fn survives_toml() {
        for endpoint in [endpoint(KUBELET_CONF).unwrap(), local()] {
            assert_eq!(
                toml::from_str::<Endpoint>(&endpoint.to_toml()).unwrap(),
                endpoint
            );
        }
    }
}
