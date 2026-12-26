//! Records the original address of each node client, for the restore.

use std::fs::{self, DirBuilder, Permissions};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::takeover::files;
use crate::takeover::kubeconfig::Address;
use crate::takeover::node_client::NodeClient;

/// Holds one file per node client. Never put it where the service can write: the
/// commands run as root outside the sandbox, and would follow its symbolic links.
const DIRECTORY: &str = "/etc/proreus/original";
/// Where version 0.1.0-rc.1 kept them. The service can write there, so they are not used.
const UNTRUSTED: &str = "/var/lib/proreus/original";
const ONLY_OWNER: u32 = 0o700;

pub fn save(node_client: NodeClient, address: &Address) -> Result<()> {
    create_directory().with_context(|| format!("creating {DIRECTORY}"))?;
    files::create(&path(DIRECTORY, node_client), &address.to_toml())
}

fn create_directory() -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let mut builder = DirBuilder::new();
    builder.recursive(true).mode(ONLY_OWNER).create(DIRECTORY)?;
    // It may have existed before.
    fs::set_permissions(DIRECTORY, Permissions::from_mode(ONLY_OWNER))?;
    Ok(())
}

pub fn load(node_client: NodeClient) -> Result<Option<Address>> {
    let path = path(DIRECTORY, node_client);
    let Some(text) = files::read_if_exists(&path)? else {
        let untrusted = self::path(UNTRUSTED, node_client);
        if untrusted.symlink_metadata().is_ok() {
            eprintln!(
                "Warning: {} is ignored, because the service could have changed it.",
                untrusted.display()
            );
        }
        return Ok(None);
    };
    let address = toml::from_str(&text).with_context(|| format!("in {}", path.display()))?;
    Ok(Some(address))
}

pub fn remove(node_client: NodeClient) -> Result<()> {
    files::remove_file(&path(DIRECTORY, node_client))?;
    // Only succeeds for the last one.
    let _ = fs::remove_dir(DIRECTORY);
    Ok(())
}

pub fn remove_all() -> Result<()> {
    files::remove_dir(Path::new(DIRECTORY))
}

fn path(directory: &str, node_client: NodeClient) -> PathBuf {
    Path::new(directory)
        .join(node_client.file_name())
        .with_extension("toml")
}
