use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::logging::LogFormat;

/// Where the service and all commands expect the configuration file.
pub const CONFIG: &str = "/etc/proreus/config.toml";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    /// Metrics are off without it.
    pub metrics_listen: Option<SocketAddr>,
    pub seeds: Vec<String>,
    #[serde(default = "default_kubeconfig")]
    pub kubeconfig: PathBuf,
    #[serde(default = "default_saved_list")]
    pub saved_list: PathBuf,
    #[serde(default = "default_log_level")]
    pub log_level: String,
    #[serde(default)]
    pub log_format: LogFormat,
    #[serde(default)]
    pub health: Health,
    #[serde(default)]
    pub connection: Connection,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Health {
    pub interval_ms: u64,
    pub all_unhealthy_interval_ms: u64,
    pub timeout_ms: u64,
    pub failure_threshold: u32,
    pub success_threshold: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Connection {
    pub dial_timeout_ms: u64,
    pub tcp_user_timeout_ms: u64,
    pub not_ready_grace_ms: u64,
    pub removed_grace_ms: u64,
}

fn default_listen() -> SocketAddr {
    (Ipv4Addr::LOCALHOST, 6543).into()
}

fn default_kubeconfig() -> PathBuf {
    "/etc/kubernetes/kubelet.conf".into()
}

fn default_saved_list() -> PathBuf {
    "/var/lib/proreus/backends".into()
}

fn default_log_level() -> String {
    "info".into()
}

impl Default for Health {
    fn default() -> Self {
        Self {
            interval_ms: 5_000,
            all_unhealthy_interval_ms: 1_000,
            timeout_ms: 3_000,
            failure_threshold: 3,
            success_threshold: 2,
        }
    }
}

impl Default for Connection {
    fn default() -> Self {
        Self {
            dial_timeout_ms: 2_000,
            tcp_user_timeout_ms: 30_000,
            not_ready_grace_ms: 15_000,
            removed_grace_ms: 30_000,
        }
    }
}

impl Connection {
    pub fn dial_timeout(&self) -> Duration {
        Duration::from_millis(self.dial_timeout_ms)
    }

    pub fn tcp_user_timeout(&self) -> Duration {
        Duration::from_millis(self.tcp_user_timeout_ms)
    }

    pub fn not_ready_grace(&self) -> Duration {
        Duration::from_millis(self.not_ready_grace_ms)
    }

    pub fn removed_grace(&self) -> Duration {
        Duration::from_millis(self.removed_grace_ms)
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)?;
        ensure!(!config.seeds.is_empty(), "`seeds` must not be empty");
        ensure!(
            config.listen.ip().is_loopback(),
            "`listen` must be a loopback address"
        );
        ensure!(
            config.metrics_listen != Some(config.listen),
            "`metrics_listen` must differ from `listen`"
        );
        let h = &config.health;
        ensure!(
            h.interval_ms > 0 && h.all_unhealthy_interval_ms > 0 && h.timeout_ms > 0,
            "health check durations must be positive"
        );
        ensure!(
            h.failure_threshold > 0 && h.success_threshold > 0,
            "health check thresholds must be positive"
        );
        ensure!(
            config.connection.dial_timeout_ms > 0,
            "`dial_timeout_ms` must be positive"
        );
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_matches_defaults() {
        let example = Config::parse(include_str!("../config.example.toml")).unwrap();
        let minimal = Config::parse(r#"seeds = ["10.0.0.11", "10.0.0.12", "10.0.0.13"]"#).unwrap();
        assert_eq!(format!("{example:?}"), format!("{minimal:?}"));
    }

    #[test]
    fn rejects_invalid_config() {
        for text in [
            "seeds = []",
            "seeds = ['a']\nlisten = '0.0.0.0:6543'",
            "seeds = ['a']\ntypo = 1",
            "seeds = ['a']\nmetrics_listen = '127.0.0.1:6543'",
            "seeds = ['a']\n[health]\nfailure_threshold = 0",
        ] {
            assert!(Config::parse(text).is_err(), "{text}");
        }
    }
}
