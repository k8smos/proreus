//! Installs, switches and removes proreus on a real cluster.
//!
//! Needs kind, and Docker or Podman, so it only runs on request:
//! `cargo test --test kind -- --ignored`. For Podman, set
//! `KIND_EXPERIMENTAL_PROVIDER=podman`. The nodes run Linux, so on another system
//! set `PROREUS_BIN` to the path of a Linux binary.

#![allow(clippy::unwrap_used)]

use std::io::Write;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use std::{env, thread};

/// Not the name that people use for their own experiments: an existing cluster
/// with this name is deleted.
const CLUSTER: &str = "proreus-test";
const CONTROL_PLANE: &str = "proreus-test-control-plane";
const WORKER: &str = "proreus-test-worker";
const NODES: [&str; 2] = [CONTROL_PLANE, WORKER];
const CONFIG: &str = "
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
nodes: [{role: control-plane}, {role: worker}]
";

const KUBELET_CONF: &str = "cat /etc/kubernetes/kubelet.conf";
const KUBE_PROXY_CONFIG: &str = "kubectl get configmap kube-proxy --namespace kube-system \
    --output jsonpath='{.data}'";
/// Runs a command as the service would, in its file system and without capabilities.
/// It does not have the service's limit on sockets.
const IN_SANDBOX: &str = "nsenter --mount --target $(systemctl show --property MainPID --value proreus) \
    setpriv --bounding-set=-all --inh-caps=-all --no-new-privs";
/// Prints `ok` if the proxy forwards to an API server.
const USE_API: &str = "curl --silent --max-time 2 --insecure https://127.0.0.1:6543/readyz";
const WATCHDOG_TIMEOUTS: &str = "journalctl --sync; \
    journalctl --unit proreus | grep --count 'Watchdog timeout'";
const READY_NODES: &str = "kubectl get nodes --no-headers | grep --count ' Ready '";

/// Makes a kubeconfig impossible to replace: nothing can be renamed over a mount.
fn pin(kubeconfig: &str) -> String {
    let path = format!("/etc/kubernetes/{kubeconfig}");
    format!("mount --bind {path} {path}")
}

struct Cluster {
    /// `docker` or `podman`.
    runtime: String,
    kubeconfig: tempfile::TempDir,
}

impl Cluster {
    fn create() -> Self {
        let cluster = Self {
            runtime: env::var("KIND_EXPERIMENTAL_PROVIDER").unwrap_or("docker".into()),
            kubeconfig: tempfile::tempdir().unwrap(),
        };
        cluster.delete();
        let mut kind = cluster
            .kind(&["create", "cluster", "--config=-", "--wait=5m"])
            .stdin(Stdio::piped())
            .spawn()
            .expect("kind should be installed");
        let mut stdin = kind.stdin.take().unwrap();
        stdin.write_all(CONFIG.as_bytes()).unwrap();
        drop(stdin);
        assert!(kind.wait().unwrap().success(), "cannot create the cluster");
        cluster
    }

    fn kind(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new("kind");
        command
            .args(arguments)
            .args(["--name", CLUSTER])
            .env("KUBECONFIG", self.kubeconfig.path().join("config"));
        command
    }

    fn delete(&self) {
        let _ = self.kind(&["delete", "cluster"]).status();
    }

    fn copy_binary(&self, node: &str) {
        let binary = match env::var("PROREUS_BIN") {
            Ok(binary) => binary,
            Err(_) if cfg!(target_os = "linux") => env!("CARGO_BIN_EXE_proreus").into(),
            Err(_) => panic!("set PROREUS_BIN to the path of a Linux binary"),
        };
        self.copy(&binary, node, "/usr/local/bin/proreus");
    }

    fn copy(&self, file: &str, node: &str, path: &str) {
        let target = format!("{node}:{path}");
        let mut copy = Command::new(&self.runtime);
        let status = copy.args(["cp", file, &target]).status().unwrap();
        assert!(status.success(), "cannot copy {file}");
    }

    fn try_run(&self, node: &str, script: &str) -> Output {
        Command::new(&self.runtime)
            .args(["exec", "--env=KUBECONFIG=/etc/kubernetes/admin.conf", node])
            .args(["sh", "-c", script])
            .output()
            .unwrap()
    }

    fn run(&self, node: &str, script: &str) -> String {
        let output = self.try_run(node, script);
        assert!(output.status.success(), "{node}: {script}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// Runs a command that must fail, and returns its error.
    fn refused(&self, node: &str, script: &str) -> String {
        let output = self.try_run(node, script);
        assert!(!output.status.success(), "{node}: {script}: {output:?}");
        String::from_utf8(output.stderr).unwrap()
    }

    fn wait_for(&self, node: &str, script: &str, expected: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let output = self.try_run(node, script);
            if str::from_utf8(&output.stdout).unwrap().trim() == expected {
                return;
            }
            assert!(Instant::now() < deadline, "{node}: {script}: {output:?}");
            thread::sleep(Duration::from_secs(1));
        }
    }

    fn check_sandbox(&self, node: &str) {
        let capabilities = self.run(
            node,
            "grep ^Cap /proc/$(systemctl show --property MainPID --value proreus)/status",
        );
        for line in capabilities.lines() {
            assert!(line.ends_with("\t0000000000000000"), "{node}: {line}");
        }
        assert_eq!(capabilities.lines().count(), 5, "{capabilities}");

        let write = |dir| format!("{IN_SANDBOX} sh -c 'touch {dir}/probe && rm {dir}/probe'");
        self.run(node, &write("/var/lib/proreus"));
        for dir in [
            "/etc/kubernetes",
            "/home",
            "/root",
            "/run",
            "/sys/fs/cgroup",
            "/tmp",
            "/usr/local/bin",
            "/var/lib/kubelet",
        ] {
            let error = self.refused(node, &write(dir));
            assert!(error.contains("Read-only file system"), "{node}: {error}");
        }
        for dir in [
            "/dev/mqueue",
            "/dev/pts",
            "/dev/shm",
            "/run/containerd",
            "/run/user",
            "/var/lib/containerd",
            "/var/lib/kubelet/plugins",
            "/var/lib/kubelet/pods",
        ] {
            let error = self.refused(node, &format!("{IN_SANDBOX} ls {dir}"));
            assert!(error.contains("Permission denied"), "{node}: {error}");
        }
        let sockets = "systemctl show --property RestrictAddressFamilies --value proreus \
            | tr ' ' '\\n' | sort | xargs";
        assert_eq!(
            self.run(node, sockets).trim(),
            "AF_INET AF_INET6 AF_NETLINK"
        );
        self.check_unix_sockets(node);
        self.check_io_uring(node);
    }

    /// Runs a Perl script from this directory in a service with the same sandbox.
    fn run_probe(&self, node: &str, script: &str, arguments: &str) -> String {
        self.run(
            node,
            &format!(
                "cd /etc/systemd/system
                sed -e 's|^ExecStart=.*|ExecStart=/usr/bin/perl /root/{script} {arguments}|' \
                    -e 's/^Restart=.*/Type=oneshot/' proreus.service > probe.service
                systemctl daemon-reload && systemctl start probe
                rm probe.service && systemctl daemon-reload
                journalctl --sync && journalctl --unit probe --output cat"
            ),
        )
    }

    fn copy_probe(&self, node: &str, script: &str) {
        let path = format!("{}/tests/{script}", env!("CARGO_MANIFEST_DIR"));
        self.copy(&path, node, &format!("/root/{script}"));
    }

    /// Of these sockets, only the one that the watchdog reads can be reached.
    fn check_unix_sockets(&self, node: &str) {
        const PROBE: &str = "unix_sockets.pl";
        const SYSTEMD: &str = "/run/systemd/private";
        const DBUS: &str = "/run/dbus/system_bus_socket";
        const CONTAINERD: &str = "/run/containerd/containerd.sock";
        const WATCHDOG: &str = "/run/systemd/notify";
        let connected = |output: &str| -> Vec<String> {
            let lines = output.lines();
            lines
                .filter_map(|line| Some(line.strip_suffix(": connected")?.into()))
                .collect()
        };
        self.copy_probe(node, PROBE);
        // The nodes of kind have no D-Bus, so something else listens there.
        self.run(
            node,
            &format!(
                "test ! -e {DBUS} && systemd-run --unit fake-dbus \
                    --socket-property ListenStream={DBUS} sleep infinity"
            ),
        );

        let paths = format!("{SYSTEMD} {DBUS} {CONTAINERD} {WATCHDOG}");
        // Otherwise the test would prove nothing.
        let outside = self.run(node, &format!("perl /root/{PROBE} {paths}"));
        for path in [SYSTEMD, DBUS, CONTAINERD] {
            let stream = format!("{path}, socket, stream");
            assert!(connected(&outside).contains(&stream), "{node}: {outside}");
        }
        let inside = self.run_probe(node, PROBE, &paths);
        assert_eq!(
            connected(&inside),
            [format!("{WATCHDOG}, socketpair, datagram")],
            "{node}: {inside}"
        );
        self.run(
            node,
            "systemctl stop fake-dbus.socket fake-dbus.service && rm -r /run/dbus",
        );
    }

    /// io_uring can create Unix sockets without the system call that
    /// `RestrictAddressFamilies=` filters.
    fn check_io_uring(&self, node: &str) {
        const PROBE: &str = "io_uring.pl";
        self.copy_probe(node, PROBE);
        // Otherwise the test would prove nothing.
        let outside = self.run(node, &format!("perl /root/{PROBE}"));
        assert!(outside.contains("io_uring_setup: allowed"), "{outside}");
        assert!(!outside.contains("not permitted"), "{outside}");

        let inside = self.run_probe(node, PROBE, "");
        for call in ["io_uring_setup", "io_uring_enter", "io_uring_register"] {
            let denied = format!("{call}: Operation not permitted");
            assert!(inside.contains(&denied), "{node}: {inside}");
        }
    }

    /// systemd would give up after 5 starts within 10 seconds by default.
    fn check_recovery_from_crashes(&self, node: &str) {
        self.run(
            node,
            "cp /etc/proreus/config.toml /root/config.toml
            echo 'unknown = 1' >> /etc/proreus/config.toml
            systemctl restart proreus",
        );
        let restarts = "test $(systemctl show --property NRestarts --value proreus) -gt 5 \
            && echo enough";
        self.wait_for(node, restarts, "enough");
        self.refused(node, USE_API);
        self.run(node, "mv /root/config.toml /etc/proreus/config.toml");
        self.wait_for(node, USE_API, "ok");
    }

    fn check_limits(&self, node: &str) {
        let limits = self.run(
            node,
            "cat /proc/$(systemctl show --property MainPID --value proreus)/limits",
        );
        for (name, limit) in [("Max core file size", "0"), ("Max open files", "65536")] {
            let line = limits.lines().find_map(|line| line.strip_prefix(name));
            let values: Vec<_> = line.unwrap().split_whitespace().take(2).collect();
            assert_eq!(values, [limit, limit], "{node}: {limits}");
        }
    }

    /// Without reports, the process would not live this long.
    fn check_watchdog_reports(&self, node: &str) {
        let outlived_limit = "test $(ps -o etimes= \
            -p $(systemctl show --property MainPID --value proreus)) -gt 35 && echo yes";
        self.wait_for(node, outlived_limit, "yes");
        self.wait_for(node, WATCHDOG_TIMEOUTS, "0");
    }

    fn check_recovery_from_hang(&self, node: &str) {
        self.run(
            node,
            "kill -STOP $(systemctl show --property MainPID --value proreus)",
        );
        self.refused(node, USE_API);
        self.wait_for(node, USE_API, "ok");
        self.wait_for(node, WATCHDOG_TIMEOUTS, "1");
        // SIGKILL writes no core dump.
        let log = self.run(node, "journalctl --unit proreus --output cat");
        assert!(log.contains("code=killed, status=9/KILL"), "{log}");
    }

    /// Settings that the sandbox does not allow are refused before any change.
    fn check_refused_settings(&self, node: &str) {
        const CONFIG: &str = "/etc/proreus/config.toml";
        let config = self.run(node, &format!("cat {CONFIG}"));
        for (setting, reason) in [
            ("listen = \"127.0.0.1:443\"", "1024"),
            ("metrics_listen = \"127.0.0.1:80\"", "1024"),
            ("saved_list = \"/root/backends\"", "/var/lib/proreus"),
        ] {
            self.run(node, &format!("echo '{setting}' >> {CONFIG}"));
            let error = self.refused(node, "proreus install");
            assert!(error.contains(reason), "{error}");
            self.refused(node, "ls /etc/systemd/system/proreus.service");
            self.run(node, &format!("echo '{}' > {CONFIG}", config.trim()));
        }
    }

    /// Updates the service while the kubeconfig cannot be replaced.
    fn check_failed_update(&self, node: &str) {
        const SERVICE: &str = "cat /etc/systemd/system/proreus.service";
        self.run(
            node,
            "printf '[Service]\nExecStart=/usr/local/bin/proreus\nStateDirectory=proreus\n' \
                > /etc/systemd/system/proreus.service
            systemctl daemon-reload && systemctl start proreus",
        );
        let service = self.run(node, SERVICE);
        let kubelet_conf = self.run(node, KUBELET_CONF);

        self.run(node, &pin("kubelet.conf"));
        let error = self.refused(node, "proreus install");
        self.run(node, "umount /etc/kubernetes/kubelet.conf");
        assert!(error.contains("failed and was undone"), "{error}");
        assert!(error.contains("binary was not restored"), "{error}");
        assert_eq!(self.run(node, SERVICE), service);
        assert_eq!(self.run(node, KUBELET_CONF), kubelet_conf);
        let reload = "systemctl show --property NeedDaemonReload --value proreus";
        assert_eq!(self.run(node, reload).trim(), "no");
        self.run(node, "systemctl is-active proreus");
        self.run(node, "curl --insecure https://127.0.0.1:6543/readyz");
    }

    /// Fails an installation in a way that kubelet cannot be restored either: it
    /// must not lose the service that it still uses.
    fn check_failed_restore(&self, node: &str) {
        let kubelet_conf = self.run(node, KUBELET_CONF);
        self.run(node, &pin("scheduler.conf"));
        let pin_later = format!(
            "(until grep --quiet :6543 /etc/kubernetes/kubelet.conf; do sleep 0.1; done
            {}) & proreus install",
            pin("kubelet.conf")
        );
        let error = self.refused(node, &pin_later);
        self.run(
            node,
            "umount /etc/kubernetes/kubelet.conf /etc/kubernetes/scheduler.conf",
        );
        assert!(error.contains("not everything recovered"), "{error}");
        assert!(error.contains("the service was kept"), "{error}");
        assert!(self.run(node, KUBELET_CONF).contains(":6543"));
        self.run(node, "systemctl is-active proreus");

        // The record of the original address is still there.
        self.run(node, "proreus uninstall");
        assert_eq!(self.run(node, KUBELET_CONF), kubelet_conf);
    }

    /// Checks what the sandbox could break without stopping the proxy.
    fn check_proxy_in_sandbox(&self, node: &str) {
        // The first start was before the takeover.
        let warnings = self.run(node, "journalctl --unit proreus --priority warning");
        assert!(warnings.contains("kubelet bypasses proreus"), "{warnings}");
        for failure in [
            "cannot list this node's addresses",
            "cannot write the saved list",
        ] {
            assert!(!warnings.contains(failure), "{warnings}");
        }
        self.wait_for(node, "grep --count :6443 /var/lib/proreus/backends", "1");

        // Now the takeover is in place, and there is a saved list to read.
        self.run(node, "systemctl restart proreus");
        let log = "journalctl _SYSTEMD_INVOCATION_ID=$(systemctl show \
            --property InvocationID --value proreus)";
        let received = format!("{log} | grep --count 'received the API server list'");
        self.wait_for(node, &received, "1");
        let log = self.run(node, log);
        for failure in ["bypasses proreus", "cannot read the saved list"] {
            assert!(!log.contains(failure), "{log}");
        }
    }

    /// Replaces kubelet's certificate file in the same way as kubelet does.
    fn check_certificate_rotation(&self, node: &str) {
        let loaded = "journalctl --unit proreus | grep --count 'loaded credentials'";
        // At the start, and after the takeover changed the kubeconfig.
        self.wait_for(node, loaded, "2");
        self.run(
            node,
            "cd /var/lib/kubelet/pki
            cp --preserve kubelet-client-current.pem rotated.pem && echo >> rotated.pem
            ln --symbolic rotated.pem new.pem && mv --no-target-directory new.pem kubelet-client-current.pem",
        );
        self.wait_for(node, loaded, "3");
    }

    /// Waits until all of the program's API server connections go to `address`.
    fn wait_for_connections(&self, node: &str, program: &str, address: &str) {
        let script = format!(
            "ss -Htnp state established | grep '\"{program}\"' | awk '{{print $4}}' \
                | grep -E ':(6443|6543)$' | sort --unique"
        );
        self.wait_for(node, &script, address);
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        self.delete();
    }
}

#[test]
#[ignore = "needs kind"]
fn installs_switches_and_uninstalls() {
    const PROREUS: &str = "127.0.0.1:6543";
    let cluster = Cluster::create();
    let kubelet_confs = NODES.map(|node| cluster.run(node, KUBELET_CONF));
    let kube_proxy_config = cluster.run(CONTROL_PLANE, KUBE_PROXY_CONFIG);

    for node in NODES {
        cluster.copy_binary(node);
        // systemd-tmpfiles does this at boot, but kind turns it off.
        cluster.run(node, "mkdir -p /run/user");
    }
    cluster.run(CONTROL_PLANE, "proreus install");
    let error = cluster.refused(CONTROL_PLANE, "proreus enable kube-proxy");
    assert!(error.contains(WORKER), "{error}");
    cluster.run(WORKER, "proreus install");
    for node in NODES {
        cluster.wait_for_connections(node, "kubelet", PROREUS);
    }
    for program in ["kube-scheduler", "kube-controller"] {
        cluster.wait_for_connections(CONTROL_PLANE, program, PROREUS);
    }

    for node in NODES {
        cluster.check_sandbox(node);
        cluster.check_certificate_rotation(node);
        cluster.check_proxy_in_sandbox(node);
    }
    for node in NODES {
        cluster.check_limits(node);
        cluster.check_watchdog_reports(node);
    }
    cluster.check_recovery_from_hang(WORKER);
    cluster.check_recovery_from_crashes(WORKER);
    cluster.wait_for(CONTROL_PLANE, READY_NODES, "2");

    cluster.run(CONTROL_PLANE, "proreus enable kube-proxy");
    for node in NODES {
        cluster.wait_for_connections(node, "kube-proxy", PROREUS);
        let error = cluster.refused(node, "proreus uninstall");
        assert!(error.contains("disable kube-proxy"), "{error}");
    }

    cluster.run(CONTROL_PLANE, "proreus disable kube-proxy");
    assert_eq!(
        cluster.run(CONTROL_PLANE, KUBE_PROXY_CONFIG),
        kube_proxy_config
    );
    for (node, kubelet_conf) in NODES.into_iter().zip(kubelet_confs) {
        cluster.run(node, "proreus uninstall");
        assert_eq!(cluster.run(node, KUBELET_CONF), kubelet_conf);
        cluster.refused(node, "systemctl is-active proreus");
    }
    cluster.check_refused_settings(WORKER);
    cluster.check_failed_update(WORKER);
    cluster.check_failed_restore(CONTROL_PLANE);
    cluster.wait_for(CONTROL_PLANE, READY_NODES, "2");
}
