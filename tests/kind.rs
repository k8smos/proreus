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

const LOCAL_ENDPOINT: &str = "127.0.0.1:6543";
const KUBELET_CONF: &str = "cat /etc/kubernetes/kubelet.conf";
const KUBE_PROXY_CONFIG: &str = "kubectl get configmap kube-proxy --namespace kube-system \
    --output jsonpath='{.data}'";
/// Runs a command as the service would, in its file system and without capabilities.
/// It does not have the service's limit on sockets.
const IN_SANDBOX: &str = "nsenter --mount --target $(systemctl show --property MainPID --value proreus) \
    setpriv --bounding-set=-all --inh-caps=-all --no-new-privs";
const KUBE_PROXY_TEMPLATE: &str = "kubectl get daemonset kube-proxy --namespace kube-system \
    --output jsonpath='{.spec.template}'";
const KUBE_PROXY_GENERATION: &str = "kubectl get daemonset kube-proxy --namespace kube-system \
    --output jsonpath='{.metadata.generation}'";
const CREATED_BY_ENABLE: &str = "kubectl get configmap,role,rolebinding --namespace kube-system \
    --output name | grep proreus";
const SWITCHED_MARK: &str = "kubectl get configmap proreus-kube-proxy --namespace kube-system \
    --output jsonpath='{.metadata.annotations.proreus/switched}'";
/// What `kubeadm upgrade` does to kube-proxy on the last CP node.
const UPGRADE_KUBE_PROXY: &str = "kubeadm upgrade node phase addon kube-proxy";
const WITH_PATCH: &str = "--patches /root/patches";
const SERVICE: &str = "cat /etc/systemd/system/proreus.service";
/// Where the original addresses are recorded.
const RECORDS: &str = "/etc/proreus/original";
/// Prints `ok` if the proxy forwards to an API server.
const USE_API: &str = "curl --silent --max-time 2 --insecure https://127.0.0.1:6543/readyz";
const WATCHDOG_TIMEOUTS: &str = "journalctl --sync; \
    journalctl --unit proreus | grep --count 'Watchdog timeout'";
const RESET_WARNINGS: &str = "journalctl --sync; journalctl --unit proreus --priority warning \
    | grep --count 'proreus enable kube-proxy'";
const TAKEOVER_METRICS: &str = "curl --silent --fail http://127.0.0.1:6544/metrics \
    | grep '^proreus_takeover_in_place{'";
/// The service looks for a reset when it starts and then every 5 minutes, and needs to
/// see it twice in a row. One more check may fail while the API server is busy.
const RESET_LIMIT: Duration = Duration::from_secs(11 * 60);
const READY_NODES: &str = "kubectl get nodes --no-headers | grep --count ' Ready '";

/// Makes a kubeconfig impossible to replace: nothing can be renamed over a mount.
fn pin(kubeconfig: &str) -> String {
    let path = format!("/etc/kubernetes/{kubeconfig}");
    format!("mount --bind {path} {path}")
}

/// kube-proxy as kubeadm installed it.
struct OriginalKubeProxy {
    address: String,
    config: String,
    template: String,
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
        self.wait_up_to(Duration::from_secs(60), node, script, expected);
    }

    fn wait_up_to(&self, limit: Duration, node: &str, script: &str, expected: &str) {
        let deadline = Instant::now() + limit;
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
            "/etc/proreus/original",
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
        // `install` enables the service, but it was not enabled before.
        self.refused(
            node,
            "systemctl list-dependencies multi-user.target | grep proreus",
        );
    }

    /// A service that was stopped or disabled before a failed update is so afterwards.
    fn check_failed_update_of_stopped_service(&self, node: &str) {
        let state = "systemctl show --property ActiveState,UnitFileState proreus | sort";
        let service = concat!(env!("CARGO_MANIFEST_DIR"), "/deploy/proreus.service");
        self.copy(service, node, "/etc/systemd/system/proreus.service");
        self.run(node, "systemctl daemon-reload && systemctl stop proreus");
        self.run(node, &pin("kubelet.conf"));
        for (command, enabled) in [("enable", "enabled"), ("disable", "disabled")] {
            self.run(node, &format!("systemctl {command} proreus"));
            let error = self.refused(node, "proreus install");
            assert!(error.contains("failed and was undone"), "{error}");
            assert_eq!(
                self.run(node, state),
                format!("ActiveState=inactive\nUnitFileState={enabled}\n")
            );
        }
        self.run(node, "umount /etc/kubernetes/kubelet.conf");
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

        // Now kubelet depends on it from an earlier run.
        self.run(node, "systemctl disable --now proreus");
        let error = self.check_kept_service(node, "scheduler.conf");
        assert!(error.contains("still needed by kubelet"), "{error}");

        // The record of the original address is still there.
        self.run(node, "proreus uninstall");
        assert_eq!(self.run(node, KUBELET_CONF), kubelet_conf);
    }

    /// Runs the part of `kubeadm upgrade` that writes the DaemonSet of kube-proxy.
    fn upgrade_kube_proxy(&self, options: &str) {
        self.run(
            CONTROL_PLANE,
            &format!(
                "{UPGRADE_KUBE_PROXY} {options} && kubectl rollout status daemonset kube-proxy \
                    --namespace kube-system --timeout 2m"
            ),
        );
    }

    fn wait_for_kube_proxy_at(&self, address: &str) {
        for node in NODES {
            self.wait_for_connections(node, "kube-proxy", address);
        }
    }

    fn check_refused_while_switched(&self) {
        for node in NODES {
            for command in ["proreus uninstall", "proreus restore"] {
                let error = self.refused(node, command);
                assert!(error.contains("disable kube-proxy"), "{error}");
                assert!(self.run(node, KUBELET_CONF).contains(LOCAL_ENDPOINT));
            }
        }
    }

    /// Switches kube-proxy, in every way that is supported, and back.
    fn check_kube_proxy(&self) {
        let resolve = format!("getent ahostsv4 {CONTROL_PLANE} | head -1 | cut -d ' ' -f 1");
        let original = OriginalKubeProxy {
            address: format!("{}:6443", self.run(WORKER, &resolve).trim()),
            config: self.run(CONTROL_PLANE, KUBE_PROXY_CONFIG),
            template: self.run(CONTROL_PLANE, KUBE_PROXY_TEMPLATE),
        };
        self.copy_patch();
        self.assert_not_switched(&original);

        self.run(CONTROL_PLANE, "proreus enable kube-proxy");
        self.assert_switched(&original);
        self.check_kube_proxy_permissions();
        self.check_upgrades(&original);
        self.check_interrupted_disable(&original);
        self.check_failed_switch(&original);
        self.check_patch_before_enable(&original);
        self.check_disable_without_kubeadm_objects(&original);
        self.check_old_switch(&original);
    }

    /// Edits kubeadm's ConfigMap of kube-proxy.
    fn edit_kube_proxy_config(&self, sed: &str) {
        self.run(
            CONTROL_PLANE,
            &format!(
                "kubectl get configmap kube-proxy --namespace kube-system --output yaml \
                    | sed '{sed}' | kubectl replace --filename -"
            ),
        );
    }

    /// Version 0.1.0-rc.1 changed kubeadm's ConfigMap.
    fn switch_like_an_old_version(&self) {
        self.edit_kube_proxy_config(&format!(
            "s|server: https://{CONTROL_PLANE}:6443|server: https://{LOCAL_ENDPOINT}|"
        ));
        assert!(
            self.run(CONTROL_PLANE, KUBE_PROXY_CONFIG)
                .contains(LOCAL_ENDPOINT)
        );
    }

    fn undo_old_switch(&self) {
        self.edit_kube_proxy_config(&format!(
            "s|server: https://{LOCAL_ENDPOINT}|server: https://{CONTROL_PLANE}:6443|"
        ));
    }

    /// kube-proxy is not restarted here, so only the ConfigMap shows the switch.
    fn check_old_switch(&self, original: &OriginalKubeProxy) {
        self.switch_like_an_old_version();
        self.check_refused_while_switched();
        let error = self.refused(CONTROL_PLANE, "proreus disable kube-proxy");
        assert!(error.contains("older version"), "{error}");
        self.undo_old_switch();
        self.assert_not_switched(original);
    }

    /// `disable` removes what `enable` created, even if kubeadm's objects are gone.
    fn check_disable_without_kubeadm_objects(&self, original: &OriginalKubeProxy) {
        let run = |script: &str| self.run(CONTROL_PLANE, script);
        let save = |objects: &str, file: &str| {
            run(&format!(
                "kubectl get {objects} --namespace kube-system --output yaml \
                    | sed -e '/^ *uid: /d' -e 's/^\\( *resourceVersion:\\) .*/\\1 \"\"/' > {file}"
            ));
        };
        save(
            "configmap/kube-proxy daemonset/kube-proxy",
            "/root/kubeadm.yaml",
        );
        run("proreus enable kube-proxy");
        save(
            "configmap/proreus-kube-proxy role/proreus-kube-proxy rolebinding/proreus-kube-proxy",
            "/root/proreus.yaml",
        );

        run("kubectl delete configmap kube-proxy --namespace kube-system");
        let output = run("proreus disable kube-proxy");
        assert!(
            output.contains("ConfigMap kube-proxy does not exist"),
            "{output}"
        );
        assert!(output.contains("kubeadm patch"), "{output}");
        self.refused(CONTROL_PLANE, CREATED_BY_ENABLE);
        assert_eq!(run(KUBE_PROXY_TEMPLATE), original.template);

        run("kubectl delete daemonset kube-proxy --namespace kube-system");
        run("kubectl create --filename /root/proreus.yaml");
        for node in NODES {
            self.wait_for_connections(node, "kube-proxy", "");
        }
        self.check_refused_while_switched();
        let output = run("proreus disable kube-proxy");
        assert!(output.contains("kubeadm patch"), "{output}");
        self.refused(CONTROL_PLANE, CREATED_BY_ENABLE);
        self.run(WORKER, "proreus restore");
        self.run(WORKER, "proreus takeover");

        run("kubectl create --filename /root/kubeadm.yaml");
        self.assert_not_switched(original);
    }

    fn copy_patch(&self) {
        const PATCH: &str = "kubeproxydaemonset+strategic.json";
        const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/deploy/kubeadm-patches");
        self.run(CONTROL_PLANE, "mkdir /root/patches");
        self.copy(
            &format!("{DIR}/{PATCH}"),
            CONTROL_PLANE,
            &format!("/root/patches/{PATCH}"),
        );
    }

    fn assert_not_switched(&self, original: &OriginalKubeProxy) {
        self.wait_for_kube_proxy_at(&original.address);
        assert_eq!(self.run(CONTROL_PLANE, KUBE_PROXY_CONFIG), original.config);
        assert_eq!(
            self.run(CONTROL_PLANE, KUBE_PROXY_TEMPLATE),
            original.template
        );
        self.refused(CONTROL_PLANE, CREATED_BY_ENABLE);
    }

    fn assert_switched(&self, original: &OriginalKubeProxy) {
        self.wait_for_kube_proxy_at(LOCAL_ENDPOINT);
        assert_eq!(self.run(CONTROL_PLANE, KUBE_PROXY_CONFIG), original.config);
        assert_eq!(self.run(CONTROL_PLANE, SWITCHED_MARK), "true");
        self.check_refused_while_switched();
    }

    /// An upgrade only keeps the switch with the patch. Both `enable` and the
    /// patch repair a reset.
    fn check_upgrades(&self, original: &OriginalKubeProxy) {
        let run = |script: &str| self.run(CONTROL_PLANE, script);
        self.upgrade_kube_proxy(WITH_PATCH);
        self.assert_switched(original);
        let generation = run(KUBE_PROXY_GENERATION);
        run("kubectl delete role proreus-kube-proxy --namespace kube-system");
        run("proreus enable kube-proxy");
        assert_eq!(run(KUBE_PROXY_GENERATION), generation);
        run("kubectl get role proreus-kube-proxy --namespace kube-system");

        self.upgrade_kube_proxy("");
        self.wait_for_kube_proxy_at(&original.address);
        assert_eq!(run(SWITCHED_MARK), "true");
        self.check_refused_while_switched();
        self.check_reset_warning();
        self.upgrade_kube_proxy(WITH_PATCH);
        self.assert_switched(original);

        self.upgrade_kube_proxy("");
        run("proreus enable kube-proxy");
        self.assert_switched(original);

        // The address stays the same.
        let generation = run(KUBE_PROXY_GENERATION);
        self.edit_kube_proxy_config("s/current-context: default/& # changed/");
        run("proreus enable kube-proxy");
        assert_ne!(run(KUBE_PROXY_GENERATION), generation);
        self.edit_kube_proxy_config("s/ # changed//");
        self.assert_switched(original);
    }

    /// Only the CP node warns about a reset. The worker restarts first, so it would
    /// have warned before the CP node.
    fn check_reset_warning(&self) {
        for node in [WORKER, CONTROL_PLANE] {
            self.wait_for(node, RESET_WARNINGS, "0");
            self.run(
                node,
                "echo 'metrics_listen = \"127.0.0.1:6544\"' >> /etc/proreus/config.toml
                systemctl restart proreus",
            );
        }
        self.wait_up_to(RESET_LIMIT, CONTROL_PLANE, RESET_WARNINGS, "1");
        let metrics = self.run(CONTROL_PLANE, TAKEOVER_METRICS);
        assert!(metrics.contains("\"kube-proxy\"} 0"), "{metrics}");
        self.wait_for(WORKER, RESET_WARNINGS, "0");
        let metrics = self.run(WORKER, TAKEOVER_METRICS);
        assert_eq!(
            metrics.trim(),
            "proreus_takeover_in_place{node_client=\"kubelet\"} 1"
        );
        for node in NODES {
            self.run(
                node,
                "sed -i '/^metrics_listen/d' /etc/proreus/config.toml && systemctl restart proreus",
            );
            self.wait_for(node, USE_API, "ok");
        }
    }

    fn check_interrupted_disable(&self, original: &OriginalKubeProxy) {
        let run = |script: &str| self.run(CONTROL_PLANE, script);
        run(&format!(
            "proreus disable kube-proxy & while test \"$({SWITCHED_MARK})\"; do sleep 0.1; done
            kill $!"
        ));
        self.check_refused_while_switched();
        let output = run("proreus disable kube-proxy");
        assert!(output.contains("kubeadm patch"), "{output}");
        self.assert_not_switched(original);
        let output = run("proreus disable kube-proxy");
        assert!(output.contains("does not use proreus"), "{output}");
        assert!(output.contains("kubeadm patch"), "{output}");
    }

    /// In a cluster that was created with the patch, kube-proxy waits for `enable`.
    fn check_patch_before_enable(&self, original: &OriginalKubeProxy) {
        self.run(CONTROL_PLANE, &format!("{UPGRADE_KUBE_PROXY} {WITH_PATCH}"));
        self.run(CONTROL_PLANE, "proreus enable kube-proxy");
        self.assert_switched(original);
        self.run(CONTROL_PLANE, "proreus disable kube-proxy");
        self.assert_not_switched(original);
    }

    /// Nodes may only read this ConfigMap, even if no Pod on them uses it.
    fn check_kube_proxy_permissions(&self) {
        let can = |verb: &str, name: &str| {
            let script = format!(
                "kubectl auth can-i {verb} configmaps/{name} --namespace kube-system \
                    --as system:node:other --as-group system:nodes"
            );
            let output = self.try_run(CONTROL_PLANE, &script);
            // A reason can follow.
            let answer = str::from_utf8(&output.stdout).unwrap();
            assert!(
                ["yes", "no"].iter().any(|word| answer.starts_with(word)),
                "{output:?}"
            );
            answer.starts_with("yes")
        };
        assert!(can("get", "proreus-kube-proxy"));
        for verb in ["list", "watch", "update", "patch", "delete"] {
            assert!(!can(verb, "proreus-kube-proxy"), "{verb}");
        }
        assert!(!can("get", "kube-proxy"));
    }

    /// Makes kube-proxy bypass proreus although it was switched.
    fn check_failed_switch(&self, original: &OriginalKubeProxy) {
        let error = self.refused(
            CONTROL_PLANE,
            &format!(
                "(until kubectl get configmap proreus-kube-proxy --namespace kube-system; do :; done
                kubectl get configmap proreus-kube-proxy --namespace kube-system --output yaml \
                    | sed 's|https://{LOCAL_ENDPOINT}|https://{}|' \
                    | kubectl replace --filename -) > /dev/null 2>&1 &
                proreus enable kube-proxy",
                original.address
            ),
        );
        assert!(error.contains("not connected to proreus"), "{error}");
        assert!(error.contains("was switched back"), "{error}");
        self.assert_not_switched(original);
    }

    /// Nobody can tell whether kube-proxy depends on the service, so it is kept.
    fn check_unclear_dependents(&self, node: &str) {
        let rbac = concat!(env!("CARGO_MANIFEST_DIR"), "/deploy/kube-proxy-rbac.yaml");
        self.copy(rbac, CONTROL_PLANE, "/root/kube-proxy-rbac.yaml");
        self.run(
            CONTROL_PLANE,
            "kubectl apply --filename /root/kube-proxy-rbac.yaml
            kubectl create configmap proreus-kube-proxy --namespace kube-system \
                --from-literal 'kubeconfig.conf=clusters: []'",
        );
        let error = self.check_kept_service(node, "kubelet.conf");
        assert!(
            error.contains("cannot be confirmed whether it is still needed by kube-proxy"),
            "{error}"
        );
        assert!(!error.contains("because it is still needed by"), "{error}");
        self.run(
            CONTROL_PLANE,
            "kubectl delete configmap,role,rolebinding proreus-kube-proxy --namespace kube-system",
        );

        self.switch_like_an_old_version();
        self.run(node, "systemctl disable --now proreus");
        let error = self.check_kept_service(node, "kubelet.conf");
        assert!(
            error.contains("still needed by kube-proxy") && !error.contains("cannot be confirmed"),
            "{error}"
        );
        self.undo_old_switch();
        self.run(node, "proreus uninstall");
    }

    /// Fails to update a service that does not run, but that has to be kept. The new
    /// service goes on as it is, because the old one may not work. Returns the error.
    fn check_kept_service(&self, node: &str, pinned: &str) -> String {
        const PREVIOUS: &str = "# The previous file";
        let starts = || {
            let log = "journalctl --sync && journalctl --unit proreus --output cat";
            let log = self.run(node, log);
            let started = |line: &&str| line.starts_with("Started proreus.service");
            log.lines().filter(started).count()
        };
        self.run(
            node,
            &format!(
                "echo '{PREVIOUS}' >> /etc/systemd/system/proreus.service
                systemctl daemon-reload"
            ),
        );
        let starts_before = starts();
        self.run(node, &pin(pinned));
        let error = self.refused(node, "proreus install");
        self.run(node, &format!("umount /etc/kubernetes/{pinned}"));
        assert!(error.contains("the service was kept"), "{error}");
        assert!(!self.run(node, SERVICE).contains(PREVIOUS));
        assert_eq!(starts(), starts_before + 1, "it was restarted");
        self.run(
            node,
            "systemctl is-active proreus && systemctl is-enabled proreus",
        );
        error
    }

    /// Deploys proreus without `install`: only the files, the service and the permissions.
    fn deploy_files(&self) {
        const DEPLOY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/deploy");
        for node in NODES {
            self.run(
                node,
                &format!(
                    "systemctl disable --now proreus
                    rm -rf /etc/proreus /var/lib/proreus && mkdir /etc/proreus
                    echo 'seeds = [\"{CONTROL_PLANE}\"]' > /etc/proreus/config.toml"
                ),
            );
            let service = format!("{DEPLOY}/proreus.service");
            self.copy(&service, node, "/etc/systemd/system/proreus.service");
            self.run(
                node,
                "systemctl daemon-reload && systemctl enable --now proreus",
            );
        }
        let rbac = format!("{DEPLOY}/rbac.yaml");
        self.copy(&rbac, CONTROL_PLANE, "/root/rbac.yaml");
        self.run(
            CONTROL_PLANE,
            "kubectl delete role,rolebinding proreus && kubectl apply --filename /root/rbac.yaml",
        );
    }

    /// `takeover` and `restore` with a service that they did not install, and that
    /// tries to misuse the records of the original addresses.
    fn check_takeover_and_restore(&self, node: &str) {
        const FORGED: &str = "server = \"https://forged:6443\"\n";
        const CONFS: &str = "cd /etc/kubernetes && cat kubelet.conf \
            $(ls scheduler.conf controller-manager.conf 2>/dev/null)";
        let mark = format!(
            "kubectl get node {node} --output jsonpath='{{.metadata.annotations.proreus/listen}}'"
        );
        let mark = || self.run(CONTROL_PLANE, &mark);
        let service = self.run(node, SERVICE);
        let confs = self.run(node, CONFS);
        self.run(
            node,
            &format!("mkdir /root/planted && printf '{FORGED}' > /root/planted/kubelet.toml"),
        );
        let plant = if node == WORKER {
            "mkdir /var/lib/proreus/original
            ln -s /root/planted/kubelet.toml /var/lib/proreus/original/kubelet.toml"
        } else {
            "ln -s /root/planted /var/lib/proreus/original"
        };
        self.run(node, &format!("{IN_SANDBOX} sh -c '{plant}'"));

        // A failed takeover is undone, but the service is not touched.
        let last = if node == WORKER {
            "kubelet.conf"
        } else {
            "controller-manager.conf"
        };
        self.run(node, &pin(last));
        let error = self.refused(node, "proreus takeover");
        self.run(node, &format!("umount /etc/kubernetes/{last}"));
        assert!(error.contains("failed and was undone"), "{error}");
        assert_eq!(self.run(node, CONFS), confs);
        assert_eq!(mark(), "");
        self.refused(node, &format!("ls {RECORDS}"));

        // An interrupted takeover continues.
        self.run(
            node,
            "proreus takeover & until grep --quiet :6543 /etc/kubernetes/kubelet.conf; do sleep 0.1; done
            kill $!",
        );
        assert_eq!(mark(), "");
        if node == CONTROL_PLANE {
            // It also waits for a node client that has not started yet.
            self.run(
                node,
                "mv /etc/kubernetes/manifests/kube-scheduler.yaml /root/
                while grep --quiet --no-messages --line-regexp kube-scheduler /proc/[0-9]*/comm
                do sleep 0.1; done
                (sleep 5; mv /root/kube-scheduler.yaml /etc/kubernetes/manifests/) &
                proreus takeover",
            );
            self.wait_for_connections(node, "kube-scheduler", "127.0.0.1:6543");
        }
        for _ in 0..2 {
            self.run(node, "proreus takeover");
            assert_eq!(mark(), "127.0.0.1:6543");
            self.wait_for_connections(node, "kubelet", "127.0.0.1:6543");
        }
        let planted = self.run(node, "cd /root/planted && ls && cat *");
        assert_eq!(planted, format!("kubelet.toml\n{FORGED}"));

        if node == WORKER {
            // Without a trusted record, it gets the cluster endpoint, which is the same here.
            self.run(node, &format!("rm -r {RECORDS}"));
        }
        for _ in 0..2 {
            self.run(node, "proreus restore");
            assert_eq!(self.run(node, CONFS), confs);
            assert_eq!(mark(), "");
        }
        self.refused(node, &format!("ls {RECORDS}"));
        self.run(
            node,
            "systemctl is-active proreus && systemctl is-enabled proreus",
        );
        assert_eq!(self.run(node, SERVICE), service);
        self.wait_for_connections(node, "kubelet", &self.api_server(node));
    }

    /// The address that kubelet uses, as `ip:port`.
    fn api_server(&self, node: &str) -> String {
        let script = "server=$(sed -n 's|.*server: https://||p' /etc/kubernetes/kubelet.conf)
            echo $(getent ahostsv4 ${server%:*} | head -1 | cut -d ' ' -f 1):${server##*:}";
        self.run(node, script).trim().into()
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
    let cluster = Cluster::create();
    let kubelet_confs = NODES.map(|node| cluster.run(node, KUBELET_CONF));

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
        cluster.wait_for_connections(node, "kubelet", LOCAL_ENDPOINT);
    }
    for program in ["kube-scheduler", "kube-controller"] {
        cluster.wait_for_connections(CONTROL_PLANE, program, LOCAL_ENDPOINT);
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

    cluster.check_kube_proxy();
    for (node, kubelet_conf) in NODES.into_iter().zip(kubelet_confs) {
        cluster.run(node, "proreus uninstall");
        assert_eq!(cluster.run(node, KUBELET_CONF), kubelet_conf);
        cluster.refused(node, "systemctl is-active proreus");
        cluster.refused(node, &format!("ls {RECORDS}"));
    }
    cluster.check_refused_settings(WORKER);
    cluster.check_failed_update(WORKER);
    cluster.check_failed_update_of_stopped_service(WORKER);
    cluster.check_unclear_dependents(WORKER);
    cluster.check_failed_restore(CONTROL_PLANE);
    cluster.deploy_files();
    for node in NODES {
        cluster.check_takeover_and_restore(node);
    }
    cluster.wait_for(CONTROL_PLANE, READY_NODES, "2");
}
