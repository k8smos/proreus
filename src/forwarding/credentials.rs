//! Loads the kubeconfig that proreus uses as its identity, and follows changes to it.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use kube::Config;
use kube::config::{KubeConfigOptions, Kubeconfig};
use tokio::sync::watch;
use tokio::time;
use tracing::{info, warn};

const RELOAD: Duration = Duration::from_secs(10);

/// `None` until the kubeconfig exists, which is normal before the node has joined.
pub type Credentials = watch::Receiver<Option<Config>>;

/// Keeps the [`Credentials`] in step with the kubeconfig.
pub struct Loader {
    path: PathBuf,
    /// The kubeconfig and the files it refers to, to notice changes.
    contents: Vec<Vec<u8>>,
    last_error: String,
    sender: watch::Sender<Option<Config>>,
}

impl Loader {
    pub fn new(path: PathBuf) -> (Self, Credentials) {
        let (sender, receiver) = watch::channel(None);
        let loader = Self {
            path,
            contents: Vec::new(),
            last_error: String::new(),
            sender,
        };
        (loader, receiver)
    }

    /// Reloads periodically, forever.
    pub async fn run(mut self) {
        loop {
            time::sleep(RELOAD).await;
            self.reload().await;
        }
    }

    /// Publishes the credentials if they changed. Errors keep the previous ones.
    pub async fn reload(&mut self) {
        match self.load().await {
            Ok(Some(config)) => {
                info!(kubeconfig = %self.path.display(), "loaded credentials");
                self.last_error.clear();
                self.sender.send_replace(Some(config));
            }
            Ok(None) => {}
            Err(error) => {
                let error = format!("{error:#}");
                if error != self.last_error {
                    warn!(kubeconfig = %self.path.display(), "credentials are not usable yet: {error}");
                    self.last_error = error;
                }
            }
        }
    }

    async fn load(&mut self) -> Result<Option<Config>> {
        let mut contents = vec![std::fs::read(&self.path)?];
        let kubeconfig = Kubeconfig::read_from(&self.path)?;
        for path in referenced_files(&kubeconfig) {
            contents.push(std::fs::read(path).with_context(|| format!("reading {path}"))?);
        }
        if contents == self.contents {
            return Ok(None);
        }
        let config =
            Config::from_custom_kubeconfig(kubeconfig, &KubeConfigOptions::default()).await?;
        self.contents = contents;
        Ok(Some(config))
    }
}

fn referenced_files(kubeconfig: &Kubeconfig) -> impl Iterator<Item = &String> {
    let clusters = kubeconfig.clusters.iter().flat_map(|c| &c.cluster);
    let users = kubeconfig.auth_infos.iter().flat_map(|u| &u.auth_info);
    clusters
        .flat_map(|c| &c.certificate_authority)
        .chain(users.flat_map(|u| u.client_certificate.iter().chain(&u.client_key)))
}
