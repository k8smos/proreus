//! Decides what to do with a node client, and when it counts as connected.
//!
//! Nothing here does I/O or reads the clock, so every rule can be unit-tested.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use crate::takeover::kubeconfig::Address;

/// A connection that fails TLS or authentication does not live this long.
const STABLE: Duration = Duration::from_secs(10);

/// What is left to do for a node client.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    ChangeAddress,
    /// An interrupted run may have changed the address without a restart.
    OnlyRestart,
    Nothing,
}

/// `connected` is whether the node client is connected to `listen` right now. It
/// only matters if `current` is already the local endpoint.
pub fn takeover_step(current: &Address, listen: SocketAddr, connected: bool) -> Step {
    match (current.uses(listen), connected) {
        (false, _) => Step::ChangeAddress,
        (true, false) => Step::OnlyRestart,
        (true, true) => Step::Nothing,
    }
}

/// `connected` is whether the node client is connected to `listen` right now. It
/// only matters if `current` is no longer the local endpoint.
pub fn restore_step(current: &Address, listen: SocketAddr, connected: bool) -> Step {
    match (current.uses(listen), connected) {
        (true, _) => Step::ChangeAddress,
        (false, true) => Step::OnlyRestart,
        (false, false) => Step::Nothing,
    }
}

/// How long each connection of a node client has been open.
#[derive(Default)]
pub struct OpenConnections {
    since: HashMap<u64, Instant>,
}

impl OpenConnections {
    /// Records the inodes of the connections that are open now.
    pub fn update(&mut self, open: &HashSet<u64>, now: Instant) {
        self.since.retain(|inode, _| open.contains(inode));
        for &inode in open {
            self.since.entry(inode).or_insert(now);
        }
    }

    /// Whether one connection has been open long enough to prove that it works.
    pub fn any_stable(&self, now: Instant) -> bool {
        let mut since = self.since.values();
        since.any(|&since| now.duration_since(since) >= STABLE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTEN: &str = "127.0.0.1:6543";

    fn address(server: &str) -> Address {
        Address {
            server: server.into(),
            tls_server_name: None,
        }
    }

    #[test]
    fn takeover_only_does_what_is_missing() {
        let listen = LISTEN.parse().unwrap();
        let original = address("https://api.example.com:6443");
        let local = address("https://127.0.0.1:6543");
        for (current, connected, expected) in [
            (&original, false, Step::ChangeAddress),
            (&original, true, Step::ChangeAddress),
            (&local, false, Step::OnlyRestart),
            (&local, true, Step::Nothing),
        ] {
            assert_eq!(takeover_step(current, listen, connected), expected);
        }
    }

    #[test]
    fn restore_only_does_what_is_missing() {
        let listen = LISTEN.parse().unwrap();
        let original = address("https://api.example.com:6443");
        let local = address("https://127.0.0.1:6543");
        for (current, connected, expected) in [
            (&local, true, Step::ChangeAddress),
            (&local, false, Step::ChangeAddress),
            (&original, true, Step::OnlyRestart),
            (&original, false, Step::Nothing),
        ] {
            assert_eq!(restore_step(current, listen, connected), expected);
        }
    }

    #[test]
    fn one_connection_must_stay_open() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let mut connections = OpenConnections::default();

        connections.update(&HashSet::from([1]), start);
        connections.update(&HashSet::from([1, 2]), after(9));
        assert!(!connections.any_stable(after(9)));
        assert!(connections.any_stable(after(10)));
    }

    #[test]
    fn reconnecting_starts_over() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let mut connections = OpenConnections::default();

        connections.update(&HashSet::from([1]), start);
        connections.update(&HashSet::from([2]), after(9));
        assert!(!connections.any_stable(after(18)));
        assert!(connections.any_stable(after(19)));
    }
}
