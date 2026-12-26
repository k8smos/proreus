//! The command line, without a cluster.

#![allow(clippy::unwrap_used)]

use std::io::BufReader;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use std::{fs, thread};

use tempfile::TempDir;

fn proreus(argument: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_proreus"));
    command.arg(argument).output().unwrap()
}

#[test]
fn prints_the_version() {
    let output = proreus("--version");
    assert!(output.status.success());
    let expected = concat!("proreus ", env!("CARGO_PKG_VERSION"), "\n");
    assert_eq!(str::from_utf8(&output.stdout).unwrap(), expected);
}

#[test]
fn explains_the_usage() {
    let help = proreus("--help");
    assert!(help.status.success());
    let usage = str::from_utf8(&help.stdout).unwrap();
    assert!(usage.starts_with("usage: proreus"));
    for command in ["install", "uninstall", "takeover", "restore"] {
        assert!(usage.contains(&format!("\n       proreus {command} ")));
    }

    let unknown = proreus("--unknown");
    assert!(!unknown.status.success());
    assert!(unknown.stdout.is_empty());
}

const LIMIT: Duration = Duration::from_secs(10);

/// Runs the proxy with a single backend until dropped.
struct Proxy {
    process: Child,
    log: Receiver<String>,
}

/// Accepts connections, but never answers. Proreus does not accept loopback as a seed.
fn silent_backend() -> TcpListener {
    let interfaces = if_addrs::get_if_addrs().unwrap();
    let mut ips = interfaces.iter().map(|interface| interface.ip());
    let ip = ips
        .find(|ip| ip.is_ipv4() && !ip.is_loopback())
        .expect("these tests need an IPv4 address that is not loopback");
    TcpListener::bind((ip, 0)).unwrap()
}

/// An address that refuses connections.
fn dead_backend() -> SocketAddr {
    silent_backend().local_addr().unwrap()
}

fn unused_port() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

impl Proxy {
    /// Runs `script`, which must start `$PROREUS $CONFIG` in place of the shell.
    fn start(directory: &Path, listen: SocketAddr, backend: SocketAddr, script: &str) -> Self {
        use std::io::BufRead;

        let config = directory.join("config.toml");
        let text = format!(
            "listen = \"{listen}\"
            seeds = [\"{backend}\"]
            kubeconfig = \"{0}/kubelet.conf\"
            saved_list = \"{0}/backends\"
            health = {{ interval_ms = 20 }}",
            directory.display()
        );
        fs::write(&config, text).unwrap();
        let mut command = Command::new("sh");
        command
            .args(["-c", script])
            .env("PROREUS", env!("CARGO_BIN_EXE_proreus"))
            .env("CONFIG", config)
            .env("NOTIFY_SOCKET", directory.join("notify"))
            .stdout(Stdio::piped());
        let mut process = command.spawn().unwrap();
        let output = BufReader::new(process.stdout.take().unwrap());
        let (sender, log) = mpsc::channel();
        thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                let _ = sender.send(line);
            }
        });
        Self { process, log }
    }

    fn wait_for_log(&self, text: &str) {
        let deadline = Instant::now() + LIMIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self.log.recv_timeout(left);
            if line.expect("the log should contain it").contains(text) {
                return;
            }
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn notify_socket() -> (TempDir, UnixDatagram) {
    let directory = tempfile::tempdir().unwrap();
    let socket = listen_for_reports(directory.path());
    (directory, socket)
}

fn listen_for_reports(directory: &Path) -> UnixDatagram {
    let socket = UnixDatagram::bind(directory.join("notify")).unwrap();
    socket.set_read_timeout(Some(LIMIT)).unwrap();
    socket
}

#[test]
fn reports_to_the_watchdog_while_all_backends_are_dead() {
    let (directory, socket) = notify_socket();
    let proxy = Proxy::start(
        directory.path(),
        unused_port(),
        dead_backend(),
        "WATCHDOG_USEC=200000 WATCHDOG_PID=$$ exec $PROREUS $CONFIG",
    );
    proxy.wait_for_log("backend is unhealthy");
    expect_reports(&socket);
}

#[test]
fn reports_to_the_watchdog_without_free_file_descriptors() {
    let (directory, socket) = notify_socket();
    let (listen, backend) = (unused_port(), silent_backend());
    let proxy = Proxy::start(
        directory.path(),
        listen,
        backend.local_addr().unwrap(),
        "ulimit -n 40; WATCHDOG_USEC=200000 WATCHDOG_PID=$$ exec $PROREUS $CONFIG",
    );
    proxy.wait_for_log("started");
    // Each one that is forwarded takes two. The rest waits for those that become free.
    let _clients: Vec<_> = (0..60)
        .map(|_| TcpStream::connect(listen).unwrap())
        .collect();
    proxy.wait_for_log("cannot accept a connection");
    expect_reports(&socket);
}

#[test]
fn reports_to_a_watchdog_that_listens_again() {
    let (directory, socket) = notify_socket();
    let _proxy = Proxy::start(
        directory.path(),
        unused_port(),
        dead_backend(),
        "WATCHDOG_USEC=200000 WATCHDOG_PID=$$ exec $PROREUS $CONFIG",
    );
    expect_reports(&socket);

    drop(socket);
    fs::remove_file(directory.path().join("notify")).unwrap();
    expect_reports(&listen_for_reports(directory.path()));
}

/// Ignores the reports that were sent before.
fn expect_reports(socket: &UnixDatagram) {
    let mut message = [0; 64];
    socket.set_nonblocking(true).unwrap();
    while socket.recv(&mut message).is_ok() {}
    socket.set_nonblocking(false).unwrap();
    for _ in 0..5 {
        let length = socket
            .recv(&mut message)
            .expect("the proxy should keep reporting");
        assert_eq!(&message[..length], b"WATCHDOG=1");
    }
}

#[test]
fn runs_without_a_watchdog() {
    for script in [
        "unset NOTIFY_SOCKET; exec $PROREUS $CONFIG",
        "exec $PROREUS $CONFIG",
        // Meant for another process, which passed its environment on.
        "WATCHDOG_USEC=200000 WATCHDOG_PID=1 exec $PROREUS $CONFIG",
    ] {
        let (directory, socket) = notify_socket();
        let mut proxy = Proxy::start(directory.path(), unused_port(), dead_backend(), script);
        proxy.wait_for_log("backend is unhealthy");
        thread::sleep(Duration::from_millis(300));
        assert!(proxy.process.try_wait().unwrap().is_none(), "{script}");
        socket.set_nonblocking(true).unwrap();
        assert!(socket.recv(&mut [0; 64]).is_err(), "{script}");
    }
}
