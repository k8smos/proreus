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
const SERVICE: &str = "cat /etc/systemd/system/proreus.service";
/// Where the original addresses are recorded.
const RECORDS: &str = "/etc/proreus/original";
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
        self.check_io_uring(node);
    }

    /// io_uring can create Unix sockets without the system call that
    /// `RestrictAddressFamilies=` filters.
    fn check_io_uring(&self, node: &str) {
        const PROBE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/io_uring.pl");
        self.copy(PROBE, node, "/root/io_uring.pl");
        // Otherwise the test would prove nothing.
        let outside = self.run(node, "perl /root/io_uring.pl");
        assert!(outside.contains("io_uring_setup: allowed"), "{outside}");
        assert!(!outside.contains("not permitted"), "{outside}");

        let inside = self.run(
            node,
            "cd /etc/systemd/system
            sed -e 's|^ExecStart=.*|ExecStart=/usr/bin/perl /root/io_uring.pl|' \
                -e 's/^Restart=.*/Type=oneshot/' proreus.service > probe.service
            systemctl daemon-reload && systemctl start probe
            rm probe.service && systemctl daemon-reload
            journalctl --sync && journalctl --unit probe --output cat",
        );
        for call in ["io_uring_setup", "io_uring_enter", "io_uring_register"] {
            let denied = format!("{call}: Operation not permitted");
            assert!(inside.contains(&denied), "{node}: {inside}");
        }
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

    /// Nobody can tell whether kube-proxy depends on the service, so it is kept.
    fn check_unclear_dependents(&self, node: &str) {
        self.run(
            CONTROL_PLANE,
            &format!(
                "printf '{{\"data\":%s}}' \"$({KUBE_PROXY_CONFIG})\" > /root/kube-proxy.json
                kubectl patch configmap kube-proxy --namespace kube-system --type merge \
                    --patch '{{\"data\":{{\"kubeconfig.conf\":\"clusters: []\"}}}}'"
            ),
        );
        let error = self.check_kept_service(node, "kubelet.conf");
        assert!(
            error.contains("cannot be confirmed whether it is still needed by kube-proxy"),
            "{error}"
        );
        assert!(!error.contains("because it is still needed by"), "{error}");
        self.run(
            CONTROL_PLANE,
            "kubectl patch configmap kube-proxy --namespace kube-system --type merge \
                --patch-file /root/kube-proxy.json",
        );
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

    cluster.run(CONTROL_PLANE, "proreus enable kube-proxy");
    for node in NODES {
        cluster.wait_for_connections(node, "kube-proxy", PROREUS);
        for command in ["proreus uninstall", "proreus restore"] {
            let error = cluster.refused(node, command);
            assert!(error.contains("disable kube-proxy"), "{error}");
            assert!(cluster.run(node, KUBELET_CONF).contains(PROREUS));
        }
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
