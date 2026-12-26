//! Backend state: health, selection, and when to cut connections.
//!
//! Nothing here does I/O or reads the clock, so every rule can be unit-tested.

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::{Notify, watch};
use tracing::{info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// Refused, no TLS handshake in time, or the connection broke.
    NoResponse,
    /// The API server is alive, but not ready, or too slow to say so.
    NotReady,
}

/// When to change a backend's health, and when to cut its connections.
#[derive(Debug, Clone)]
pub struct Policy {
    pub failure_threshold: u32,
    pub success_threshold: u32,
    /// How long connections stay on a backend that answers but is not ready.
    pub not_ready_grace: Duration,
    /// How long connections stay on a backend that left the list.
    pub removed_grace: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            failure_threshold: 3,
            success_threshold: 2,
            not_ready_grace: Duration::from_secs(15),
            removed_grace: Duration::from_secs(30),
        }
    }
}

/// The backends and their state.
pub struct Backends {
    policy: Policy,
    /// The backend list and the removed backends.
    all: Mutex<Vec<Backend>>,
    changed: Notify,
    none_healthy: Notify,
    rejected: AtomicU64,
    list_received_at: AtomicU64,
}

/// What the metrics show about a backend.
#[derive(Debug, PartialEq, Eq)]
pub struct Status {
    pub addr: SocketAddr,
    pub healthy: bool,
    pub connections: usize,
    pub connect_failures: u64,
}

struct Backend {
    addr: SocketAddr,
    local: bool,
    health: Health,
    removed_at: Option<Instant>,
    /// The latest check since the backend was listed, false before the first one.
    /// Being healthy does not imply this: a new backend is only assumed to be,
    /// and a failing one still counts as healthy for a few checks.
    passed_last_check: bool,
    connections: Arc<AtomicUsize>,
    connect_failures: u64,
    /// Dropping the sender cuts every connection that holds a receiver.
    cut: watch::Sender<()>,
}

enum Health {
    Healthy {
        failures: u32,
    },
    Unhealthy {
        since: Instant,
        last_failure: Failure,
        successes: u32,
    },
}

/// A connection's claim on a backend, released on drop.
pub struct Claim {
    addr: SocketAddr,
    connections: Arc<AtomicUsize>,
    cut: watch::Receiver<()>,
}

impl Claim {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Resolves when the connection must be closed.
    pub async fn cut(&mut self) {
        while self.cut.changed().await.is_ok() {}
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.connections.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Backend {
    /// A backend counts as healthy until proven otherwise, so that startup does
    /// not wait for health checks.
    fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            local: false,
            health: Health::Healthy { failures: 0 },
            removed_at: None,
            passed_last_check: false,
            connections: Arc::default(),
            connect_failures: 0,
            cut: watch::Sender::new(()),
        }
    }

    fn listed(&self) -> bool {
        self.removed_at.is_none()
    }

    fn healthy(&self) -> bool {
        matches!(self.health, Health::Healthy { .. })
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }

    fn cut_connections(&mut self, reason: &str) {
        let connections = self.connections();
        if connections > 0 {
            warn!(backend = %self.addr, connections, reason, "cutting connections");
            self.cut = watch::Sender::new(());
        }
    }

    fn claim(&self) -> Claim {
        self.connections.fetch_add(1, Ordering::Relaxed);
        Claim {
            addr: self.addr,
            connections: self.connections.clone(),
            cut: self.cut.subscribe(),
        }
    }
}

impl Backends {
    pub fn new(policy: Policy) -> Self {
        Self {
            policy,
            all: Mutex::default(),
            changed: Notify::new(),
            none_healthy: Notify::new(),
            rejected: AtomicU64::new(0),
            list_received_at: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Backend>> {
        self.all
            .lock()
            .expect("nothing panics while holding the lock")
    }

    /// Replaces the backend list. An empty list is ignored.
    pub fn update(&self, addrs: &[SocketAddr], now: Instant) {
        if addrs.is_empty() {
            return;
        }
        let mut backends = self.lock();
        for backend in backends.iter_mut() {
            match (addrs.contains(&backend.addr), backend.removed_at) {
                (true, Some(_)) => {
                    info!(backend = %backend.addr, "backend returned");
                    backend.removed_at = None;
                    backend.passed_last_check = false;
                }
                (false, None) => {
                    info!(backend = %backend.addr, "backend removed");
                    backend.removed_at = Some(now);
                }
                _ => {}
            }
        }
        for &addr in addrs {
            if !backends.iter().any(|b| b.addr == addr) {
                info!(backend = %addr, "backend added");
                backends.push(Backend::new(addr));
                self.changed.notify_one();
            }
        }
    }

    /// Adds the backends that the seeds resolved to while no known backend is healthy. This
    /// does not change the backend list, or the state of known backends.
    ///
    /// The new ones count as unhealthy until health checks prove otherwise:
    /// connections must not be cut in favor of a backend that may be dead.
    pub fn add_unproven(&self, addrs: &[SocketAddr], now: Instant) {
        let mut backends = self.lock();
        for &addr in addrs {
            if !backends.iter().any(|b| b.addr == addr) {
                info!(backend = %addr, "trying a seed again");
                backends.push(Backend {
                    health: Health::Unhealthy {
                        since: now,
                        last_failure: Failure::NoResponse,
                        successes: 0,
                    },
                    removed_at: Some(now),
                    ..Backend::new(addr)
                });
                self.changed.notify_one();
            }
        }
    }

    /// Resolves when a sweep found no healthy backend since the last call.
    pub async fn no_healthy_backend(&self) {
        self.none_healthy.notified().await;
    }

    /// Resolves when a backend was added since the last call.
    pub async fn backend_added(&self) {
        self.changed.notified().await;
    }

    /// The backends in the current list.
    pub fn addrs(&self) -> Vec<SocketAddr> {
        let backends = self.lock();
        let listed = backends.iter().filter(|b| b.listed());
        listed.map(|b| b.addr).collect()
    }

    /// The backends that need health checks: the current list, plus removed ones,
    /// which may have connections to cut or be the only healthy ones.
    pub fn addrs_to_check(&self) -> Vec<SocketAddr> {
        self.lock().iter().map(|b| b.addr).collect()
    }

    /// Whether any known backend is healthy, also a removed one.
    pub fn any_healthy(&self) -> bool {
        any_healthy(&self.lock())
    }

    pub fn connections(&self, addr: SocketAddr) -> usize {
        let backends = self.lock();
        let backend = backends.iter().find(|b| b.addr == addr);
        backend.map_or(0, Backend::connections)
    }

    /// The backends in the current list, for metrics.
    pub fn status(&self) -> Vec<Status> {
        let backends = self.lock();
        let listed = backends.iter().filter(|b| b.listed());
        listed
            .map(|b| Status {
                addr: b.addr,
                healthy: b.healthy(),
                connections: b.connections(),
                connect_failures: b.connect_failures,
            })
            .collect()
    }

    /// Counts a failed attempt to connect. This does not affect the health.
    pub fn count_connect_failure(&self, addr: SocketAddr) {
        if let Some(backend) = self.lock().iter_mut().find(|b| b.addr == addr) {
            backend.connect_failures += 1;
        }
    }

    /// Counts a connection that no backend could take.
    pub fn count_rejected(&self) {
        self.rejected.fetch_add(1, Ordering::Relaxed);
    }

    pub fn rejected(&self) -> u64 {
        self.rejected.load(Ordering::Relaxed)
    }

    /// Records when the cluster sent the backend list.
    pub fn set_list_received(&self, now: SystemTime) {
        let since_epoch = now.duration_since(SystemTime::UNIX_EPOCH);
        let seconds = since_epoch.map_or(0, |time| time.as_secs());
        self.list_received_at.store(seconds, Ordering::Relaxed);
    }

    /// In seconds since the Unix epoch, 0 if the list has not been received.
    pub fn list_received_at(&self) -> u64 {
        self.list_received_at.load(Ordering::Relaxed)
    }

    /// Marks the backends that run on this node.
    pub fn set_node_ips(&self, ips: &HashSet<IpAddr>) {
        for backend in self.lock().iter_mut() {
            backend.local = ips.contains(&backend.addr.ip());
        }
    }

    /// Chooses a backend for a new connection, skipping those already `tried`.
    ///
    /// Healthy backends in the list come first, then healthy removed ones, then
    /// unhealthy ones in the list (fail-open). Among equals, the local one comes
    /// first, then the one with the fewest connections. Ties are broken at
    /// random, so that nodes do not all pick the same backend.
    pub fn pick(&self, tried: &[SocketAddr]) -> Option<Claim> {
        let backends = self.lock();
        backends
            .iter()
            .filter(|b| (b.listed() || b.healthy()) && !tried.contains(&b.addr))
            .min_by_key(|b| {
                let connections = if b.local { 0 } else { b.connections() };
                (
                    !b.healthy(),
                    !b.listed(),
                    !b.local,
                    connections,
                    fastrand::u32(..),
                )
            })
            .map(Backend::claim)
    }

    /// Records one health check result.
    pub fn record(&self, addr: SocketAddr, result: Result<(), Failure>, now: Instant) {
        let mut backends = self.lock();
        let Some(backend) = backends.iter_mut().find(|b| b.addr == addr) else {
            return;
        };
        backend.passed_last_check = result.is_ok();
        match (&mut backend.health, result) {
            (Health::Healthy { failures }, Ok(())) => *failures = 0,
            (Health::Healthy { failures }, Err(failure)) => {
                *failures += 1;
                if *failures >= self.policy.failure_threshold {
                    warn!(backend = %addr, ?failure, "backend is unhealthy");
                    backend.health = Health::Unhealthy {
                        since: now,
                        last_failure: failure,
                        successes: 0,
                    };
                }
            }
            (Health::Unhealthy { successes, .. }, Ok(())) => {
                *successes += 1;
                if *successes >= self.policy.success_threshold {
                    info!(backend = %addr, "backend is healthy");
                    backend.health = Health::Healthy { failures: 0 };
                }
            }
            (
                Health::Unhealthy {
                    last_failure,
                    successes,
                    ..
                },
                Err(failure),
            ) => {
                *last_failure = failure;
                *successes = 0;
            }
        }
    }

    /// Cuts the connections that must not stay. Call after recording a round of results.
    ///
    /// - Removed backends: after the grace period, once a healthy backend in the
    ///   list has passed its latest check since it was listed. They are then forgotten.
    /// - Unhealthy backends that do not respond: at once.
    /// - Unhealthy backends that respond: after the grace period.
    ///
    /// While no backend is healthy, connections to unhealthy ones stay: there is
    /// nowhere better to go, and they might still work.
    pub fn sweep(&self, now: Instant) {
        let Policy {
            not_ready_grace,
            removed_grace,
            ..
        } = self.policy;
        let mut backends = self.lock();

        let list_works = backends
            .iter()
            .any(|b| b.listed() && b.healthy() && b.passed_last_check);
        backends.retain_mut(|backend| {
            let remove = list_works
                && backend
                    .removed_at
                    .is_some_and(|removed| now.duration_since(removed) >= removed_grace);
            if remove {
                backend.cut_connections("removed from the backend list");
            }
            !remove
        });

        if !any_healthy(&backends) {
            self.none_healthy.notify_one();
            return;
        }
        for backend in backends.iter_mut() {
            if let Health::Unhealthy {
                since,
                last_failure,
                successes: 0,
            } = backend.health
            {
                match last_failure {
                    Failure::NoResponse => backend.cut_connections("no response"),
                    Failure::NotReady if now.duration_since(since) >= not_ready_grace => {
                        backend.cut_connections("not ready");
                    }
                    Failure::NotReady => {}
                }
            }
        }
    }
}

fn any_healthy(backends: &[Backend]) -> bool {
    backends.iter().any(Backend::healthy)
}

#[cfg(test)]
mod tests {
    use super::Failure::{NoResponse, NotReady};
    use super::*;

    const NOT_READY_GRACE: Duration = Duration::from_secs(15);
    const REMOVED_GRACE: Duration = Duration::from_secs(30);

    fn addr(n: u8) -> SocketAddr {
        ([10, 0, 0, n], 6443).into()
    }

    fn backends(n: u8) -> (Backends, Instant) {
        let backends = Backends::new(Policy {
            failure_threshold: 3,
            success_threshold: 2,
            not_ready_grace: NOT_READY_GRACE,
            removed_grace: REMOVED_GRACE,
        });
        let now = Instant::now();
        backends.update(&(1..=n).map(addr).collect::<Vec<_>>(), now);
        (backends, now)
    }

    fn fail(backends: &Backends, n: u8, failure: Failure, now: Instant) {
        for _ in 0..3 {
            backends.record(addr(n), Err(failure), now);
        }
        backends.sweep(now);
    }

    fn recover(backends: &Backends, n: u8, now: Instant) {
        for _ in 0..2 {
            backends.record(addr(n), Ok(()), now);
        }
        backends.sweep(now);
    }

    fn claim_on(backends: &Backends, n: u8) -> Claim {
        let others: Vec<_> = backends
            .addrs()
            .into_iter()
            .filter(|&a| a != addr(n))
            .collect();
        backends.pick(&others).unwrap()
    }

    fn is_cut(claim: &Claim) -> bool {
        claim.cut.has_changed().is_err()
    }

    #[test]
    fn spreads_connections_evenly() {
        let (backends, _) = backends(3);
        let _claims: Vec<_> = (0..9).map(|_| backends.pick(&[]).unwrap()).collect();
        assert_eq!([1, 2, 3].map(|n| backends.connections(addr(n))), [3, 3, 3]);
    }

    #[test]
    fn breaks_ties_at_random() {
        let (backends, _) = backends(3);
        let picked: HashSet<_> = (0..200)
            .map(|_| backends.pick(&[]).unwrap().addr())
            .collect();
        assert_eq!(picked.len(), 3);
    }

    #[test]
    fn releases_connections_on_drop() {
        let (backends, _) = backends(1);
        let claim = backends.pick(&[]).unwrap();
        assert_eq!(backends.connections(addr(1)), 1);
        drop(claim);
        assert_eq!(backends.connections(addr(1)), 0);
    }

    #[test]
    fn prefers_the_local_backend_while_healthy() {
        let (backends, now) = backends(3);
        backends.set_node_ips(&HashSet::from([addr(2).ip()]));
        let _claims: Vec<_> = (0..5).map(|_| backends.pick(&[]).unwrap()).collect();
        assert_eq!(backends.connections(addr(2)), 5);

        fail(&backends, 2, NoResponse, now);
        assert_ne!(backends.pick(&[]).unwrap().addr(), addr(2));

        recover(&backends, 2, now);
        assert_eq!(backends.pick(&[]).unwrap().addr(), addr(2));
    }

    #[test]
    fn needs_consecutive_failures_and_successes() {
        let (backends, now) = backends(1);
        for result in [
            Err(NotReady),
            Err(NotReady),
            Ok(()),
            Err(NotReady),
            Err(NotReady),
        ] {
            backends.record(addr(1), result, now);
        }
        assert!(backends.any_healthy());
        backends.record(addr(1), Err(NotReady), now);
        assert!(!backends.any_healthy());

        for result in [Ok(()), Err(NotReady), Ok(())] {
            backends.record(addr(1), result, now);
        }
        assert!(!backends.any_healthy());
        backends.record(addr(1), Ok(()), now);
        assert!(backends.any_healthy());
    }

    #[test]
    fn cuts_at_once_without_a_response() {
        let (backends, now) = backends(2);
        let (dead, alive) = (claim_on(&backends, 1), claim_on(&backends, 2));
        fail(&backends, 1, NoResponse, now);
        assert!(is_cut(&dead));
        assert!(!is_cut(&alive));
    }

    #[test]
    fn cuts_after_the_grace_period_when_not_ready() {
        let (backends, now) = backends(2);
        let claim = claim_on(&backends, 1);
        fail(&backends, 1, NotReady, now);
        assert_eq!(backends.pick(&[]).unwrap().addr(), addr(2));

        backends.sweep(now + NOT_READY_GRACE - Duration::from_secs(1));
        assert!(!is_cut(&claim));
        backends.sweep(now + NOT_READY_GRACE);
        assert!(is_cut(&claim));
    }

    #[test]
    fn cuts_when_a_not_ready_backend_stops_responding() {
        let (backends, now) = backends(2);
        let claim = claim_on(&backends, 1);
        fail(&backends, 1, NotReady, now);
        assert!(!is_cut(&claim));
        backends.record(addr(1), Err(NoResponse), now);
        backends.sweep(now);
        assert!(is_cut(&claim));
    }

    #[test]
    fn keeps_connections_on_a_recovering_backend() {
        let (backends, now) = backends(2);
        let claim = claim_on(&backends, 1);
        fail(&backends, 1, NotReady, now);
        backends.record(addr(1), Ok(()), now + NOT_READY_GRACE);
        backends.sweep(now + NOT_READY_GRACE);
        assert!(!is_cut(&claim));
    }

    #[test]
    fn fails_open_until_another_backend_recovers() {
        let (backends, now) = backends(2);
        fail(&backends, 2, NoResponse, now);
        let claim = claim_on(&backends, 1);
        fail(&backends, 1, NoResponse, now);
        backends.sweep(now + NOT_READY_GRACE * 2);
        assert!(!is_cut(&claim));
        assert!(backends.pick(&[]).is_some());

        recover(&backends, 2, now);
        assert!(is_cut(&claim));
    }

    #[test]
    fn removed_backend_keeps_connections_for_the_grace_period() {
        let (backends, now) = backends(2);
        let claim = claim_on(&backends, 1);
        backends.update(&[addr(2)], now);
        assert_eq!(backends.addrs(), [addr(2)]);
        assert_eq!(backends.pick(&[]).unwrap().addr(), addr(2));

        backends.record(addr(2), Ok(()), now);
        backends.sweep(now);
        assert!(!is_cut(&claim));
        backends.sweep(now + REMOVED_GRACE);
        assert!(is_cut(&claim));
    }

    #[test]
    fn prefers_listed_then_removed_then_unhealthy_backends() {
        let (backends, now) = backends(4);
        backends.set_node_ips(&HashSet::from([addr(2).ip()]));
        backends.update(&[addr(1), addr(2)], now);
        fail(&backends, 4, NoResponse, now);
        let order = || {
            let mut tried = Vec::new();
            while let Some(claim) = backends.pick(&tried) {
                tried.push(claim.addr());
            }
            tried
        };
        assert_eq!(order(), [2, 1, 3].map(addr));

        fail(&backends, 2, NoResponse, now);
        assert_eq!(order(), [1, 3, 2].map(addr));

        fail(&backends, 1, NoResponse, now);
        assert_eq!(order(), [3, 2, 1].map(addr));
    }

    #[test]
    fn removed_backend_stays_while_no_listed_backend_is_healthy() {
        let (backends, now) = backends(1);
        let claim = claim_on(&backends, 1);
        backends.update(&[addr(2)], now);
        backends.record(addr(2), Ok(()), now);
        fail(&backends, 2, NoResponse, now);

        backends.sweep(now + REMOVED_GRACE);
        assert!(!is_cut(&claim));
        assert_eq!(backends.pick(&[]).unwrap().addr(), addr(1));

        recover(&backends, 2, now + REMOVED_GRACE);
        assert!(is_cut(&claim));
        assert!(backends.pick(&[addr(2)]).is_none());
    }

    #[test]
    fn removed_backend_stays_when_the_grace_period_ends_before_a_dead_one_is_noticed() {
        let (backends, now) = backends(1);
        let claim = claim_on(&backends, 1);
        backends.update(&[addr(2)], now);
        backends.record(addr(2), Err(NoResponse), now);
        backends.sweep(now + REMOVED_GRACE);
        assert!(!is_cut(&claim));

        fail(&backends, 2, NoResponse, now + REMOVED_GRACE);
        assert!(!is_cut(&claim));
        assert_eq!(backends.pick(&[]).unwrap().addr(), addr(1));
    }

    #[test]
    fn removed_backend_stays_while_the_listed_one_starts_to_fail() {
        let (backends, now) = backends(2);
        let claim = claim_on(&backends, 1);
        backends.update(&[addr(2)], now);
        backends.record(addr(2), Ok(()), now);
        backends.record(addr(2), Err(NoResponse), now + REMOVED_GRACE);
        backends.sweep(now + REMOVED_GRACE);
        assert!(!is_cut(&claim));

        backends.record(addr(2), Ok(()), now + REMOVED_GRACE);
        backends.sweep(now + REMOVED_GRACE);
        assert!(is_cut(&claim));
    }

    #[test]
    fn a_check_passed_before_a_backend_was_listed_again_does_not_count() {
        let (backends, now) = backends(2);
        backends.record(addr(2), Ok(()), now);
        backends.update(&[addr(1)], now);
        backends.update(&[addr(2)], now);
        let claim = backends.pick(&[addr(2)]).unwrap();

        backends.sweep(now + REMOVED_GRACE);
        assert!(!is_cut(&claim));
        backends.record(addr(2), Ok(()), now + REMOVED_GRACE);
        backends.sweep(now + REMOVED_GRACE);
        assert!(is_cut(&claim));
    }

    #[test]
    fn cuts_an_unhealthy_backend_when_only_a_removed_one_is_healthy() {
        let (backends, now) = backends(2);
        let claim = claim_on(&backends, 2);
        backends.update(&[addr(2)], now);
        fail(&backends, 2, NoResponse, now);
        assert!(is_cut(&claim));
    }

    #[test]
    fn returning_backend_keeps_its_connections() {
        let (backends, now) = backends(2);
        let claim = claim_on(&backends, 1);
        backends.update(&[addr(2)], now);
        backends.update(&[addr(1), addr(2)], now);
        backends.sweep(now + REMOVED_GRACE);
        assert!(!is_cut(&claim));
        assert_eq!(backends.connections(addr(1)), 1);
    }

    #[test]
    fn retried_seed_is_used_once_it_is_proven_healthy() {
        let (backends, now) = backends(1);
        let claim = claim_on(&backends, 1);
        fail(&backends, 1, NoResponse, now);

        backends.add_unproven(&[addr(1), addr(2)], now);
        backends.sweep(now);
        assert_eq!(backends.addrs(), [addr(1)]);
        assert!(!backends.any_healthy());
        assert!(!is_cut(&claim));
        assert!(backends.pick(&[addr(1)]).is_none());

        recover(&backends, 2, now);
        assert!(is_cut(&claim));
        assert_eq!(backends.pick(&[]).unwrap().addr(), addr(2));
    }

    #[test]
    fn retried_seed_is_forgotten_once_the_list_works_again() {
        let (backends, now) = backends(1);
        fail(&backends, 1, NoResponse, now);
        backends.add_unproven(&[addr(2)], now);
        backends.sweep(now + REMOVED_GRACE);
        assert_eq!(backends.addrs_to_check(), [addr(1), addr(2)]);

        recover(&backends, 1, now + REMOVED_GRACE);
        assert_eq!(backends.addrs_to_check(), [addr(1)]);
    }

    #[test]
    fn ignores_an_empty_list() {
        let (backends, now) = backends(2);
        backends.update(&[], now);
        assert_eq!(backends.addrs().len(), 2);
    }
}
