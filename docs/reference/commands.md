# Commands

All commands except `--help` and `--version` need root. They exit with 0 on success, and with 1 and a message on standard error otherwise.

| Command | Where | What it does |
|---|---|---|
| `proreus [CONFIG_FILE]` | | Runs the proxy in the foreground, with `/etc/proreus/config.toml` by default. The service uses this. |
| `proreus install [--seed ADDRESS]...` | Every node | Installs the service and takes over the node's components |
| `proreus uninstall` | Every node | Restores the components and removes the service |
| `proreus enable kube-proxy` | One control plane node | Makes kube-proxy use proreus on all nodes |
| `proreus disable kube-proxy` | One control plane node | Restores the original address of kube-proxy on all nodes |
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
| `/var/lib/proreus/` | All | Created, for the original addresses and the last known list of API servers |
| `/etc/kubernetes/kubelet.conf` | All | `server` and `tls-server-name` |
| `/etc/kubernetes/controller-manager.conf`, `scheduler.conf` | Control plane | `server` and `tls-server-name` |
| Annotation `proreus/listen` of the Node | All | Set to the listen address |
| Role and RoleBinding `proreus` in the namespace `default` | Control plane | Created if the permission is missing: all nodes may read the list of API servers |

It refuses settings that the [service does not allow](configuration.md) before it changes anything.

If a step fails, these changes are undone, and a service file that existed before is put back. If something cannot be undone, the rest still is, and the message lists all failures. A new service is kept while a component still depends on it: run `proreus uninstall` once the cause is gone. The Role and the RoleBinding stay, and a binary that was overwritten before the command ran is not restored.

## `proreus uninstall`

It refuses to run while kube-proxy is configured to use proreus, or another program is connected to it. It keeps the configuration file, the binary, the Role and the RoleBinding.

A node without a record of its original address, for example because it joined through proreus, gets the cluster endpoint.

## `proreus enable kube-proxy`

It refuses to run unless every node has the annotation `proreus/listen` with the same address and has not stopped responding. It changes the `kube-proxy` ConfigMap in the namespace `kube-system`, restarts the DaemonSet, and needs `/etc/kubernetes/admin.conf`.

## `proreus disable kube-proxy`

It uses the address that `enable` recorded in the ConfigMap, or else the cluster endpoint. It also needs `/etc/kubernetes/admin.conf`.
