# Commands

All commands except `--help` and `--version` need root. They exit with 0 on success, and with 1 and a message on standard error otherwise.

| Command | Where | What it does |
|---|---|---|
| `proreus [CONFIG_FILE]` | | Runs the proxy in the foreground, with `/etc/proreus/config.toml` by default. The service uses this. |
| `proreus install [--seed ADDRESS]...` | Every node | Installs the service and takes over the node's components |
| `proreus uninstall` | Every node | Restores the components and removes the service |
| `proreus takeover` | Every node | Only takes over the node's components, through proreus that is already running |
| `proreus restore` | Every node | Only restores the components. Proreus keeps running |
| `proreus enable kube-proxy` | One control plane node | Makes kube-proxy use proreus on all nodes |
| `proreus disable kube-proxy` | One control plane node | Switches kube-proxy back to its original address on all nodes |
| `proreus --help` | | Prints the usage |
| `proreus --version` | | Prints the version |

An interrupted command can be run again.

## `proreus install`

`--seed` is an IP or a host name of an API server, with an optional port (6443 by default). It can be repeated. Without it, the address that kubelet uses now is the only seed. It is not allowed when the configuration file already exists.

The command changes the following:

| What | Nodes | Change |
|---|---|---|
| `/etc/proreus/config.toml` | All | Created with the seeds, if it does not exist |
| `/etc/systemd/system/proreus.service` | All | Created, enabled and started |
| `/etc/proreus/original/` | All | Created, for the original addresses |
| `/var/lib/proreus/` | All | Created, for the last known list of API servers |
| `/etc/kubernetes/kubelet.conf` | All | `server` and `tls-server-name` |
| `/etc/kubernetes/controller-manager.conf`, `scheduler.conf` | Control plane | `server` and `tls-server-name` |
| Annotation `proreus/listen` of the Node | All | Set to the listen address |
| Role and RoleBinding `proreus` in the namespace `default` | Control plane | Created if the permission is missing: all nodes may read the list of API servers |

It refuses settings that the [service does not allow](configuration.md) before it changes anything.

If a step fails, these changes are undone. A service that existed before gets its previous file back, and is running and enabled only if it was before. If something cannot be undone, the rest still is, and the message lists all failures. A service that did not run before is kept, with its new service file, while a component of this node still depends on it, including kube-proxy and Cilium, or when this cannot be confirmed. Once the cause is gone, run `proreus install` again, or `proreus uninstall` after switching back kube-proxy and Cilium. The Role and the RoleBinding stay, and a binary that was overwritten before the command ran is not restored.

## `proreus uninstall`

It does the same as [`proreus restore`](#proreus-restore), and refuses in the same cases. Then it removes the service and `/var/lib/proreus/`. It keeps the configuration file, the binary, the Role and the RoleBinding.

## `proreus takeover`

For nodes where proreus was [deployed without `install`](../how-to/install.md#deploy-without-install). The node must have joined, and proreus must be running with `/etc/proreus/config.toml`. The command changes the kubeconfigs, `/etc/proreus/original/` and the annotation, as in the table above. It does not change the service, the configuration or the permissions.

It waits up to 3 minutes for each component to run. If a step fails, these changes are undone. Running it again is safe, and continues an interrupted run.

## `proreus restore`

It restores the original addresses, and removes the annotation and `/etc/proreus/original/`. The service keeps running, and warns that the components bypass it.

It refuses to run while kube-proxy is switched to proreus, also after an upgrade has reset it or if version 0.1.0-rc.1 switched it, while kube-proxy or another program is connected to it, and when a component cannot use its original address. Nothing has been changed then.

A node without a record of its original address gets the cluster endpoint. This is the case if it joined through proreus, or was taken over by version 0.1.0-rc.1, whose records in `/var/lib/proreus/original/` are ignored because the service could have changed them. [Upgrading directly from that version](../how-to/install.md#upgrade-from-v010-rc1) is not supported.

## `proreus enable kube-proxy`

It needs `/etc/kubernetes/admin.conf`, and refuses to run unless every node has the annotation `proreus/listen` with the same address and has not stopped responding.

The command changes the following in the namespace `kube-system`:

| What | Change |
|---|---|
| ConfigMap `proreus-kube-proxy` | Created, with a kubeconfig that points at proreus. The annotation `proreus/switched` is set at the end |
| Role and RoleBinding `proreus-kube-proxy` | Created: all nodes may read this ConfigMap |
| DaemonSet `kube-proxy` | Patched to use the ConfigMap, which restarts kube-proxy node by node. The annotation `proreus/kubeconfig-sha256` on the Pods restarts them after any change of the kubeconfig |

If kube-proxy on this node does not connect to proreus, it is switched back and these changes are undone. If the restart takes longer than 10 minutes, the command fails but undoes nothing, and can be run again.

Run it again after a `kubeadm upgrade` [without the patch](../how-to/upgrade-the-cluster.md). If kube-proxy is still switched, it only checks the connection.

## `proreus disable kube-proxy`

It undoes everything that `enable` changed, after checking that the original address works. If kubeadm's ConfigMap or DaemonSet for kube-proxy no longer exists, it removes the rest without this check and without waiting for a restart. It also needs `/etc/kubernetes/admin.conf`. If you use the kubeadm patch, [remove it from every control plane node](../how-to/switch-kube-proxy.md#switch-back) afterwards.
