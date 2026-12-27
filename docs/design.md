# Proreus design

This document describes the current design of Proreus, and the reasons for it. What was tested and measured is in [Test and performance results](results.md). Terms are defined in [GLOSSARY.md](../GLOSSARY.md).

## Problem

In a kubeadm cluster without an external load balancer, the kubelet of a worker node usually knows a single API address. When the CP node behind it fails, the worker loses the API even though other CP nodes still work. Talos, k3s/RKE2, k0s and Kubespray each have a built-in answer, tied to their own distribution or installer. [local-apiserver-lb](https://github.com/cooloo9871/local-apiserver-lb) (Go, Apache-2.0) is a separate component for kubeadm workers, with an architecture very close to this one. Proreus is an implementation in Rust that k8smos maintains itself, and uses local-apiserver-lb as its [performance reference](results.md#local-apiserver-lb): latency, CPU and memory use should be no worse, and low CPU and memory use is the main goal.

The goal is to give kubeadm nodes the built-in API server HA and load balancing that RKE2 agents and Talos KubePrism have. RKE2 separates the address for joining from the address for daily use: the agent writes its own kubeconfig, which points at `127.0.0.1`. kubeadm uses one address all the way:

```text
controlPlaneEndpoint → cluster-info → bootstrap-kubelet.conf → kubelet.conf
```

So besides balancing load locally, Proreus also has to change the address in `kubelet.conf` to the local endpoint.

Where a reliable HA load balancer already exists, Proreus helps less: mainly, nodes no longer depend on that load balancer or the network to it.

## Scope

The first version includes:

- All nodes of a kubeadm cluster (CP and worker nodes), running as a systemd service, see [ADR-0004](./adr/0004-all-nodes-dedicated-port.md)
- HA and load balancing from nodes to kube-apiserver
- Automatic takeover of kubelet, and of kube-controller-manager and kube-scheduler on CP nodes
- A command that switches kube-proxy

It does not include:

- An entry point for external `kubectl`, CI or joining nodes; these keep using the cluster endpoint (a router, load balancer, VIP or DNS)
- Automatic configuration of Cilium (documentation only)
- A direct upgrade from version 0.1.0-rc.1
- A command that generates the discovery file
- IPv6 and dual-stack clusters, although AAAA records of seeds are used
- DNS SRV, a static Pod mode, deb/rpm packages, issuing or rotating dedicated certificates

## Architecture

```text
              every CP node / worker node
 kubelet ────┐
 kube-proxy ─┼─> 127.0.0.1:6543 (proreus) ══ TLS passthrough ══> CP node 1..N :6443
 Cilium ─────┘            │
                          ├── GET /readyz (separate HTTPS connection) ──> every backend
                          └── watch EndpointSlice ──────────────────────> any healthy backend
```

- Forwarding: L4 passthrough, see [ADR-0001](./adr/0001-l4-passthrough.md)
- Technology: Rust, `tokio` and `kube-rs`, see [ADR-0003](./adr/0003-tokio-over-pingora.md)
- Listens on `127.0.0.1:6543`. This can be changed, but must be the same on all nodes of a cluster, because kube-proxy and Cilium share one configuration.
- Forwarding and the takeover are separate: forwarding never changes a node or the cluster, all such changes come from a command. [CONTRIBUTING.md](../CONTRIBUTING.md#design-and-tests) describes how the code follows this.
- The core does not depend on systemd: logs go to stdout, the configuration comes from a file or arguments, and the [watchdog](#restarting) is optional.

## Backend list

1. At startup, read the saved list and the seeds. A seed is an IP or a host name; all A and AAAA records of a name are used.
2. Once there are usable credentials, watch the `default/kubernetes` EndpointSlice, which is authoritative from then on.
3. Write every update to the saved list.
4. When the watch breaks or the list becomes empty, keep the last usable list.
5. While no known backend is healthy, resolve the seeds again, at most every 30 seconds once an address is found, and check what they resolve to. This does not change the backend list. A backend found this way is treated like a healthy removed backend once it has passed its health checks, and is not used before.

The list can be wrong, and the watch that would correct it goes through Proreus itself. If only dead backends were used, the correction would never arrive, and the node would stay cut off until Proreus restarts. This is why healthy removed backends stay in use, see [Choosing backends](#choosing-backends-and-cutting-connections), and why the seeds are the last way back.

The ClusterIP of the `kubernetes` Service is not used, because it needs kube-proxy or Cilium to work first.

## Credentials and permissions

The path of a kubeconfig sets the identity. Both options use the same code:

| Option | Advantage | Cost |
|---|---|---|
| `kubelet.conf` (default) | Rotated automatically, nothing to issue | The audit log cannot tell Proreus from kubelet |
| A dedicated kubeconfig | Fewer permissions, clear audit log | The user issues and rotates it |

- Only the CA and the client certificate are used. **`server` is ignored**: after the takeover it points back at Proreus.
- Certificate files must be loaded again when they change. `kube-rs` does not do this (according to the source code), so the client is rebuilt.
- Both options need RBAC that allows list and watch on the `kubernetes` EndpointSlice in the `default` namespace only. kubelet does not have this permission by default. `proreus install` adds it for all nodes when it runs on a CP node, see [Installing and removing](#installing-and-removing).
- While kube-proxy is switched, all nodes may also read the ConfigMap that Proreus creates for it, see [kube-proxy](#kube-proxy). It contains no secrets.
- The [check for a reset](#noticing-a-reset) always uses `kubelet.conf`, because it needs kubelet's permission to read the Pods of its own node.
- Issuing a dedicated certificate automatically is left for later: a worker would need a certificate signing request, its approval and its own renewal. As long as Proreus runs as root, it would also protect little, because root can read kubelet's certificate anyway, also in the [sandbox](#sandbox).
- Until the credentials and RBAC are in place, forwarding goes on with the seeds or the saved list.

## Sandbox

The service runs as root, because only root can read kubelet's credentials, but systemd removes what the proxy does not need, see [ADR-0005](./adr/0005-sandboxed-root-with-kubelet-credentials.md). The commands that an administrator runs are not limited.

| Option | Reason |
|---|---|
| `CapabilityBoundingSet=`, `NoNewPrivileges=` | No capabilities, and no way to get them back |
| `ReadOnlyPaths=/` | Only the state directory `/var/lib/proreus` stays writable. `ProtectSystem=strict` is not enough: it leaves `/root` and `/home` writable |
| `PrivateDevices=` | Root could otherwise write to the disks without any capability |
| `InaccessiblePaths=` for `/dev` | `PrivateDevices=` keeps these directories of the host, such as shared memory and terminals |
| `InaccessiblePaths=` for later mounts | Containers, volumes (also where CSI drivers stage them), the images that containerd unpacks in `/var/lib/containerd`, and the runtime directories of users are mounted after Proreus starts, and such mounts are not read-only. A changed file in a privileged container, or in the runtime directory of root, would be a way out |
| `RestrictAddressFamilies=` | A read-only file system does not prevent connecting to a Unix socket, and systemd, D-Bus and containerd obey root there. The [watchdog](#restarting) works without an exception. Netlink is needed to list the addresses of the node |
| `LimitCORE=0`, `WatchdogSignal=SIGKILL` | A core dump would write the private key of kubelet's certificate to the disk. By default, the watchdog ends a process with `SIGABRT`, which causes one. `LimitCORE=0` also covers crashes. If the kernel passes core dumps to a program, that program has to respect the limit, as `systemd-coredump` does |
| `SystemCallArchitectures=` | 32-bit system calls would avoid the limit on sockets |
| `SystemCallFilter=` | io_uring would avoid it too: it can create sockets without the system call that is limited. Proreus does not use it. The calls fail with `EPERM` instead of ending the process |

All options exist in systemd 249. An older version ignores the ones that it does not know.

`MountFlags=private` would keep all later mounts out, but also the unmounts: Proreus would hold on to disks that the host has unmounted, until its next start.

What remains possible:

- **A compromised proxy can still read kubelet's credentials** and act as this node. It can read all other files of root as well. On a CP node, these include `admin.conf`, `controller-manager.conf` and the private key of the cluster CA, which give full control of the cluster. [ADR-0005](./adr/0005-sandboxed-root-with-kubelet-credentials.md#why-the-first-version-accepts-the-risk-on-cp-nodes) explains why the first version accepts this.
- Other file systems that are mounted while Proreus runs are writable until its next start. This includes the containers of a runtime other than containerd, if it mounts them elsewhere, and the volumes of Pods if `/var/lib/kubelet/pods` or `/var/lib/kubelet/plugins` did not exist when Proreus started. A missing directory cannot be hidden.
- It can send signals to other processes of root, and access those that have no capabilities either, such as some containers.
- It can send datagrams to Unix sockets, see [Restarting](#restarting). For systemd, these are the log and the notifications: it can write false log lines there, and change what systemd knows about its own service, but not give commands. D-Bus and containerd take commands on stream sockets only, which stay out of reach. **Datagram sockets of other programs on the node can still be reached**, and what they accept was not examined.

## Restarting

Without Proreus, a node has no API access, so systemd starts it again whenever it stops, unless an administrator stopped it:

- **After a crash**: 1 second later, without a limit (`StartLimitIntervalSec=0`). By default, systemd gives up after 5 starts within 10 seconds, and the node would stay cut off after the cause is gone.
- **After a hang**: a watchdog ends Proreus when it has not reported for 30 seconds (`WatchdogSec=30`). Proreus reports every 10 seconds, so that one report may fail. It ends a hanging process with `SIGKILL`, see [Sandbox](#sandbox).

The reports come from the same task that accepts connections and checks health, so they stop when something blocks that task. A part of it that only waits forever is not noticed. They say nothing about the backends: a restart would not repair an API server, but would cut the connections that [fail-open](#choosing-backends-and-cutting-connections) keeps. Without `WATCHDOG_USEC` and `NOTIFY_SOCKET`, which systemd sets, or when `WATCHDOG_PID` names another process, Proreus does not report.

A lack of file descriptors must not look like a hang, because the restart would cut all connections:

- Proreus connects to the watchdog when it starts, and keeps this connection. It only opens a new one when sending fails, after closing the old one, so that it can use the same file descriptors.
- `LimitNOFILE=65536` makes a lack unlikely. Each forwarded connection uses two, and the usual limit of 1024 would be reached at about 500 connections.

systemd receives the reports on a Unix socket, but the [sandbox](#sandbox) still does not allow creating one. `RestrictAddressFamilies=` limits `socket()`, but not `socketpair()`, which creates two sockets that are connected to each other. Linux lets such a datagram socket connect to another one, and the notifications of systemd use datagrams. The sockets on which systemd, D-Bus and containerd take commands use streams, and a stream socket from a pair cannot be connected again. This says nothing about other programs, which may listen for datagrams. Two alternatives are worse:

- Allowing `AF_UNIX` and hiding the sockets that take commands: a list of them is never complete, and those in the abstract namespace have no path to hide.
- `OpenFile=`, with which systemd passes a connected socket on: it needs systemd 253.

## Health check

| Item | Value |
|---|---|
| Request | `GET /readyz`, verified against the cluster CA |
| Interval | 5 seconds by default, with random jitter |
| Timeout | 3 seconds |
| Becomes unhealthy | After 3 failures in a row |
| Becomes healthy | After 2 successes in a row |

- At startup, all backends count as healthy, without waiting for the first check. So does a backend that is added to the list later.
- Checks use the credentials if there are any, and are anonymous otherwise. A 401 or 403 answer counts as healthy.
- While no known backend is healthy, the interval drops to 1 second (also with jitter), to recover faster. A shorter configured interval stays as it is.
- While etcd hangs, `/readyz` takes [2](results.md#in-the-lab) to [4 seconds](results.md#in-kind) to answer. A check that times out after the TLS handshake therefore counts as "not ready", not as "no response": the API server is alive, only slow.
- A failure is detected after 10 to 25 seconds, depending on whether the checks are refused or time out. With a longer interval, it takes 2 to 3 intervals, plus up to 9 seconds if the checks time out.
- The EndpointSlice alone is not enough: after an API server dies, it is only removed when its lease expires, 15 seconds by default.

## Choosing backends and cutting connections

Backends are chosen in this order:

1. Healthy backends in the list, as described below for each kind of node
2. Healthy removed backends
3. Unhealthy backends in the list (fail-open)

The rules in detail:

- **Worker node**: each new connection goes to the healthy backend with the fewest connections from this node, at random between equals. Always taking the first one would make all nodes [gather on one backend](results.md#tests-of-the-architecture-with-local-apiserver-lb).
- **CP node**: the local backend (whose address belongs to this node) comes first. While it is unhealthy, the rules for workers apply. Once it recovers, new connections return to it; connections that moved elsewhere are not cut.
  - This keeps the rule that kubelet, controller-manager and scheduler must not be newer than the API server: during an upgrade, the API servers of other CP nodes may be older. The rule can only be broken briefly when the local API server fails in the middle of an upgrade, which we accept.
- When connecting fails, try the next backend at once, without waiting for a health check. This does not count as a health check failure.
- An unhealthy backend gets no new connections. What happens to its existing ones depends on the cause:
  - **No response** (connection refused, or no TLS handshake before the timeout): cut them at once, so that node clients reconnect.
  - **Not ready** (`/readyz` fails, or does not answer in time after the TLS handshake): keep them, and cut them if the backend has not recovered after 15 seconds. This avoids mass reconnects while an API server is [briefly unstable](results.md#in-kind). It must not take longer: a node that hangs on such a backend becomes `NotReady` about 50 seconds after its last heartbeat.
- A backend that leaves the list gets no new connections as long as a healthy one in the list can be reached. It is dropped, and its existing connections are cut, once it has been gone for 30 seconds and a healthy backend in the list has passed its latest health check since it was listed. Counting as healthy is not enough: a dead backend may only be noticed after the 30 seconds. This also applies to unhealthy removed backends, because nothing better is known yet.
- The 30 seconds are there so that a brief change of the list causes no reconnects: while a CP node recovers, the EndpointSlice can [miss backends that still work](results.md#tests-of-the-architecture-with-local-apiserver-lb). Health checks go on until the backend is dropped, so that connections to a dead backend are still cut at once. Without them, they [hung for 30 seconds](results.md#in-the-lab).
- Forwarded connections set `TCP_USER_TIMEOUT` to 30 seconds: a connection is closed when sent data stays unacknowledged for that long. This covers network failures that health checks do not see.
- When no known backend is healthy, fail open: keep forwarding and cut nothing. A CP node still tries its local backend first. Once a backend recovers, connections to the ones that are still unhealthy are cut.
- When etcd has no quorum, a CP node that reboots [starts etcd late](results.md#on-flatcar), because kubelet waits for an API server that hangs. Proreus does not handle this case: it only happens while the cluster is down anyway, and refusing connections to an API server that is not ready would make the rules more complex.
- When the cause of a failure changes, the latest health check decides.
- Nodes do not coordinate, so the balance is statistical. With 100 workers, 3 backends and one connection per worker, each backend gets about 33 ± 5.
- Setting `--goaway-chance` on the API servers is recommended, so that connections gradually spread again after a backend recovers.

## Fixed values

Only the interval of the health checks is a setting, because the right value depends on the size of the cluster: with 1,000 nodes and 5 seconds, each backend receives about 200 checks per second, so large clusters should use a longer interval. The other values depend on how the API server, kubelet and TCP behave, which is the same in every cluster, and some combinations would harm it. They are fixed:

| Value | | Reason |
|---|---|---|
| Interval while no known backend is healthy | 1 second | Nothing better can be used until a check succeeds, so finding a backend quickly matters more than the load |
| Timeout of a check | 3 seconds | An API server that works normally answers much faster, so one that takes longer should not get new connections. Longer would delay noticing a backend that does not respond, by three times the difference |
| Failures until unhealthy | 3 | One or two failed checks can be a brief disturbance, and connections may be cut once a backend is unhealthy. Each further check would delay noticing a real failure by an interval |
| Successes until healthy | 2 | A single good answer may be chance while an API server starts or is unstable. More would keep a backend that works out of use |
| Limit for connecting | 2 seconds | Connecting normally takes milliseconds, and Linux repeats a lost first packet after 1 second, so one loss is tolerated. A node client waits this long for each dead backend that is tried |
| Unacknowledged data (`TCP_USER_TIMEOUT`) | 30 seconds | Longer than health checks need to notice a failure with the default interval, so that it only acts when they do not see it |
| Connections stay on a backend that is not ready | 15 seconds | Longer than a brief failure of `/readyz`, but with the default interval short enough that nodes do not become `NotReady` |
| Connections stay on a removed backend, at least | 30 seconds | Meant to outlast a brief change of the list while a CP node recovers. How long such a change lasts was not measured |

A longer interval has a price, because the fixed times do not grow with it. From about 10 seconds:

- `TCP_USER_TIMEOUT` can close a connection before the health checks notice the failure.
- A node that hangs on a backend that is not ready can become `NotReady` before its connections are cut.

The last two values are explained in [Choosing backends](#choosing-backends-and-cutting-connections). A configuration that still contains a removed setting is rejected, like any unknown setting, so that nobody relies on a value that has no effect.

Tests pass shorter times to the proxy directly, not through the configuration.

## Threads and copying

- Proreus runs on one thread, which the system may move between CPUs. A connection pauses after each 256 KiB buffer that it copies, so that a download does not delay all others. During downloads, this gives a [lower latency than 4 threads](results.md#threads) without pauses. More threads would only speed up bulk transfer, so there is no setting for them.
- Data is copied through the process. `splice` avoids this and is [clearly better at bulk transfer](results.md#haproxy), but node clients rarely transfer much.

## Takeover

In the kubeconfigs below, `server` becomes `https://127.0.0.1:6543` and `tls-server-name` becomes `kubernetes`. [No certificate has to be issued again](results.md#tests-of-the-architecture-with-local-apiserver-lb).

- All nodes: `kubelet.conf`
- CP nodes: also `controller-manager.conf` and `scheduler.conf`, so that these components can fail over as well when the local API server is down. `admin.conf` is left alone: administrators use it, and often copy it to other machines.

Notes:

- `127.0.0.1` rather than `localhost`: the latter may resolve to `::1` first, and Proreus only listens on `127.0.0.1`. Talos KubePrism changed from `localhost` to `127.0.0.1` for the same reason.
- `tls-server-name` is `kubernetes` because the API server certificates that kubeadm issues contain it by default, but not `127.0.0.1`.
- For new clusters, adding `127.0.0.1` and `localhost` to `certSANs` at `kubeadm init` is recommended. It is not required when only kubelet is taken over.
- There is no takeover through `/etc/hosts`: it can change the IP but not the port, tools such as cloud-init may revert it, and running hostNetwork Pods [do not see the change](results.md#tests-of-the-architecture-with-local-apiserver-lb).

Joining again or a new kubelet bootstrap can undo the takeover at any time. So Proreus checks these files at startup and then every 5 minutes, and reports what it finds, but never changes them by itself:

- It logs each change of state once: a warning when a node client bypasses Proreus or its file cannot be read, and an info message when the file points at the local endpoint again. The [metric](#observability) shows the current state.
- A file is only read again when its modification time has changed, or when it could not be read before, so the check costs next to nothing.
- Files that do not exist are skipped, as on a node that has not joined yet.
- Only the file is checked, not the running process: a node client may not have read a changed file yet.
- The interval is not a setting, because no other value would help more.

An `install` that changes these files also logs the warnings, because the service starts before the takeover. The next check, up to 5 minutes later, reports that the takeover is in place.

On CP nodes, the same check also finds out whether something has reset kube-proxy, see [Noticing a reset](#noticing-a-reset).

## Joining

### Default: take over after joining

1. Run `kubeadm join` as usual (or `kubeadm init` on the first CP node), through the cluster endpoint.
2. `proreus install` takes over and restarts the components, see [Installing and removing](#installing-and-removing).

This works for all clusters and both kinds of node. kubelet only writes `kubelet.conf` while joining, so it cannot be changed beforehand. The address in `kubeadm join <address>` is only used to fetch `cluster-info`, and does not end up in `kubelet.conf`.

On a CP node, `kubelet.conf` points at the local API server by default. `kubeadm upgrade` only changes it if `server` equals the cluster endpoint (according to the source code), so it [does not undo the takeover](results.md#on-virtual-machines). Renewing the certificates in `controller-manager.conf` and `scheduler.conf` also [keeps their `server`](results.md#in-the-lab).

### New clusters

Proreus can be used from the start, before the CNI plugin is installed:

- **With kube-proxy**: `kubeadm init`, `proreus install`, `proreus enable kube-proxy`, then the CNI plugin.
- **With Cilium instead of kube-proxy**: `kubeadm init --skip-phases=addon/kube-proxy` with `127.0.0.1` in `certSANs`, `proreus install`, then Cilium with the values in [Cilium](#cilium).

Every further node: `kubeadm join`, then `proreus install`.

There is no command that does all of this, because the options of `kubeadm init` and the CNI plugin are the user's choice.

### Optional: workers join with a discovery file

The node uses the local endpoint from the very start. This requires API server certificates that contain `127.0.0.1`, because kubeadm does not keep the `tls-server-name` of the file.

1. An administrator creates the file. All workers share it, and it stays valid as long as the CA does:

   ```bash
   kubectl -n kube-public get configmap cluster-info \
     -o jsonpath='{.data.kubeconfig}' \
     | sed 's#server: .*#server: https://127.0.0.1:6543#' \
     > discovery.yaml
   ```

2. Copy the file to the worker and start Proreus there.
3. Join the cluster:

   ```bash
   kubeadm join \
     --discovery-file /etc/proreus/discovery.yaml \
     --tls-bootstrap-token <token>
   ```

The file contains no secrets, but the worker trusts the CA in it, so it must be delivered over a trusted channel.

Before joining, there is no cluster CA and no certificate: Proreus forwards with the seeds, and health checks are anonymous and do not verify certificates. It switches to full operation by itself after the join. kubelet's own TLS verification is not affected.

### `cluster-info` is not changed

The whole cluster shares it, so it cannot hold a different address for each kind of node. With the local endpoint in it, no node without a running Proreus could join.

## Installing and removing

`install` and `uninstall` add the service, the configuration and the permissions to two smaller commands that can also be used alone: `proreus takeover` is steps 3, 5 and 6 of `install`, and `proreus restore` is steps 1 to 5 of `uninstall`. They use the same code.

Proreus is a single binary. It is not copied: the service runs it from where it is, so put it in its final place first. `proreus install [--seed ADDRESS]...`:

1. Creates `/etc/proreus/config.toml`, unless it exists. An existing one is refused, before anything is changed, if the [sandbox](#sandbox) does not allow its settings: a port below 1024, which needs a capability, or a `saved_list` outside `/var/lib/proreus`.
2. Checks that the port of the local endpoint is free, then installs and starts the systemd service.
3. Checks that kubelet's credentials work through the local endpoint.
4. Checks that they may read the API server list. If this is forbidden on a CP node, it applies `deploy/rbac.yaml` with `/etc/kubernetes/admin.conf`. On a worker, it only prints a warning.
5. Waits up to 3 minutes for each component to run, because a static Pod may start late after joining, and checks that it can use the API through the local endpoint with its own credentials. Nothing has been taken over up to here. Then takes over kubelet, then on a CP node the scheduler and controller-manager, one after the other: record the original address in `/etc/proreus/original`, change the kubeconfig, restart the component, and wait until it works. For kubelet, the node must also renew its Lease, and be `Ready` if it was before. A new cluster without a CNI plugin is not.
6. Records the local endpoint on the Node object, in the annotation `proreus/listen`. `proreus enable kube-proxy` needs it.

"Works" means that the new process keeps one connection to the local endpoint for 10 seconds. `Ready` alone proves nothing, because a node [stays `Ready`](results.md#tests-of-the-architecture-with-local-apiserver-lb) when kubelet bypasses Proreus. A static Pod is restarted by ending its process, after which kubelet starts it again; no container runtime tool is needed.

If a step fails, everything that this run changed is restored: first all files, then the components are restarted. A step that fails does not stop the others, and all failures are reported together. If the service existed before, its previous service file is written back, and it is running and enabled only if it was before. If it was running, it is restarted and checked before the components are restarted.

There is one exception: a service that did not run before is kept, and enabled, while a node client of this node still depends on it, because stopping it would cut off that node client. This is the case if its kubeconfig could not be restored, if an earlier run took it over, or if it is a kube-proxy or Cilium agent that uses Proreus. The service is also kept if this cannot be confirmed, for example because one of the [ConfigMaps](#when-uninstall-and-restore-refuse) that can switch kube-proxy cannot be read, and the message says so.

A service that is kept goes on running, with the service file of this run. The previous file is not put back, because that service did not run and may not work. The configuration and the records of the original addresses are kept too. Once the cause is gone, `proreus install` finishes the work. So does `proreus uninstall`, but it refuses while kube-proxy or another program still uses Proreus.

The binary is not restored: the administrator replaced it before running `install`, which never sees the old one. Running `install` again is safe: it continues an interrupted run, and restarts the service, for example with a new binary.

Install on a CP node first, so that the permissions exist for all nodes, and do CP nodes one at a time. A worker that was installed earlier picks up the list by itself once the permissions exist. Apart from these permissions and the annotation, the installer only changes its own node. Permissions that work already are not touched, so an administrator can also apply or adapt them beforehand.

`proreus uninstall`:

1. Stops without changing anything while kube-proxy is [switched](#when-uninstall-and-restore-refuse) to Proreus, or while kube-proxy or another program such as the Cilium agent is connected to it. It also stops if it cannot find out.
2. Decides which address to restore for each component: the recorded one, or without a record (for example after joining with a discovery file) the address in `cluster-info`.
3. Checks that every component can use that address with its own credentials. If not, it stops without changing anything.
4. Restores only `server` and `tls-server-name`, and restarts the components in the same way as `install`.
5. Removes the annotation and `/etc/proreus/original` once all components work again. If one does not, Proreus keeps running, and the command can be run again.
6. Removes the service and `/var/lib/proreus`. The configuration file, the binary and the permissions in the cluster stay.

The original addresses are not recorded in `/var/lib/proreus`, because the service can write there: a compromised proxy could forge them, or put a symbolic link in their place, which the commands would follow as root and outside the [sandbox](#sandbox). `/etc/proreus` is read-only for the service, and lasts as long as the kubeconfigs in `/etc/kubernetes`. Version 0.1.0-rc.1 did use `/var/lib/proreus/original`. Those records are ignored, so the nodes that it took over get the address in `cluster-info`.

Without seeds, `install` uses the original address in `kubelet.conf` (the cluster endpoint on workers, usually the local API server on CP nodes), until the EndpointSlice provides the real list, and again while no known backend is healthy. Seeds that resolve to loopback are always rejected.

### Deploying without `install`

`install` is only a convenience. With the binary, the configuration file and the systemd service in place, Proreus must simply work. [deploy/proreus.service](../deploy/proreus.service) is an example service, including the [sandbox](#sandbox). This does not include the permissions: apply `deploy/rbac.yaml` once per cluster. After joining, `proreus takeover` does the rest. It only needs a running Proreus and `/etc/proreus/config.toml`, and never changes the service or the permissions. A node that joined with a [discovery file](#optional-workers-join-with-a-discovery-file) needs it too, for the annotation. This covers:

- **Ignition / cloud-init**: write the files and enable the service at boot. Join the cluster after Proreus has started, and only once: with Ignition, a service does this, which is skipped when `kubelet.conf` already exists; cloud-init runs its commands only at the first boot. See the [examples](how-to/provision.md).
- **Cluster API**: workers and CP nodes already have separate configurations. Deploy Proreus with `files` in `KubeadmConfigTemplate` (workers) and `KubeadmControlPlane` (CP nodes), start it in `preKubeadmCommands`, and run `proreus takeover` in `postKubeadmCommands`. See the [example](how-to/cluster-api.md).
- **Images** (such as ParticleOS): include Proreus at build time.

### Supported operating systems

There is no fixed list. The requirements are systemd 249 or later, a distribution that can run a [supported version of Kubernetes](reference/support.md), a place for the binary, and a writable `kubelet.conf`. The path of the binary can be changed: Flatcar, for example, has a read-only `/usr` and needs `/opt/bin`. Proreus was tested on [Debian](results.md#on-virtual-machines), [Flatcar](results.md#on-flatcar) and [Fedora](results.md#provisioning-with-the-examples).

Talos (which has KubePrism) and Bottlerocket are not supported.

## Recommendations for the cluster endpoint

Proreus does not set `controlPlaneEndpoint`; it only gives recommendations. It is the entry point for joining and for external access, and **must not be the local endpoint**.

| Environment | Recommendation |
|---|---|
| Internal DNS | A name that DNS points at the CP nodes or a load balancer |
| No DNS, but a VIP or load balancer | Its IP can be used directly |
| Neither | A name that administrators point at the real IP of any CP node, in `/etc/hosts` on each node |

Using the IP of one CP node directly is not recommended: once that node is removed, new nodes can hardly join.

For the name:

- Use `kube-apiserver.<cluster>.<domain>`, one name per cluster, such as `kube-apiserver.prod.example.com`. Without a domain, use `kube-apiserver.<cluster>.internal`.
- Do not use just `kube-apiserver`: the names of several clusters would collide.
- Do not use `kubernetes.default.svc`: `/etc/hosts` also affects hostNetwork Pods.
- Do not use `.local`, which is reserved for mDNS.

## Other components

kube-proxy and Cilium share one configuration across the cluster, so they can only be switched once **all nodes**, including CP nodes, have Proreus. After that, a new node only works once it has Proreus too: until then, its kube-proxy or Cilium agent [fails and tries again](results.md#in-kind).

### kube-proxy

kubeadm has no setting for the address of kube-proxy, and writes its own `kube-proxy` ConfigMap again at every upgrade. So Proreus does not change that ConfigMap, see [ADR-0006](./adr/0006-own-configmap-for-kube-proxy.md). It creates these objects in the namespace `kube-system`:

- The ConfigMap `proreus-kube-proxy`: a copy of kubeadm's kubeconfig for kube-proxy, with the local endpoint and `tls-server-name: kubernetes`.
- A Role and a RoleBinding with the same name ([deploy/kube-proxy-rbac.yaml](../deploy/kube-proxy-rbac.yaml)), so that all nodes may read this one ConfigMap.

A [patch](../deploy/kubeadm-patches/kubeproxydaemonset+strategic.json) makes the DaemonSet take the kubeconfig from there, and everything else from kubeadm's ConfigMap as before.

`proreus enable kube-proxy`, run once on a CP node:

1. Checks that every node has the annotation `proreus/listen` with the same address, and that no node has stopped responding.
2. Removes the annotation `proreus/switched` from the ConfigMap, if it exists from an earlier run.
3. Creates or updates the objects, then patches the DaemonSet, which restarts kube-proxy node by node. The patch also sets an annotation on the Pods with a hash of the kubeconfig, because kube-proxy only reads it at the start: any change restarts it, not only one of the address.
4. Checks that kube-proxy on this node is connected to Proreus. If not, kube-proxy is switched back.
5. Sets the annotation `proreus/switched`.

If the switch is already complete, it only does the checks, and kube-proxy does not restart.

`proreus disable kube-proxy`:

1. Checks that the original address, which is still in kubeadm's ConfigMap, works. If not, it stops without changing anything.
2. Removes the annotation.
3. Switches the DaemonSet back, and waits until kube-proxy has restarted on all nodes.
4. Deletes the objects, the ConfigMap last. Pods that still use it could not start without it, and as long as it exists, the command knows that it has work left.
5. Reminds the administrator to remove the kubeadm patch from every CP node, also if there was nothing to do.

If kubeadm's ConfigMap or DaemonSet no longer exists, for example because Cilium has replaced kube-proxy, no kube-proxy can be restarted. `disable` then only undoes the patch of a DaemonSet that is left, without waiting for a restart, and deletes the objects. Otherwise `uninstall` could never continue. A DaemonSet without its ConfigMap cannot start new Pods with or without the patch, and the command says so. Pods that still run stay connected to Proreus, and `uninstall` refuses on their nodes until they are gone.

Both can be run again after an interruption.

The annotation means that the switch was completed. If the DaemonSet does not use the ConfigMap then, something has reset it. Without the annotation, `enable` or `disable` is still running, or was interrupted. During a rollout, the nodes that it has not reached yet look the same as after a reset, so nothing else tells the two apart.

`kubeadm upgrade` writes the DaemonSet again, on the CP node that is upgraded last. From Kubernetes 1.37 on, it can apply the same patch with `--patches`, which keeps the switch. kubeadm does not remember the directory, so the patch must be on every CP node and used at every upgrade. Otherwise kube-proxy is reset, and `enable` has to be run again.

Cluster API does not run `kubeadm upgrade`. It only changes the image in the DaemonSet, which [keeps the switch](results.md#cluster-api) without the patch.

#### Noticing a reset

After a reset, kube-proxy still works, but bypasses Proreus. So that somebody notices, every CP node looks for a reset at startup and then every 5 minutes. A node counts as a CP node if it has a `controller-manager.conf`. Workers send no requests for this, because all nodes share the switch. The check uses kubelet's credentials, goes through the local endpoint, and only reads:

1. The ConfigMap `proreus-kube-proxy`. If it does not exist, or does not have the annotation `proreus/switched`, kube-proxy is not switched, or not completely, and the check ends here.
2. The name of this node, and its kube-proxy Pod. Pods that are terminating are ignored. If the Pod does not use the ConfigMap, kube-proxy was reset.

- A reset is only reported when two checks in a row see it, so that a rolling restart causes no warning. The warning therefore usually comes 5 to 10 minutes after the reset.
- Each CP node logs one warning, which names the command to repeat, and one info message when kube-proxy uses Proreus again. The [metric](#observability) changes at the same time.
- Any other error, and a missing Pod, mean that this check cannot tell. Then the previous state is kept, and a reset that was seen once still counts as the first of two. The reason is only logged at the level `debug`.
- A single 403 for the ConfigMap is treated the same way, because an API server that just started can answer 403 for a moment. After two checks in a row with 403, nobody can tell whether kube-proxy is switched: the metric disappears, and a reset that was seen once is forgotten. If there was a state before, one info message says so. It is not a warning, because this is also what normally follows `disable`, which deletes the Role together with the ConfigMap.
- Without the Role or the RoleBinding, a reset cannot be noticed: kubelet may then only read the ConfigMap while a Pod on its node uses it, so it gets 403 exactly after a reset. `enable` creates both again.

#### When `uninstall` and `restore` refuse

They refuse while one of these ConfigMaps points at the local endpoint of this node:

- `proreus-kube-proxy`, also after a reset: the next upgrade with the patch would switch kube-proxy again.
- kubeadm's `kube-proxy`, which version 0.1.0-rc.1 changed. This version does not know the original address then, so `enable` and `disable` refuse too: run `disable` with the old version first.

A failed `install` uses the same rule to decide whether kube-proxy still needs the service.

kubelet's credentials are used to read them. A ConfigMap that does not exist, or that kubelet may not read, counts as not switched: the Role only exists while kube-proxy is switched, and kubelet may only read kubeadm's ConfigMap while a kube-proxy Pod is on its node. An API server that just started can also answer 403 for about a second, so that answer only counts after 3 seconds. After any other error, or if a ConfigMap has no valid kubeconfig, `uninstall` and `restore` refuse as well, and a failed `install` keeps the service.

### Cilium

Set `k8sServiceHost=127.0.0.1` and `k8sServicePort=6543`. There is no command for this, because Cilium is usually installed with Helm, which would overwrite the change. The API server certificates must contain `127.0.0.1`: otherwise the agents [cannot connect](results.md#in-kind), and nodes stay `NotReady`. In an existing cluster, update `certSANs` in `kubeadm-config` and then issue the API server certificates again, one node at a time.

## Observability

Logs go to stdout, as text by default or as JSON with `log_format = "json"`. When stdout is the systemd journal, each line starts with its priority, so that `journalctl -p warning` works.

Prometheus metrics are off by default. With `metrics_listen = "127.0.0.1:6544"`, Proreus serves them at `/metrics`:

| Metric | Meaning |
|---|---|
| `proreus_backend_healthy{backend}` | 1 if the backend passes its health checks, otherwise 0 |
| `proreus_backend_connections{backend}` | Connections that are forwarded to it now |
| `proreus_backend_connect_failures_total{backend}` | Failed attempts to connect to it |
| `proreus_rejected_connections_total` | Connections closed because no backend was reachable |
| `proreus_backend_list_received_timestamp_seconds` | When the cluster last sent the backend list, 0 if it has not since the start. It only sends the list when it changes or when the watch starts again |
| `proreus_takeover_in_place{node_client}` | 1 if the kubeconfig of the node client pointed at the local endpoint at the last check, otherwise 0. Missing if the file does not exist. For `kube-proxy`, only on CP nodes: 0 after a [reset](#noticing-a-reset), and missing if it is not switched or [cannot be read](#noticing-a-reset) |

- The address can be one that other machines reach, so that Prometheus can collect the metrics without an agent on the node. There is no TLS and no login, and the metrics show the addresses of the API servers, so limit who may connect with a firewall.
- Metrics must never affect forwarding: requests are answered one at a time, and when the address is not usable, Proreus logs a warning and tries again every 10 seconds.
- The metrics for each backend only cover the backend list. When every listed backend is unhealthy but connections are not rejected, a removed backend may be in use.
- The format is written without a library, because there are only a few plain numbers. Histograms, such as for latency, would be a reason to use one.

A takeover that is no longer in place, or a reset of kube-proxy, is also logged as a warning, see [Takeover](#takeover).
