//! Reports to the watchdog of systemd, which restarts the service once the reports stop.

use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{env, future, io, process};

use tokio::net::UnixDatagram;
use tokio::time;
use tracing::warn;

/// Reports for as long as it is polled, and does nothing if no watchdog asks for it.
///
/// Poll it together with the work that it reports on, not in a task of its own.
pub async fn run() {
    let limit = report_limit(
        env::var("WATCHDOG_USEC").ok().as_deref(),
        env::var("WATCHDOG_PID").ok().as_deref(),
        process::id(),
    );
    let notify_socket = env::var_os("NOTIFY_SOCKET").map(PathBuf::from);
    let (Some(limit), Some(notify_socket)) = (limit, notify_socket) else {
        return future::pending().await;
    };
    let mut connection = None;
    loop {
        if let Err(error) = report(&mut connection, &notify_socket).await {
            warn!("cannot report to the watchdog: {error}");
        }
        // Often enough that one report may fail.
        time::sleep(limit / 3).await;
    }
}

/// How long the watchdog waits for a report. `pid` names the process that it watches,
/// because child processes inherit these variables.
fn report_limit(microseconds: Option<&str>, pid: Option<&str>, own_pid: u32) -> Option<Duration> {
    if pid.is_some_and(|pid| pid.parse() != Ok(own_pid)) {
        return None;
    }
    let microseconds = microseconds?.parse().ok().filter(|&number| number > 0)?;
    Some(Duration::from_micros(microseconds))
}

/// Kept open, so that reports do not need free file descriptors.
struct Connection {
    socket: UnixDatagram,
    /// Only reserves a file descriptor, because opening a connection needs two.
    _other_end: UnixDatagram,
}

impl Connection {
    fn open(notify_socket: &Path) -> io::Result<Self> {
        // The sandbox does not allow `UnixDatagram::unbound()`. One end of a pair can
        // be connected to something else, but only to datagram sockets.
        let (socket, other_end) = UnixDatagram::pair()?;
        socket.connect(notify_socket)?;
        Ok(Self {
            socket,
            _other_end: other_end,
        })
    }
}

/// Uses the connection of the last report, and only opens a new one if that fails.
async fn report(connection: &mut Option<Connection>, notify_socket: &Path) -> io::Result<()> {
    const MESSAGE: &[u8] = b"WATCHDOG=1";
    if let Some(open) = connection
        && open.socket.send(MESSAGE).await.is_ok()
    {
        return Ok(());
    }
    // Frees its file descriptors first: there may be no others.
    *connection = None;
    let new = connection.insert(Connection::open(notify_socket)?);
    new.socket.send(MESSAGE).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_reports_when_asked() {
        let limit = |microseconds, pid| report_limit(microseconds, pid, 7);
        let half_a_minute = Some(Duration::from_secs(30));
        assert_eq!(limit(Some("30000000"), Some("7")), half_a_minute);
        assert_eq!(limit(Some("30000000"), None), half_a_minute);
        assert_eq!(limit(Some("30000000"), Some("8")), None);
        assert_eq!(limit(None, Some("7")), None);
        for unusable in ["", "0", "-1", "soon"] {
            assert_eq!(limit(Some(unusable), Some("7")), None, "{unusable}");
        }
    }
}
