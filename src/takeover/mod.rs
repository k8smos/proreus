//! Makes node clients go through the local endpoint, and restores their original address.

mod check;
mod cluster;
mod install;
pub mod kube_proxy;
mod kubeconfig;
mod node_client;
mod policy;

pub use check::check;
pub use install::{install, uninstall};
