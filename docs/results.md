# Test and performance results

What was tested and measured, when, and with which version. These are records: they do not change when Proreus does, so they may not match its current behavior. The [design](design.md) describes that.

All commits are commits of Proreus, unless stated otherwise. Where the tested commit was not written down, the commit that recorded the result is given instead.

## Performance

Measured with `bench/compare.sh` in a 5-CPU arm64 VM with simulated API servers.

### local-apiserver-lb

2026-12-21, recorded in commit `6346384`, with the proxy code of `d4aba11`.

Averages of two rounds. local-apiserver-lb is at commit `5aea32c`, with least-connections balancing, the same check interval and its own discovery enabled; `target/bench/extra` held a small script that starts it.

| | Proreus | local-apiserver-lb (Go) |
|---|---|---|
| CPU in 60 s with 3 idle connections | 55 ms | 255 ms |
| Memory (RSS) | 5.8 MB | 12.0 MB |
| Memory with 1,000 idle connections | 7.6 MB | 40.8 MB |
| Median latency of a 1 KiB request | 100 µs | 106 µs |
| New connections per second | 23,800 | 17,800 |
| Bulk transfer of 16 GiB | 6.7 GB/s, 2.0 s of CPU | 9.1 GB/s, 3.2 s of CPU |

Watching the EndpointSlice with `kube-rs` costs about 2.8 MB of memory, mostly program code. Bulk transfer is slower because Proreus only uses one CPU core, but it needs less CPU for the same data. This was measured before the pauses described in [Threads](#threads), which cost about 15% of the bulk speed.

### HAProxy

2026-12-21, with the proxy code of `643c112`. The rows for latency during downloads and for bulk transfer without `splice` were measured again for commit `c9e71a3`.

HAProxy 3.4.10 from Alpine in TCP mode, with least-connections balancing and the same HTTPS check of `/readyz`. By default it runs one thread per CPU, so it was also measured with `nbthread 1`. These binaries were built in another way than those for the table above, so only compare numbers within this table. Averages of two rounds.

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

With `splice`, which moves data without copying it through the process, HAProxy is clearly better at bulk transfer.

HAProxy was not tuned for low memory use. It does not follow the EndpointSlice either: its server list has to be changed whenever a CP node is added or removed.

### Threads

2026-12-21, recorded in commit `c9e71a3`, which added the pauses. The other columns were measured before that change.

More threads were compared because a download delayed all other connections:

| | 1 thread | 2 threads | 4 threads | 1 thread, with pauses |
|---|---|---|---|---|
| Median latency of a 1 KiB request during 2 downloads | 6 to 11 ms | 4.3 ms | 0.5 ms | 0.21 ms |
| Bulk transfer | 6,600 MiB/s | 11,700 MiB/s | 11,600 MiB/s | 5,700 MiB/s |

The cause was not the number of threads: one connection copied many 256 KiB buffers before others got their turn. Pausing after each one is better than 4 threads. Idle CPU use, latency without downloads and new connections per second are the same with any number of threads.

### Pingora

2026-12-21, see [ADR-0003](adr/0003-tokio-over-pingora.md#measurements-2026-12-21). It was compared with the first version of Proreus, commit `e5ef685`.

## Tests of Proreus

### In the lab

2026-12-21, recorded in commits `1064808` and `3509149`. The second one added `install`, `uninstall`, and more runs with a cut network and a paused etcd, after `643c112` had changed the timeouts. The ranges for these two tests cover the runs of both commits.

3 CP nodes and 3 workers created with tk8s, Kubernetes 1.37.4, Cilium 1.20.6 (replacing kube-proxy). Proreus ran on all 6 nodes as a systemd service, first deployed by hand and later with `proreus install`, and took over kubelet everywhere plus controller-manager and scheduler on the CP nodes. "Lease gap" is the longest time between two renewals of a node's Lease; about 11 seconds is normal.

| Test | Result |
|---|---|
| `deploy/rbac.yaml` missing, then applied | Forwarding goes on; the watch starts within 9 seconds of applying it |
| API server stopped on the CP node that leads controller-manager | It keeps the leadership, no Lease gap. Existing connections stay on other CP nodes after recovery, new ones return to the local backend |
| Network of a CP node cut | With the fix in `9b84a91`, dead connections are cut after 15 to 24 seconds, workers stay `Ready`. The CP node itself becomes `NotReady` after about 55 seconds and recovers |
| etcd of one CP node paused for 28 to 95 seconds | All nodes stay `Ready`. Lease gap of workers up to 34 seconds, of the affected CP node up to 44 seconds, see below |
| `proreus install`, one worker first, then all other nodes | That worker only gets a warning, and has the list within seconds once the first CP node has applied the permissions |
| `proreus uninstall` on all nodes | All kubeconfigs are byte for byte as before, all nodes `Ready` |
| CP node removed with `kubeadm reset`, then joined again with the same IP | The list follows on every node |
| All CP nodes restarted at once | Workers recover without restarting kubelet |
| Restart with outdated seeds | Connects through the saved list |
| kubelet certificate rotated | Loaded within 10 seconds; the watch reconnects after the old certificate expired |
| `kubeadm upgrade node` (same version) and `kubeadm certs renew` | The takeover stays in place |

Findings:

- **Bug, fixed in `9b84a91`**: when the EndpointSlice dropped a dead CP node before 3 checks had failed, Proreus stopped checking it, and its connections hung for the full 30 seconds. One worker had a Lease gap of 50 seconds. In a repeat with the fix, no gap exceeded 11 seconds. No connection happened to go through the same sequence that time, so the proof is the regression test in `tests/api.rs`.
- **A brief `/readyz` failure can still cut connections**: while etcd hangs, `/readyz` sometimes needs slightly more than 2 seconds, the timeout of the API server's own etcd check. Proreus's timeout was also 2 seconds, so the same failure counts as "not ready" or as "no response" by chance. Being cut was better for the clients here: the worker that kept its connection had the longest Lease gap. Commit `643c112` raised the timeout to 3 seconds, and cuts connections to a backend that is not ready after 15 seconds instead of 30. Repeated 3 times with these values, most failures count as "not ready". Some still count as "no response", so the earliest cut came 18 seconds after the pause began. Since `ce62501`, a timeout after the TLS handshake counts as "not ready", see [In kind](#in-kind).
- **Log flood, fixed in `c075bd0`**: with all API servers down, each worker logged about 2,000 failed connections in 2 minutes. Since then, these are logged at the `debug` level.
- `kubeadm upgrade node` installs kube-proxy again in a cluster that runs without it, unless told otherwise. This is not related to Proreus.

### On virtual machines

2026-12-21, commit `6477165`.

3 CP nodes and 1 worker: Debian 13, containerd 2.4.3, flannel and kube-proxy, installed with `proreus install`.

| Test | Result |
|---|---|
| Worker, then a CP node rebooted | All components go through Proreus again |
| All nodes rebooted at once | All nodes and Pods are ready about a minute after the last one is back |
| `kubeadm upgrade` from 1.36.8 to 1.37.4, then to 1.38.0, without draining | The takeover stays in place on all nodes. The `kube-proxy` ConfigMap is reset each time |
| Power of a CP node cut that is also the cluster endpoint | Dead connections are cut within about 25 seconds, the other nodes stay `Ready` |
| kube-proxy pointed at `127.0.0.1:6543` in its ConfigMap | It connects through Proreus on all nodes, until the next `kubeadm upgrade` |
| `proreus uninstall` on all nodes after the upgrades | All components use their original addresses. `kubelet.conf` is unchanged; the other files have new certificates from the upgrade |

### On Flatcar

2026-12-21 to 2026-12-22, commit `ce62501`.

2 CP nodes and 1 worker, as VMs: Flatcar 4757.2.5, containerd 2.3.5, flannel and kube-proxy. The binary is in `/opt/bin`, and Kubernetes comes from a system extension.

| Test | Result |
|---|---|
| New cluster: `install`, then `enable kube-proxy` | Works, the read-only `/usr` is no problem |
| A second CP node with a new IP joins | The other nodes add it to their list by themselves |
| API server of the first CP node, also the cluster endpoint, stopped | All connections move to the new CP node, also after Proreus restarts |
| Flatcar updated to 4757.2.6, with a reboot, one node at a time | All components go through Proreus again |
| `kubeadm upgrade` from 1.37.4 to 1.38.0 | The takeover stays in place. `enable kube-proxy` is needed again |
| `disable kube-proxy`, then `uninstall` on all nodes | All components use their original addresses |

**A CP node starts etcd late when etcd has no quorum**: with 2 CP nodes, rebooting one stops etcd on both. After the reboot, kubelet started etcd 151 seconds late. The other API server is alive but hangs without etcd, and kubelet waits for its answers before it mounts the volumes of static Pods. Without Proreus it took 7 seconds when kubelet used its own API server, which refuses connections at once, and 141 seconds when it used the other one. The cluster recovers by itself. The same should happen with 3 CP nodes when one is already down and another is rebooted, but this was not tested.

Joining with a discovery file and brief `/readyz` failures were not tested on Flatcar.

### Provisioning with the examples

2026-12-27, commit `b7cdedf`.

The [examples](how-to/provision.md) for cloud-init and Ignition, on local arm64 VMs: for each system 2 CP nodes and 1 worker, Kubernetes 1.38.0 and flannel. Proreus was the binary from CI, packed like a release and downloaded from a local server, because no release has `proreus takeover` yet. Only the values that the guide names were changed.

| System | containerd |
|---|---|
| Debian 13, image 20261217-2695 | 2.4.3 |
| Fedora 45, image 45-1.4, SELinux enforcing | 2.4.3 |
| Flatcar 4757.2.6 | 2.3.5 |

| Test | Systems | Result |
|---|---|---|
| First boot of the first CP node, then of a CP node and a worker at the same time | All | All nodes join and are taken over without manual steps |
| All nodes rebooted | All | No node joins again. kubelet, and on CP nodes the scheduler and controller-manager, are connected to Proreus |
| `enable kube-proxy`, then all nodes rebooted | Debian, Flatcar | kube-proxy is connected to Proreus on all nodes |
| A new worker after `enable kube-proxy` | Debian | `Ready`, and kube-proxy is connected to Proreus |
| Wrong checksum of Proreus | Debian, Flatcar | Debian stops before installing Proreus, Flatcar does not boot |
| SELinux denials, also after the reboot | Fedora | None in the audit log |
| Reboot while the packages are being installed | Fedora | cloud-init does not continue, and the node does not join. It has to be created again |

On Fedora, the worker joined and was rebooted on its own. On Debian, one VM hung in its UEFI firmware during the reboot and was started again; Proreus was not running at that time.

Not tested: x86_64, the download from GitHub, and Fedora with SELinux for containers (`enable_selinux` in containerd), which the examples do not turn on.

### Checks before a release

2026-12-27, commit `e807715`, with the scripts in [tests/release](../tests/release).

3 CP nodes and 1 worker for each system, as local arm64 VMs, with Kubernetes 1.37.4, flannel and kube-proxy switched. Proreus was the binary from CI, installed with `proreus install`.

| System | containerd |
|---|---|
| Debian 13, image 20261217-2695 | 2.4.3 |
| Fedora 45, image 45-1.4, SELinux enforcing | 2.4.3 |
| Flatcar 4757.2.6 | 2.3.5 |

`nodes.sh` passed on all three:

| Test | Debian | Fedora | Flatcar |
|---|---|---|---|
| A worker, then a CP node rebooted | All node clients use Proreus again | The same | The same |
| All nodes rebooted at once, time until all node clients use Proreus again | 128 seconds | 91 seconds | 49 seconds |
| Power of a CP node cut for 90 seconds, which is also the cluster endpoint | The others stay `Ready`, and it recovers | The same | The same |
| Time until no other node had a connection to it | 22 seconds | 20 seconds | 19 seconds |
| Power of a worker cut for 90 seconds | The others stay `Ready`, and it recovers | The same | The same |
| `kubeadm upgrade` from 1.37.4 to 1.38.0 with the patch, without draining | The takeover stays in place on all nodes, and kube-proxy stays switched | The same | The same |
| SELinux denials during all of these tests | – | None in the audit log | – |

`long-run.sh` passed on Debian, **shortened to 30 minutes** with a sample every 15 seconds. At the start, every kubelet got a certificate for 10 minutes, and replaced it by itself. The old certificates expired during the run.

| Node | Memory after a tenth of the run | At the end | CPU per hour | Restarts | Warnings | Certificate rotated | Samples, longest gap |
|---|---|---|---|---|---|---|---|
| cp1 | 7208 kB | 7236 kB | 4594 ms | 0 | 0 | After 7 minutes | 116, 17 s |
| cp2 | 7140 kB | 7152 kB | 3339 ms | 0 | 0 | After 7 minutes | 116, 17 s |
| cp3 | 6840 kB | 7112 kB | 3260 ms | 0 | 0 | After 6 minutes | 116, 17 s |
| worker1 | 6816 kB | 6840 kB | 2625 ms | 0 | 0 | After 6 minutes | 116, 17 s |

`health-checks.sh` passed on Debian. 100 processes on the worker, each with the default interval of 5 seconds, checked every API server, and used 6.8 MB of memory each (median). "Without them", only the 4 nodes and the probes of kubelet send such requests. Each value was measured for 60 seconds:

| API server on | CPU without them, before and after | CPU with them | Difference for each check | Checks per second | Average duration of a check |
|---|---|---|---|---|---|
| cp1 | 33 and 26 ms/s | 79 ms/s | 2.5 ms | 21.8, before 1.8 | 0.6 ms, before 2.1 ms |
| cp2 | 33 and 25 ms/s | 76 ms/s | 2.3 ms | 21.9, before 1.8 | 0.6 ms, before 2.4 ms |
| cp3 | 29 and 27 ms/s | 78 ms/s | 2.5 ms | 22.0, before 1.8 | 0.6 ms, before 2.6 ms |

So the checks of 100 nodes cost an API server about 5% of a CPU.

Finding: **Pods did not start on Fedora**, although all nodes were `Ready`. Fedora installs its CNI plugins in `/usr/libexec/cni`, but containerd only looked in `/opt/cni/bin`, also with the [examples for cloud-init](how-to/provision.md) until then. This has nothing to do with Proreus, but `kubeadm upgrade` failed because of it. The examples now name both directories. The results above are from a new cluster with this setting, which was not created with the examples themselves.

Not tested: a run of the full 7 days, `long-run.sh` and `health-checks.sh` on Fedora and Flatcar, x86_64, physical machines, the download from GitHub, and SELinux for containers.

### Cluster API

2026-12-27, commit `288e384`, and `809f702` for the last test.

The [example](how-to/cluster-api.md), in rootful Podman 6.2.1 on arm64: Cluster API 1.15.1 with its Docker provider, in a management cluster of kind 0.33.0 with Kubernetes 1.37.0, and kindnet as the CNI plugin. Proreus was the binary from CI, packed like a release and downloaded from a local server, as two versions with the same content. Apart from this server, only the values that the guide names were changed.

| Test | Nodes | Result |
|---|---|---|
| New cluster, Kubernetes 1.37.0 | 3 CP nodes, 1 worker | All nodes are taken over without manual steps. A Machine is already ready while the takeover on its node still runs |
| A CP node deleted, a worker added | 3 CP nodes, 2 workers | The new nodes are taken over. All nodes receive the new backend list |
| Update of Proreus with a wrong checksum | 3 CP nodes, 2 workers | The new machines do not join, and no other node is replaced |
| Checksum corrected | 3 CP nodes, 2 workers | The workers are replaced. The CP nodes are only replaced after the failed Machine is deleted |
| The same update, after `enable kube-proxy` | 3 CP nodes, 2 workers | On all new nodes, kube-proxy is connected to Proreus as well |
| Existing cluster without Proreus, Kubernetes 1.36.4 | 1 CP node, 1 worker | Cluster API replaces both nodes, and the new ones are taken over |
| `enable kube-proxy`, an upgrade from Kubernetes 1.36.4 to 1.37.0, then another worker | 3 CP nodes, 1 worker, then 2 | All nodes are replaced. Without the kubeadm patch or another `enable`, the DaemonSet still uses `proreus-kube-proxy`, and kube-proxy 1.37.0 is connected to Proreus on all nodes, also on the added one |

Commit `288e384` still switched kube-proxy by changing kubeadm's ConfigMap, so the update test above used that method.

The Docker provider does not run cloud-init, but runs its commands itself, one by one. Not tested: a machine that runs cloud-init, another infrastructure provider, the Ignition format of Cluster API, x86_64, and the download from GitHub.

### In kind

2026-12-21. The last column is the commit that recorded the result.

| Test | Result | Commit |
|---|---|---|
| New cluster without a CNI plugin: `install`, `enable kube-proxy`, then the CNI plugin | Works, all nodes become `Ready` | `3b26ba4` |
| New cluster with Cilium instead of kube-proxy, certificates with `127.0.0.1` | The Cilium agents connect through Proreus. A node without Proreus stays `NotReady` until `install`, then recovers | `3b26ba4` |
| A node joins after `enable kube-proxy` | Its kube-proxy fails until `install`, then recovers | `3b26ba4` |
| `enable` before all nodes have Proreus, `uninstall` while kube-proxy or Cilium use it | Refused, nothing is changed | `3b26ba4` |
| `enable` interrupted, repeated after `kubeadm init phase addon kube-proxy`, or failing | Completed, applied again, or switched back | `3b26ba4` |
| `disable` | The ConfigMap has its original content | `3b26ba4` |
| Metrics, also read from another node, with the API server stopped, and with an address that only appears later | Work, and `promtool check metrics` passes | `6477165` |
| `enable kube-proxy` with 2 CP nodes and 1 worker | kube-proxy connects through Proreus on all nodes | `091f063` |
| Cilium, certificates without `127.0.0.1` | The agents cannot connect. About 30 seconds after the certificate was reissued with `127.0.0.1`, all nodes are `Ready` | `091f063` |
| A worker joins with a discovery file, then `uninstall`, with and without `install` before | kubelet uses the address from `cluster-info` again | `091f063` |
| One API server cannot reach etcd for 10, 15 and 19 seconds | Connections survived 10 and 15 seconds. Before `ce62501`, they were cut in all three runs of 19 seconds: `/readyz` sometimes took 4 seconds, longer than the timeout, which counted as "no response". With `ce62501`, it counts as "not ready", and they survived 19 seconds in three runs. A fourth run does not count, because both API servers stopped responding | `ce62501` |
| API server process frozen | Counts as "no response". Its connections were cut after 21 seconds | `ce62501` |

2026-12-27, Kubernetes 1.37.0, 1 CP node and 1 worker. Proreus on the worker was stopped for 25 seconds and started again, which interrupts kubelet's watches. `enable kube-proxy` ran right after that, 4 times with each version:

| Version | Result |
|---|---|
| `b7cdedf`, which changes kubeadm's ConfigMap | In 3 of 4 runs, the new kube-proxy Pod on the worker started with the old ConfigMap, and still used the original address after 60 seconds. `enable` did not notice, because it only checks its own node |
| With a ConfigMap of its own ([ADR-0006](adr/0006-own-configmap-for-kube-proxy.md)) | In all 4 runs, kube-proxy connected through Proreus at once |

## Tests of the architecture with local-apiserver-lb

2026-12-21, recorded in commit `6346384`, with local-apiserver-lb at its commit `5aea32c`. **These are not tests of Proreus itself.**

3 CP nodes and 3 workers created with tk8s, Kubernetes 1.37.4, Cilium 1.20.6 (replacing kube-proxy). local-apiserver-lb was only installed on worker nodes, on `127.0.0.1:6443`, and some tests took over through `/etc/hosts`.

Confirmed:

- When the cluster endpoint is a name, changing `/etc/hosts` is enough to send kubelet through the local endpoint.
- `127.0.0.1` with `tls-server-name: kubernetes` works in `kubelet.conf`, without new certificates. After restoring it, the node uses its original connection again.
- On a new worker, the proxy can be started before joining, and the join succeeds while the original entry point is blocked.
- `kubeadm upgrade node` (to the same version) does not change `kubelet.conf` on a worker.
- RBAC limited by `resourceNames` allows list and watch on the one EndpointSlice, but only for requests with `fieldSelector=metadata.name=kubernetes`; others get a 403.
- Workers stayed `Ready` when an API server stopped, when a CP container was killed, and when a CP node lost its network.
- After all 3 CP nodes restarted at once, workers renewed their leases within 3 seconds of the API's return, without restarting kubelet.

Findings:

- **`/etc/hosts` may be reverted**: after a node container restarted, kubelet bypassed the proxy while the node still showed `Ready`. This comes from recreating node containers and does not happen on ordinary machines, but cloud-init with `manage_etc_hosts: true` also overwrites the file at every boot.
- **Running hostNetwork Pods do not see a new `/etc/hosts`**: the Pods of the Cilium agent had to be recreated to use the local endpoint.
- **While a CP node recovers, the EndpointSlice briefly misses backends that still work**: this once cut 3 connections.
- **Always choosing the first of equal backends makes all nodes gather on one**.

## Acceptance criteria of the proof of concept

The proof of concept, released as `v0.1.0-rc.1` on 2026-12-22, met these criteria on 2026-12-21 and 2026-12-22. They were tested along the way with the commits above, not again with the release: in the lab, in a kind cluster (both with container nodes running Debian) or on VMs. The target was a kubeadm cluster with 3 CP nodes and 2 workers; the clusters that were used are described above.

- Workers stay `Ready` when any CP node loses power or its API server stops
- When only the API server of a CP node stops, that node stays `Ready` and its controller-manager and scheduler keep working; new connections return to the local backend after it recovers
- After `kubeadm upgrade`, the takeover is still in place on all nodes, including controller-manager and scheduler
- Existing connections survive a `/readyz` failure of less than 20 seconds, as long as the API server is alive. If it does not respond at all, they are cut early on purpose, so that node clients reconnect elsewhere
- The backend list follows when a CP node is added or removed
- Workers recover by themselves after all CP nodes restart
- With outdated seeds, Proreus still connects after a restart, using the saved list
- After kubelet's certificate is rotated, the watch goes on or recovers by itself
- After `uninstall`, kubelet uses its original address again and the node stays `Ready`, including nodes that joined with a discovery file and have no backup
- `uninstall` stops without changing the node when the address to restore cannot be reached
- After a reboot, kubelet still goes through Proreus (on a real VM, not only on container nodes)
- When `kubelet.conf` was changed back, Proreus logs a warning at startup
- Proreus works when deployed with only files and a service, without `install`
- All of the above passes on Debian and on Flatcar. Joining with a discovery file and brief `/readyz` failures were only tested in kind, because they hardly depend on the operating system
- Latency, CPU and memory are no worse than those of local-apiserver-lb (Go), with lower CPU and memory use as the main goal. Direct connections are measured as well, as the baseline.
