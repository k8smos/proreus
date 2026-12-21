# Proreus design

Status: the design is settled, and the project is a proof of concept. Forwarding, health checks, backend selection, cutting connections, the EndpointSlice watch and the saved list are implemented. They have been tested in the lab, see [Lab results](#lab-results-for-proreus-2026-12-21); this includes `install` and `uninstall`. Metrics have been tested in a kind cluster. Terms are defined in [GLOSSARY.md](../GLOSSARY.md).

## Problem

In a kubeadm cluster without an external load balancer, the kubelet of a worker node usually knows a single API address. When the CP node behind it fails, the worker loses the API even though other CP nodes still work. Talos, k3s/RKE2, k0s and Kubespray each have a built-in answer, tied to their own distribution or installer. [local-apiserver-lb](https://github.com/cooloo9871/local-apiserver-lb) (Go, Apache-2.0) is a separate component for kubeadm workers, with an architecture very close to this one. Proreus is an implementation in Rust that k8smos maintains itself, and uses local-apiserver-lb as its performance reference.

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
- A command that generates the discovery file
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
- The core does not depend on systemd: logs go to stdout, and the configuration comes from a file or arguments.

## Backend list

1. At startup, read the saved list and the seeds. A seed is an IP or a host name; all A and AAAA records of a name are used.
2. Once there are usable credentials, watch the `default/kubernetes` EndpointSlice, which is authoritative from then on.
3. Write every update to the saved list.
4. When the watch breaks or the list becomes empty, keep the last usable list.

The ClusterIP of the `kubernetes` Service is not used, because it needs kube-proxy or Cilium to work first.

## Credentials and permissions

The path of a kubeconfig sets the identity. Both options use the same code:

| Option | Advantage | Cost |
|---|---|---|
| `kubelet.conf` (default) | Rotated automatically, nothing to issue | The audit log cannot tell Proreus from kubelet |
| A dedicated kubeconfig | Fewer permissions, clear audit log | The user issues and rotates it |

- Only the CA and the client certificate are used. **`server` is ignored**: after the takeover it points back at Proreus.
- Certificate files must be loaded again when they change.
- Both options need RBAC that allows list and watch on the `kubernetes` EndpointSlice in the `default` namespace only. kubelet does not have this permission by default. `proreus install` adds it for all nodes when it runs on a CP node, see [Installing and removing](#installing-and-removing).
- Issuing a dedicated certificate automatically is left for later: a worker would need a certificate signing request, its approval and its own renewal. As long as Proreus runs as root, it would also protect little, because root can read kubelet's certificate anyway.
- Until the credentials and RBAC are in place, forwarding goes on with the seeds or the saved list.

## Health check

| Item | Default (all configurable) |
|---|---|
| Request | `GET /readyz`, verified against the cluster CA |
| Interval | 5 seconds, with random jitter |
| Timeout | 3 seconds |
| Becomes unhealthy | After 3 failures in a row |
| Becomes healthy | After 2 successes in a row |

- At startup, all backends count as healthy, without waiting for the first check.
- Checks use the credentials if there are any, and are anonymous otherwise. A 401 or 403 answer counts as healthy.
- While no backend is healthy, the interval drops to 1 second (also with jitter), to recover faster.
- While etcd hangs, `/readyz` takes 2 to 4 seconds to answer. A check that times out after the TLS handshake therefore counts as "not ready", not as "no response": the API server is alive, only slow.
- A failure is detected after 10 to 25 seconds, depending on whether the checks are refused or time out. With 1,000 nodes, each backend receives about 200 checks per second, so large clusters should use a longer interval.
- The EndpointSlice alone is not enough: after an API server dies, it is only removed when its lease expires, 15 seconds by default.

## Choosing backends and cutting connections

- **Worker node**: each new connection goes to the healthy backend with the fewest connections from this node, at random between equals.
- **CP node**: the local backend (whose address belongs to this node) comes first. While it is unhealthy, the rules for workers apply. Once it recovers, new connections return to it; connections that moved elsewhere are not cut.
  - This keeps the rule that kubelet, controller-manager and scheduler must not be newer than the API server: during an upgrade, the API servers of other CP nodes may be older. The rule can only be broken briefly when the local API server fails in the middle of an upgrade, which we accept.
- When connecting fails, try the next backend at once, without waiting for a health check. This does not count as a health check failure.
- An unhealthy backend gets no new connections. What happens to its existing ones depends on the cause:
  - **No response** (connection refused, or no TLS handshake before the timeout): cut them at once, so that node clients reconnect.
  - **Not ready** (`/readyz` fails, or does not answer in time after the TLS handshake): keep them, and cut them if the backend has not recovered after 15 seconds. This avoids mass reconnects while an API server is briefly unstable. It must not take longer: a node that hangs on such a backend becomes `NotReady` about 50 seconds after its last heartbeat.
- A backend that leaves the list gets no new connections. Its existing ones are cut if it has not returned after 30 seconds, so that a brief change of the list causes no reconnects. Health checks go on during that time, so that connections to a dead backend are still cut at once.
- Forwarded connections set `TCP_USER_TIMEOUT` to 30 seconds: a connection is closed when sent data stays unacknowledged for that long. This covers network failures that health checks do not see.
- When no backend is healthy, fail open: keep forwarding and cut nothing. A CP node still tries its local backend first. Once a backend recovers, connections to the ones that are still unhealthy are cut.
- When the cause of a failure changes, the latest health check decides.
- Nodes do not coordinate, so the balance is statistical. With 100 workers, 3 backends and one connection per worker, each backend gets about 33 ± 5.
- Setting `--goaway-chance` on the API servers is recommended, so that connections gradually spread again after a backend recovers.

## Takeover

In the kubeconfigs below, `server` becomes `https://127.0.0.1:6543` and `tls-server-name` becomes `kubernetes`. No certificate has to be issued again.

- All nodes: `kubelet.conf`
- CP nodes: also `controller-manager.conf` and `scheduler.conf`, so that these components can fail over as well when the local API server is down. `admin.conf` is left alone: administrators use it, and often copy it to other machines.

Notes:

- `127.0.0.1` rather than `localhost`: the latter may resolve to `::1` first, and Proreus only listens on `127.0.0.1`. Talos KubePrism changed from `localhost` to `127.0.0.1` for the same reason.
- `tls-server-name` is `kubernetes` because the API server certificates that kubeadm issues contain it by default, but not `127.0.0.1`.
- For new clusters, adding `127.0.0.1` and `localhost` to `certSANs` at `kubeadm init` is recommended. It is not required when only kubelet is taken over.
- There is no takeover through `/etc/hosts`: it can change the IP but not the port, and tools such as cloud-init may revert it.

Proreus checks once, at startup, whether the takeover of these files is still in place, and logs a warning if not. It never changes them by itself, and skips files that do not exist yet. There is no periodic check: mainly a new kubelet bootstrap would change them, which is rare. The price is that such a change is only noticed at the next start. The first `install` on a node also logs these warnings, because the service starts before the takeover.

## Joining

### Default: take over after joining

1. Run `kubeadm join` as usual (or `kubeadm init` on the first CP node), through the cluster endpoint.
2. `proreus install` takes over and restarts the components, see [Installing and removing](#installing-and-removing).

This works for all clusters and both kinds of node. kubelet only writes `kubelet.conf` while joining, so it cannot be changed beforehand. The address in `kubeadm join <address>` is only used to fetch `cluster-info`, and does not end up in `kubelet.conf`.

On a CP node, `kubelet.conf` points at the local API server by default. `kubeadm upgrade` only changes it if `server` equals the cluster endpoint (according to the source code), so it does not undo the takeover. Renewing the certificates in `controller-manager.conf` and `scheduler.conf` also keeps their `server` (according to the source code; to be tested).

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

Proreus is a single binary. It is not copied: the service runs it from where it is, so put it in its final place first. `proreus install [--seed ADDRESS]...`:

1. Creates `/etc/proreus/config.toml`, unless it exists.
2. Checks that the port of the local endpoint is free, then installs and starts the systemd service.
3. Checks that every component is running and can use the API through the local endpoint with its own credentials. Nothing has been taken over up to here.
4. Checks that kubelet's credentials may read the API server list. If this is forbidden on a CP node, it applies `deploy/rbac.yaml` with `/etc/kubernetes/admin.conf`. On a worker, it only prints a warning.
5. Takes over kubelet, then on a CP node the scheduler and controller-manager, one after the other: record the original address in `/var/lib/proreus/original`, change the kubeconfig, restart the component, and wait until it works. For kubelet, the node must also renew its Lease, and be `Ready` if it was before. A new cluster without a CNI plugin is not.
6. Records the local endpoint on the Node object, in the annotation `proreus/listen`. `proreus enable kube-proxy` needs it.

"Works" means that the new process keeps one connection to the local endpoint for 10 seconds. `Ready` alone proves nothing, because kubelet may bypass Proreus. A static Pod is restarted by ending its process, after which kubelet starts it again; no container runtime tool is needed.

If a step fails, everything that this run changed is restored: first all files, then the components are restarted. A component that does not recover is reported, and does not stop the others from being restored. Running `install` again is safe: it continues an interrupted run, and restarts the service, for example with a new binary.

Install on a CP node first, so that the permissions exist for all nodes, and do CP nodes one at a time. A worker that was installed earlier picks up the list by itself once the permissions exist. Apart from these permissions and the annotation, the installer only changes its own node. Permissions that work already are not touched, so an administrator can also apply or adapt them beforehand.

`proreus uninstall`:

1. Stops without changing anything while kube-proxy is configured to use Proreus, or another program such as the Cilium agent is connected to it.
2. Decides which address to restore for each component: the recorded one, or without a record (for example after joining with a discovery file) the address in `cluster-info`.
3. Checks that every component can use that address with its own credentials. If not, it stops without changing anything.
4. Restores only `server` and `tls-server-name`, and restarts the components in the same way as `install`.
5. Removes the annotation, the service and `/var/lib/proreus` once all components work again. If one does not, Proreus keeps running, and `uninstall` can be run again. The configuration file, the binary and the permissions in the cluster stay.

Without seeds, `install` uses the original address in `kubelet.conf` (the cluster endpoint on workers, usually the local API server on CP nodes), until the EndpointSlice provides the real list. Seeds that resolve to loopback are always rejected.

### Deploying without `install`

`install` is only a convenience. With the binary, the configuration file and the systemd service in place, Proreus must simply work. [deploy/proreus.service](../deploy/proreus.service) is an example service. This does not include the permissions: apply `deploy/rbac.yaml` once per cluster. It does not include the annotation for `proreus enable kube-proxy` either: `kubectl annotate node NAME proreus/listen=127.0.0.1:6543`. This covers:

- **Ignition / cloud-init**: write the files and enable the service at boot. The service that joins the cluster must start after Proreus, and be skipped when `kubelet.conf` already exists.
- **Cluster API**: workers and CP nodes already have separate configurations. Deploy Proreus with `files` in `KubeadmConfigTemplate` (workers) and `KubeadmControlPlane` (CP nodes), and take over after joining with `postKubeadmCommands`.
- **Images** (such as ParticleOS): include Proreus at build time.

### Supported operating systems

There is no fixed list. The requirements are systemd, a place for the binary, and a writable `kubelet.conf`. The path of the binary can be changed: Flatcar, for example, has a read-only `/usr` and needs `/opt/bin`. The first version is tested on Debian and Flatcar.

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

kube-proxy and Cilium share one configuration across the cluster, so they can only be switched once **all nodes**, including CP nodes, have Proreus. After that, a new node only works once it has Proreus too: until then, its kube-proxy or Cilium agent fails and tries again.

### kube-proxy

`proreus enable kube-proxy`, run once on a CP node:

1. Checks that every node has the annotation `proreus/listen` with the same address, and that no node has stopped responding.
2. Changes `server` and `tls-server-name` in the `kube-proxy` ConfigMap, and keeps the original in an annotation.
3. Restarts the DaemonSet node by node, then checks that kube-proxy on this node is connected to Proreus. If not, everything is restored.

`proreus disable kube-proxy` restores the original address in the same way. Both can be run again after an interruption.

kubeadm has no setting for this address. It always writes `controlPlaneEndpoint` into the ConfigMap, also during `kubeadm upgrade`, so run `enable` again after every upgrade. Its patches for kube-proxy (from 1.37) only change the DaemonSet.

### Cilium

Set `k8sServiceHost=127.0.0.1` and `k8sServicePort=6543`. There is no command for this, because Cilium is usually installed with Helm, which would overwrite the change. The API server certificates must contain `127.0.0.1`: otherwise the agents cannot connect, and nodes stay `NotReady`. In an existing cluster, update `certSANs` in `kubeadm-config` and then issue the API server certificates again, one node at a time.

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

- The address can be one that other machines reach, so that Prometheus can collect the metrics without an agent on the node. There is no TLS and no login, and the metrics show the addresses of the API servers, so limit who may connect with a firewall.
- Metrics must never affect forwarding: requests are answered one at a time, and when the address is not usable, Proreus logs a warning and tries again every 10 seconds.
- The format is written without a library, because there are only a few plain numbers. Histograms, such as for latency, would be a reason to use one.

A takeover that is no longer in place at startup is logged as a warning.

## Acceptance criteria

On a kubeadm cluster with 3 CP nodes and 2 workers:

Checked items passed in the lab, in a kind cluster (both with container nodes running Debian) or on Debian VMs.

- [x] Workers stay `Ready` when any CP node loses power or its API server stops
- [x] When only the API server of a CP node stops, that node stays `Ready` and its controller-manager and scheduler keep working; new connections return to the local backend after it recovers
- [x] After `kubeadm upgrade`, the takeover is still in place on all nodes, including controller-manager and scheduler
- [x] Existing connections survive a `/readyz` failure of less than 20 seconds, as long as the API server is alive. If it does not respond at all, they are cut early on purpose, so that node clients reconnect elsewhere
- [x] The backend list follows when a CP node is added or removed
- [x] Workers recover by themselves after all CP nodes restart
- [x] With outdated seeds, Proreus still connects after a restart, using the saved list
- [x] After kubelet's certificate is rotated, the watch goes on or recovers by itself
- [x] After `uninstall`, kubelet uses its original address again and the node stays `Ready`, including nodes that joined with a discovery file and have no backup
- [x] `uninstall` stops without changing the node when the address to restore cannot be reached
- [x] After a reboot, kubelet still goes through Proreus (on a real VM, not only on container nodes)
- [x] When `kubelet.conf` was changed back, Proreus logs a warning at startup
- [x] Proreus works when deployed with only files and a service, without `install`
- [x] All of the above passes on Debian and on Flatcar. Joining with a discovery file and brief `/readyz` failures were only tested in kind, because they hardly depend on the operating system
- [x] Latency, CPU and memory are no worse than those of local-apiserver-lb (Go), with lower CPU and memory use as the main goal. Direct connections are measured as well, as the baseline.

## Performance (2026-12-21)

Measured with `bench/compare.sh`: a 5-CPU arm64 VM with simulated API servers, averages of two rounds. local-apiserver-lb is at commit `5aea32c`, with least-connections balancing, the same check interval and its own discovery enabled; `target/bench/extra` held a small script that starts it.

| | Proreus | local-apiserver-lb (Go) |
|---|---|---|
| CPU in 60 s with 3 idle connections | 55 ms | 255 ms |
| Memory (RSS) | 5.8 MB | 12.0 MB |
| Memory with 1,000 idle connections | 7.6 MB | 40.8 MB |
| Median latency of a 1 KiB request | 100 µs | 106 µs |
| New connections per second | 23,800 | 17,800 |
| Bulk transfer of 16 GiB | 6.7 GB/s, 2.0 s of CPU | 9.1 GB/s, 3.2 s of CPU |

Watching the EndpointSlice with `kube-rs` costs about 2.8 MB of memory, mostly program code. Bulk transfer is slower because Proreus only uses one CPU core, but it needs less CPU for the same data. It was measured before the change in [Threads](#threads), which costs about 15% of the bulk speed. For the comparison with Pingora, see [ADR-0003](./adr/0003-tokio-over-pingora.md).

### HAProxy

HAProxy 3.4.10 from Alpine in TCP mode, with least-connections balancing and the same HTTPS check of `/readyz`. By default it runs one thread per CPU, so it was also measured with `nbthread 1`. These binaries were built in another way than those above, so only compare numbers within this table. Averages of two rounds.

| | Proreus | HAProxy, 5 threads | HAProxy, 1 thread |
|---|---|---|---|
| CPU in 60 s with 3 idle connections | 50 ms | 345 ms | 365 ms |
| Memory (RSS) | 6.7 MB | 24.7 MB | 22.6 MB |
| Memory with 1,000 idle connections | 8.7 MB | 29.0 MB | 26.9 MB |
| Median latency of a 1 KiB request | 97 µs | 102 µs | 105 µs |
| New connections per second | 21,400 | 18,800 | 20,100 |
| Median latency of a 1 KiB request during 2 downloads | 0.21 ms | 0.13 ms | 0.11 ms |
| Bulk transfer of 16 GiB, CPU | 5,700 MiB/s, 2.1 s | 7,700 MiB/s, 5.3 s | 2,300 MiB/s, 4.7 s |
| The same with `option splice-auto` | – | 15,000 MiB/s, 1.3 s | 8,400 MiB/s, 1.1 s |

With `splice`, which moves data without copying it through the process, HAProxy is clearly better at bulk transfer. Node clients rarely transfer much, so Proreus does not use it for now.

HAProxy was not tuned for low memory use. It does not follow the EndpointSlice either: its server list has to be changed whenever a CP node is added or removed.

### Threads

Proreus runs on one thread, which the system may move between CPUs. More threads were compared because a download delayed all other connections:

| | 1 thread | 2 threads | 4 threads | 1 thread, with pauses |
|---|---|---|---|---|
| Median latency of a 1 KiB request during 2 downloads | 6 to 11 ms | 4.3 ms | 0.5 ms | 0.21 ms |
| Bulk transfer | 6,600 MiB/s | 11,700 MiB/s | 11,600 MiB/s | 5,700 MiB/s |

The cause was not the number of threads: one connection copied many 256 KiB buffers before others got their turn. It now pauses after each one, which is better than 4 threads. Idle CPU use, latency without downloads and new connections per second are the same with any number of threads. So Proreus stays at one thread, and there is no setting for it.

## Lab results for Proreus (2026-12-21)

Same environment as below. Proreus ran on all 6 nodes as a systemd service, first deployed by hand and later with `proreus install`, and took over kubelet everywhere plus controller-manager and scheduler on the CP nodes. "Lease gap" is the longest time between two renewals of a node's Lease; about 11 seconds is normal.

| Test | Result |
|---|---|
| `deploy/rbac.yaml` missing, then applied | Forwarding goes on; the watch starts within 9 seconds of applying it |
| API server stopped on the CP node that leads controller-manager | It keeps the leadership, no Lease gap. Existing connections stay on other CP nodes after recovery, new ones return to the local backend |
| Network of a CP node cut | With the fix below, dead connections are cut after 15 to 24 seconds, workers stay `Ready`. The CP node itself becomes `NotReady` after about 55 seconds and recovers |
| etcd of one CP node paused for 28 to 95 seconds | All nodes stay `Ready`. Lease gap of workers up to 34 seconds, of the affected CP node up to 44 seconds, see below |
| `proreus install`, one worker first, then all other nodes | That worker only gets a warning, and has the list within seconds once the first CP node has applied the permissions |
| `proreus uninstall` on all nodes | All kubeconfigs are byte for byte as before, all nodes `Ready` |
| CP node removed with `kubeadm reset`, then joined again with the same IP | The list follows on every node |
| All CP nodes restarted at once | Workers recover without restarting kubelet |
| Restart with outdated seeds | Connects through the saved list |
| kubelet certificate rotated | Loaded within 10 seconds; the watch reconnects after the old certificate expired |
| `kubeadm upgrade node` (same version) and `kubeadm certs renew` | The takeover stays in place |

Findings:

- **Bug, fixed**: when the EndpointSlice dropped a dead CP node before 3 checks had failed, Proreus stopped checking it, and its connections hung for the full 30 seconds. One worker had a Lease gap of 50 seconds. In a repeat with the fix, no gap exceeded 11 seconds. No connection happened to go through the same sequence that time, so the proof is the regression test in `tests/api.rs`.
- **A brief `/readyz` failure can still cut connections**: while etcd hangs, `/readyz` sometimes needs slightly more than 2 seconds, the timeout of the API server's own etcd check. Proreus's timeout was also 2 seconds, so the same failure counts as "not ready" or as "no response" by chance. Being cut was better for the clients here: the worker that kept its connection had the longest Lease gap. The timeout is now 3 seconds, and connections to a backend that is not ready are cut after 15 seconds instead of 30. Repeated 3 times with these values, most failures count as "not ready". Some still count as "no response", so the earliest cut came 18 seconds after the pause began. A timeout after the TLS handshake now counts as "not ready", see [In kind](#in-kind).
- **Log flood, fixed**: with all API servers down, each worker logged about 2,000 failed connections in 2 minutes. These are now logged at the `debug` level.
- `kubeadm upgrade node` installs kube-proxy again in a cluster that runs without it, unless told otherwise. This is not related to Proreus.

### On virtual machines

Proreus at commit `6477165` on 3 CP nodes and 1 worker: Debian 13, containerd 2.4.3, flannel and kube-proxy, installed with `proreus install`.

| Test | Result |
|---|---|
| Worker, then a CP node rebooted | All components go through Proreus again |
| All nodes rebooted at once | All nodes and Pods are ready about a minute after the last one is back |
| `kubeadm upgrade` from 1.36.8 to 1.37.4, then to 1.38.0, without draining | The takeover stays in place on all nodes. The `kube-proxy` ConfigMap is reset each time |
| Power of a CP node cut that is also the cluster endpoint | Dead connections are cut within about 25 seconds, the other nodes stay `Ready` |
| kube-proxy pointed at `127.0.0.1:6543` in its ConfigMap | It connects through Proreus on all nodes, until the next `kubeadm upgrade` |
| `proreus uninstall` on all nodes after the upgrades | All components use their original addresses. `kubelet.conf` is unchanged; the other files have new certificates from the upgrade |

### On Flatcar

Proreus at commit `ce62501` on 2 CP nodes and 1 worker, as VMs: Flatcar 4757.2.5, containerd 2.3.5, flannel and kube-proxy. The binary is in `/opt/bin`, and Kubernetes comes from a system extension.

| Test | Result |
|---|---|
| New cluster: `install`, then `enable kube-proxy` | Works, the read-only `/usr` is no problem |
| A second CP node with a new IP joins | The other nodes add it to their list by themselves |
| API server of the first CP node, also the cluster endpoint, stopped | All connections move to the new CP node, also after Proreus restarts |
| Flatcar updated to 4757.2.6, with a reboot, one node at a time | All components go through Proreus again |
| `kubeadm upgrade` from 1.37.4 to 1.38.0 | The takeover stays in place. `enable kube-proxy` is needed again |
| `disable kube-proxy`, then `uninstall` on all nodes | All components use their original addresses |

**A CP node starts etcd late when etcd has no quorum**: with 2 CP nodes, rebooting one stops etcd on both. After the reboot, kubelet started etcd 151 seconds late. The other API server is alive but hangs without etcd, and kubelet waits for its answers before it mounts the volumes of static Pods. Without Proreus it took 7 seconds when kubelet used its own API server, which refuses connections at once, and 141 seconds when it used the other one. The cluster recovers by itself. The same should happen with 3 CP nodes when one is already down and another is rebooted, but this was not tested. Proreus does not handle this case: it only happens while the cluster is down anyway, and refusing connections to an API server that is not ready would make the rules more complex.

### In kind

| Test | Result |
|---|---|
| New cluster without a CNI plugin: `install`, `enable kube-proxy`, then the CNI plugin | Works, all nodes become `Ready` |
| New cluster with Cilium instead of kube-proxy, certificates with `127.0.0.1` | The Cilium agents connect through Proreus. A node without Proreus stays `NotReady` until `install`, then recovers |
| A node joins after `enable kube-proxy` | Its kube-proxy fails until `install`, then recovers |
| `enable` before all nodes have Proreus, `uninstall` while kube-proxy or Cilium use it | Refused, nothing is changed |
| `enable` interrupted, repeated after `kubeadm init phase addon kube-proxy`, or failing | Completed, applied again, or restored |
| `disable` | The ConfigMap has its original content |
| `enable kube-proxy` with 2 CP nodes and 1 worker | kube-proxy connects through Proreus on all nodes |
| Cilium, certificates without `127.0.0.1` | The agents cannot connect. About 30 seconds after the certificate was reissued with `127.0.0.1`, all nodes are `Ready` |
| A worker joins with a discovery file, then `uninstall`, with and without `install` before | kubelet uses the address from `cluster-info` again |
| One API server cannot reach etcd for 10, 15 and 19 seconds | Connections survived 10 and 15 seconds. They were cut in all three runs of 19 seconds: `/readyz` sometimes took 4 seconds, longer than the timeout, which counted as "no response". Since it counts as "not ready", they survived 19 seconds in three runs. A fourth run does not count, because both API servers stopped responding |
| API server process frozen | Counts as "no response". Its connections were cut after 21 seconds |

## Lab results for the architecture (2026-12-21)

Environment: 3 CP nodes and 3 workers created with tk8s, Kubernetes 1.37.4, Cilium 1.20.6 (replacing kube-proxy). These tests validated the architecture with local-apiserver-lb (commit `5aea32c`). **They are not tests of Proreus itself.** It was only installed on worker nodes, on `127.0.0.1:6443`, and some tests took over through `/etc/hosts`.

Confirmed:

- When the cluster endpoint is a name, changing `/etc/hosts` is enough to send kubelet through the local endpoint.
- `127.0.0.1` with `tls-server-name: kubernetes` works in `kubelet.conf`, without new certificates. After restoring it, the node uses its original connection again.
- On a new worker, the proxy can be started before joining, and the join succeeds while the original entry point is blocked.
- `kubeadm upgrade node` (to the same version) does not change `kubelet.conf` on a worker.
- RBAC limited by `resourceNames` allows list and watch on the one EndpointSlice, but only for requests with `fieldSelector=metadata.name=kubernetes`; others get a 403.
- Workers stayed `Ready` when an API server stopped, when a CP container was killed, and when a CP node lost its network.
- After all 3 CP nodes restarted at once, workers renewed their leases within 3 seconds of the API's return, without restarting kubelet.

Effects on the implementation:

- **`/etc/hosts` may be reverted**: after a node container restarted, kubelet bypassed the proxy while the node still showed `Ready`. This comes from recreating node containers and does not happen on ordinary machines, but cloud-init with `manage_etc_hosts: true` also overwrites the file at every boot. We therefore do not take over this way.
- **Running hostNetwork Pods do not see a new `/etc/hosts`**: the Pods of the Cilium agent had to be recreated to use the local endpoint.
- **While a CP node recovers, the EndpointSlice briefly misses backends that still work**: this once cut 3 connections, and supports waiting 30 seconds after a removal.
- **Always choosing the first of equal backends makes all nodes gather on one**: this supports choosing at random.
- **`kube-rs` does not load client certificate files again** (according to the source code): the client must be rebuilt when they change.

Not tested yet:

- On Flatcar: joining with a discovery file, and brief `/readyz` failures
