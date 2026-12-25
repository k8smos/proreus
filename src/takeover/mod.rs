//! Makes node clients go through the local endpoint, and restores their original address.

mod check;
mod cluster;
mod install;
pub mod kube_proxy;
mod kubeconfig;
mod node_client;
mod policy;

pub use check::{CHECK_INTERVAL, Checker, render_metrics};
pub use install::{install, uninstall};
pub use node_client::KUBECONFIG_DIR;
