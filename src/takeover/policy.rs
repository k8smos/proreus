//! Decides what to do with a node client, and when it counts as connected.
//!
//! Nothing here does I/O or reads the clock, so every rule can be unit-tested.

use std::collections::{HashMap, HashSet};
use std::fmt;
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

/// What is left to do for the service when a failed installation is undone.
#[derive(Debug, PartialEq, Eq)]
pub enum ServiceStep {
    Nothing,
    /// Stopping it could cut off a node client.
    Keep,
    Stop,
    Remove,
}

/// `existed` and `started` describe the service before the installation. `needed`
/// is whether a node client of this node may depend on it now.
pub fn service_step(existed: bool, started: bool, needed: bool) -> ServiceStep {
    match (existed, started, needed) {
        (true, true, _) => ServiceStep::Nothing,
        (_, _, true) => ServiceStep::Keep,
        (true, false, false) => ServiceStep::Stop,
        (false, _, false) => ServiceStep::Remove,
    }
}

/// The names of the node clients that depend on the service.
#[derive(Default)]
pub struct Dependents {
    confirmed: Vec<String>,
    /// Those that may depend on it.
    unconfirmed: Vec<String>,
}

impl Dependents {
    /// `configured` is whether the node client is set to use the local endpoint,
    /// and `connected` whether it is connected to it. `None` if that is unknown.
    pub fn add(&mut self, name: &str, configured: Option<bool>, connected: Option<bool>) {
        match (configured, connected) {
            (Some(true), _) | (_, Some(true)) => self.confirmed.push(name.into()),
            (Some(false), Some(false)) => {}
            (None, _) | (_, None) => self.unconfirmed.push(name.into()),
        }
    }

    /// Whether the service has to be kept. A doubt is enough.
    pub fn need_service(&self) -> bool {
        !self.confirmed.is_empty() || !self.unconfirmed.is_empty()
    }
}

/// The reason to keep the service.
impl fmt::Display for Dependents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let confirmed = self.confirmed.join(", ");
        let unconfirmed = self.unconfirmed.join(", ");
        if !confirmed.is_empty() {
            write!(f, "it is still needed by {confirmed}")?;
        }
        if !confirmed.is_empty() && !unconfirmed.is_empty() {
            write!(f, ", and ")?;
        }
        if !unconfirmed.is_empty() {
            write!(
                f,
                "it cannot be confirmed whether it is still needed by {unconfirmed}"
            )?;
        }
        Ok(())
    }
}

/// Whether the takeover of a node client, or the switch of kube-proxy, is still in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakeoverState {
    InPlace,
    Bypassed,
    /// The kubeconfig, or the ConfigMap of the switch, cannot be read.
    Unknown,
}

/// `current` is `None` if the kubeconfig cannot be read.
pub fn takeover_state(current: Option<&Address>, listen: SocketAddr) -> TakeoverState {
    match current {
        Some(address) if address.uses(listen) => TakeoverState::InPlace,
        Some(_) => TakeoverState::Bypassed,
        None => TakeoverState::Unknown,
    }
}

/// Whether to log a state. `previous` is `None` if none was reported
/// before, when a takeover that is in place is only what is expected.
pub fn is_news(previous: Option<TakeoverState>, current: TakeoverState) -> bool {
    current != previous.unwrap_or(TakeoverState::InPlace)
}

/// What one check sees of the switch of kube-proxy, if it can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeenSwitch {
    /// Never switched, switched back, or `enable` or `disable` is still running.
    NotComplete,
    InPlace,
    Reset,
    /// The ConfigMap may not be read, usually because `disable` has deleted the Role.
    Forbidden,
}

/// What the checks have seen of the switch of kube-proxy so far.
#[derive(Default)]
pub struct SwitchHistory {
    state: Option<TakeoverState>,
    /// Whether the last check that could tell saw a reset.
    seen_reset: bool,
    /// Whether the last check was forbidden to read the ConfigMap.
    forbidden: bool,
}

impl SwitchHistory {
    /// Returns the state to report, if there is one. `seen` is `None` if the check
    /// could not tell, which keeps the state. A reset only counts if it is seen twice
    /// in a row, so that a rolling restart is not mistaken for one. If two checks in a
    /// row are forbidden, a state that was known becomes `Unknown`.
    pub fn update(&mut self, seen: Option<SeenSwitch>) -> Option<TakeoverState> {
        let forbidden_before = self.forbidden;
        self.forbidden = seen == Some(SeenSwitch::Forbidden);
        let Some(seen) = seen else { return self.state };
        match seen {
            SeenSwitch::NotComplete => self.state = None,
            SeenSwitch::InPlace => self.state = Some(TakeoverState::InPlace),
            SeenSwitch::Reset if self.seen_reset => self.state = Some(TakeoverState::Bypassed),
            SeenSwitch::Reset => {}
            SeenSwitch::Forbidden if forbidden_before => {
                self.state = self.state.map(|_| TakeoverState::Unknown);
            }
            SeenSwitch::Forbidden => return self.state,
        }
        self.seen_reset = seen == SeenSwitch::Reset;
        self.state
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
    fn undo_leaves_the_service_as_it_was_unless_it_is_needed() {
        for (existed, started, needed, expected) in [
            (true, true, false, ServiceStep::Nothing),
            (true, true, true, ServiceStep::Nothing),
            (true, false, false, ServiceStep::Stop),
            (true, false, true, ServiceStep::Keep),
            (false, false, false, ServiceStep::Remove),
            (false, false, true, ServiceStep::Keep),
            // It was running, but its file was gone.
            (false, true, false, ServiceStep::Remove),
            (false, true, true, ServiceStep::Keep),
        ] {
            assert_eq!(service_step(existed, started, needed), expected);
        }
    }

    #[test]
    fn a_doubt_about_a_dependent_keeps_the_service() {
        let reason = |facts: &[(&str, Option<bool>, Option<bool>)]| {
            let mut dependents = Dependents::default();
            for (name, configured, connected) in facts {
                dependents.add(name, *configured, *connected);
            }
            dependents.need_service().then(|| dependents.to_string())
        };
        let (yes, no) = (Some(true), Some(false));
        assert_eq!(reason(&[("kubelet", no, no)]), None);
        for (configured, connected) in [(yes, no), (yes, None), (no, yes), (None, yes)] {
            assert_eq!(
                reason(&[("kubelet", configured, connected)]).unwrap(),
                "it is still needed by kubelet"
            );
        }
        for (configured, connected) in [(None, no), (no, None), (None, None)] {
            assert_eq!(
                reason(&[("kube-proxy", configured, connected)]).unwrap(),
                "it cannot be confirmed whether it is still needed by kube-proxy"
            );
        }
        assert_eq!(
            reason(&[
                ("kubelet", yes, yes),
                ("kube-proxy", None, None),
                ("other programs", None, None),
            ])
            .unwrap(),
            "it is still needed by kubelet, and it cannot be confirmed \
            whether it is still needed by kube-proxy, other programs"
        );
    }

    #[test]
    fn takeover_is_only_in_place_at_the_local_endpoint() {
        let listen = LISTEN.parse().unwrap();
        for (server, expected) in [
            ("https://127.0.0.1:6543", TakeoverState::InPlace),
            ("https://127.0.0.1:6443", TakeoverState::Bypassed),
            ("https://api.example.com:6443", TakeoverState::Bypassed),
        ] {
            let state = takeover_state(Some(&address(server)), listen);
            assert_eq!(state, expected, "{server}");
        }
        assert_eq!(takeover_state(None, listen), TakeoverState::Unknown);
    }

    #[test]
    fn only_a_change_of_the_takeover_is_news() {
        use TakeoverState::{Bypassed, InPlace, Unknown};

        for (previous, current, expected) in [
            (None, InPlace, false),
            (None, Bypassed, true),
            (None, Unknown, true),
            (Some(InPlace), InPlace, false),
            (Some(InPlace), Bypassed, true),
            (Some(Bypassed), Bypassed, false),
            (Some(Bypassed), InPlace, true),
            (Some(Unknown), Unknown, false),
            (Some(Unknown), Bypassed, true),
        ] {
            let news = is_news(previous, current);
            assert_eq!(news, expected, "{previous:?} to {current:?}");
        }
    }

    #[test]
    fn only_two_resets_in_a_row_count() {
        use SeenSwitch::{InPlace, NotComplete, Reset};
        const IN_PLACE: Option<TakeoverState> = Some(TakeoverState::InPlace);
        const BYPASSED: Option<TakeoverState> = Some(TakeoverState::Bypassed);

        for (case, checks_and_states) in [
            (
                "reset and repaired",
                vec![
                    (Some(InPlace), IN_PLACE),
                    (Some(Reset), IN_PLACE),
                    (Some(Reset), BYPASSED),
                    (Some(Reset), BYPASSED),
                    (Some(InPlace), IN_PLACE),
                    (Some(Reset), IN_PLACE),
                ],
            ),
            (
                "already reset at the start",
                vec![(Some(Reset), None), (Some(Reset), BYPASSED)],
            ),
            (
                "never twice in a row",
                vec![
                    (Some(Reset), None),
                    (Some(InPlace), IN_PLACE),
                    (Some(Reset), IN_PLACE),
                    (Some(NotComplete), None),
                    (Some(Reset), None),
                ],
            ),
            (
                "switched back after a reset",
                vec![
                    (Some(Reset), None),
                    (Some(Reset), BYPASSED),
                    (Some(NotComplete), None),
                ],
            ),
            (
                "a check that cannot tell changes nothing",
                vec![
                    (None, None),
                    (Some(InPlace), IN_PLACE),
                    (None, IN_PLACE),
                    (Some(Reset), IN_PLACE),
                    (None, IN_PLACE),
                    (Some(Reset), BYPASSED),
                    (None, BYPASSED),
                ],
            ),
        ] {
            let mut history = SwitchHistory::default();
            for (number, (seen, expected)) in checks_and_states.into_iter().enumerate() {
                assert_eq!(history.update(seen), expected, "{case}: check {number}");
            }
        }
    }

    #[test]
    fn only_two_refusals_in_a_row_end_what_is_known() {
        use SeenSwitch::{Forbidden, InPlace, NotComplete, Reset};
        const IN_PLACE: Option<TakeoverState> = Some(TakeoverState::InPlace);
        const BYPASSED: Option<TakeoverState> = Some(TakeoverState::Bypassed);
        const UNKNOWN: Option<TakeoverState> = Some(TakeoverState::Unknown);

        for (case, checks_and_states) in [
            (
                "in place before, and again later",
                vec![
                    (Some(InPlace), IN_PLACE),
                    (Some(Forbidden), IN_PLACE),
                    (Some(Forbidden), UNKNOWN),
                    (Some(Forbidden), UNKNOWN),
                    (None, UNKNOWN),
                    (Some(InPlace), IN_PLACE),
                ],
            ),
            (
                "reset before, and again later",
                vec![
                    (Some(Reset), None),
                    (Some(Reset), BYPASSED),
                    (Some(Forbidden), BYPASSED),
                    (Some(Forbidden), UNKNOWN),
                    (Some(Reset), UNKNOWN),
                    (Some(Reset), BYPASSED),
                ],
            ),
            (
                "one refusal keeps a reset that was seen once",
                vec![
                    (Some(InPlace), IN_PLACE),
                    (Some(Reset), IN_PLACE),
                    (Some(Forbidden), IN_PLACE),
                    (Some(Reset), BYPASSED),
                ],
            ),
            (
                "two refusals forget a reset that was seen once",
                vec![
                    (Some(Reset), None),
                    (Some(Forbidden), None),
                    (Some(Forbidden), None),
                    (Some(Reset), None),
                    (Some(Reset), BYPASSED),
                ],
            ),
            (
                "another error in between",
                vec![
                    (Some(InPlace), IN_PLACE),
                    (Some(Forbidden), IN_PLACE),
                    (None, IN_PLACE),
                    (Some(Forbidden), IN_PLACE),
                    (Some(InPlace), IN_PLACE),
                    (Some(Forbidden), IN_PLACE),
                ],
            ),
            (
                "never switched",
                vec![(Some(Forbidden), None), (Some(Forbidden), None)],
            ),
            (
                "deleted after it was forbidden",
                vec![
                    (Some(InPlace), IN_PLACE),
                    (Some(Forbidden), IN_PLACE),
                    (Some(Forbidden), UNKNOWN),
                    (Some(NotComplete), None),
                ],
            ),
        ] {
            let mut history = SwitchHistory::default();
            for (number, (seen, expected)) in checks_and_states.into_iter().enumerate() {
                assert_eq!(history.update(seen), expected, "{case}: check {number}");
            }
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
