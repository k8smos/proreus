//! The last known backend list, kept on disk for restarts.

use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use tracing::warn;

pub struct SavedList {
    path: PathBuf,
    stored: Vec<SocketAddr>,
}

impl SavedList {
    /// Reads the list. A missing or damaged file counts as an empty list.
    pub fn load(path: PathBuf) -> Self {
        let stored = match std::fs::read_to_string(&path) {
            Ok(text) => parse(&text).unwrap_or_else(|error| {
                warn!(file = %path.display(), "ignoring the saved list: {error:#}");
                Vec::new()
            }),
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    warn!(file = %path.display(), "cannot read the saved list: {error}");
                }
                Vec::new()
            }
        };
        Self { path, stored }
    }

    pub fn addrs(&self) -> &[SocketAddr] {
        &self.stored
    }

    /// Replaces the file atomically, if the list changed.
    pub fn store(&mut self, addrs: &[SocketAddr]) {
        let mut addrs = addrs.to_vec();
        addrs.sort();
        if addrs == self.stored {
            return;
        }
        match self.write(&addrs) {
            Ok(()) => self.stored = addrs,
            Err(error) => {
                warn!(file = %self.path.display(), "cannot write the saved list: {error}");
            }
        }
    }

    fn write(&self, addrs: &[SocketAddr]) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text: String = addrs.iter().map(|addr| format!("{addr}\n")).collect();
        let temporary = self.path.with_extension("tmp");
        std::fs::write(&temporary, text)?;
        std::fs::rename(temporary, &self.path)
    }
}

fn parse(text: &str) -> Result<Vec<SocketAddr>> {
    text.lines()
        .map(|line| {
            line.parse()
                .with_context(|| format!("invalid line {line:?}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/backends");
        let addrs = ["10.0.0.1:6443", "[fd00::1]:6443"].map(|a| a.parse().unwrap());

        let mut list = SavedList::load(path.clone());
        assert!(list.addrs().is_empty());
        list.store(&addrs);
        assert_eq!(SavedList::load(path).addrs(), addrs);
    }

    #[test]
    fn ignores_a_damaged_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backends");
        std::fs::write(&path, "10.0.0.1:6443\n10.0.").unwrap();
        assert!(SavedList::load(path).addrs().is_empty());
    }
}
