# Install, update and uninstall proreus

Run all commands as root.

## Before you start

- Your kubeadm cluster and its nodes are [supported](../reference/support.md).
- No node still has `v0.1.0-rc.1`. Otherwise, [remove it first](#upgrade-from-v010-rc1).
- The node has already joined the cluster. It does not need to be `Ready`, so on a new cluster you can install proreus before the CNI plugin.
- Port 6543 on `127.0.0.1` is free.

## Download

On every node:

```bash
VERSION=v0.1.0-rc.2
NAME=proreus-$VERSION-$(uname -m)-unknown-linux-musl
URL=https://github.com/k8smos/proreus/releases/download/$VERSION
curl -fsSLO "$URL/$NAME.tar.gz"
curl -fsSL "$URL/SHA256SUMS" | sha256sum --check --ignore-missing
tar -xzf "$NAME.tar.gz"
install -m 755 "$NAME/proreus" /usr/local/bin/proreus
```

On systems with a read-only `/usr`, such as Flatcar, use `/opt/bin/proreus` instead. The service runs the binary from where it was when you installed it, so do not move it afterwards.

## Install

Start with a control plane node, because only there can proreus give all nodes the permission to read the list of API servers. Then continue node by node:

```bash
proreus install
```

This restarts kubelet, and on control plane nodes also the scheduler and controller-manager. Running Pods are not affected. If a step fails, everything on this node is restored.

If kubelet reaches the API servers through an address that will go away, name the API servers yourself:

```bash
proreus install --seed 10.0.0.11 --seed 10.0.0.12 --seed 10.0.0.13
```

## Check the result

```bash
systemctl status proreus
grep server: /etc/kubernetes/kubelet.conf
```

The address is now `https://127.0.0.1:6543`. The log should contain `received the API server list`. If it says that access is forbidden instead, install proreus on a control plane node, or apply [deploy/rbac.yaml](../../deploy/rbac.yaml).

The log of the first installation also contains warnings that components bypass proreus. They are from before the takeover. Within 5 minutes, the log says that the components use proreus.

Proreus repeats this check every 5 minutes. If a component bypasses it later, for example because the node joined again, the log contains a new warning, and the [metric](../reference/metrics.md) `proreus_takeover_in_place` changes to 0. Run `proreus install` again to repair it.

Once all nodes have proreus, [switch kube-proxy](switch-kube-proxy.md) or [Cilium](use-with-cilium.md) as well.

### Check the path to the API

On any node, send a request through the local endpoint:

```bash
curl -k https://127.0.0.1:6543/readyz
```

If you changed `listen`, use that address.

| Result | Meaning |
|---|---|
| Any answer from the API server, also an error such as 401 or 403 | The path works: proreus runs, and reaches an API server. Usually the answer is `ok` |
| `Connection refused` | Proreus does not run. See `journalctl -u proreus` |
| The connection is closed or times out without an answer | Proreus runs, but no API server answers |

`-k` is needed because the certificate of the API server usually does not contain `127.0.0.1`. The request does not show whether the components of the node use proreus: for that, see above.

## Know what the service can do

The service runs as root, but in a sandbox: it has no capabilities, and its file system is read-only except for `/var/lib/proreus`. This makes it hard to change the node through a compromised proxy.

It does not protect secrets. A compromised proxy can still read kubelet's credentials and act as the node. On a control plane node, it can also read `admin.conf`, `controller-manager.conf` and the private key of the cluster CA, and so control the whole cluster. The [design](../design.md#sandbox) lists what else remains possible.

## Deploy without `install`

You can also deploy proreus with your own tools, such as Ignition, cloud-init or Cluster API. There are tested examples for [Ignition and cloud-init](provision.md), and for [Cluster API](cluster-api.md). The steps are:

1. On every node, put the binary, `/etc/proreus/config.toml` and the [service file](../../deploy/proreus.service) in place, then enable and start the service.
2. Once per cluster, apply [deploy/rbac.yaml](../../deploy/rbac.yaml).
3. On every node, after it has joined the cluster:

   ```bash
   proreus takeover
   ```

This takes over the components in the same way as `install`. To undo it while proreus keeps running, use `proreus restore`.

## Update proreus

This does not work from `v0.1.0-rc.1`, see [below](#upgrade-from-v010-rc1).

Download the new version as above, then install it again, node by node. This also updates the service file, and keeps the configuration:

```bash
proreus install
```

**This briefly interrupts the API access of the node.** Proreus restarts, which cuts all connections through it, also those of kube-proxy and Cilium, and refuses new ones until it runs again. The components reconnect by themselves. `install` may restart one that has not reconnected yet. Running Pods are not affected, unless they use the local endpoint themselves.

The same happens at every `systemctl restart proreus`. Continue with the next node only when the [path to the API](#check-the-path-to-the-api) works again, so that only one node is interrupted at a time.

If the update fails, `install` puts the previous service file back, and the service runs again if it did before. It cannot restore the binary that you overwrote: if the new version is the problem, download the old one again, put it in the same place and run `systemctl restart proreus`.

To go back to an older version after a successful update, run `proreus install` with the old binary. Restarting the service is not enough: a version that does not report to the watchdog of the new service file is ended every 30 seconds.

## Upgrade from `v0.1.0-rc.1`

A direct upgrade is not supported. Remove `v0.1.0-rc.1` with its own commands, then install the new version.

**Do not just replace the binary.** `v0.1.0-rc.1` accepts settings that no longer exist, and a copy of its `config.example.toml` contains all of them. With such a configuration file, the new version does not start:

- The node's components lose the API at the next start of proreus, for example with `systemctl restart proreus` or after a reboot. Until then, the old process keeps running, so nothing seems wrong.
- `install` and `uninstall` of the new version fail too, without changing anything.

Even without these settings, the new version does not know the original addresses that `v0.1.0-rc.1` recorded, and cannot switch back a kube-proxy that it switched.

Do this instead, while all nodes still have the old binary:

1. If kube-proxy uses proreus, switch it back, on one control plane node. If Cilium does, [change its address back](use-with-cilium.md#before-you-uninstall-proreus).

   ```bash
   proreus disable kube-proxy
   ```

2. On every node, uninstall the old version:

   ```bash
   proreus uninstall
   ```

3. `uninstall` keeps `/etc/proreus/config.toml`. On every node, delete the removed settings from it before you install the new version:

   - In `[health]`: `all_unhealthy_interval_ms`, `timeout_ms`, `failure_threshold` and `success_threshold`
   - The whole table `[connection]`

   Their values are [fixed](../design.md#fixed-values) now. The new version also refuses [some ports and paths](../reference/configuration.md) that the old one allowed. If you do not need the other settings either, delete the file, and `install` creates a new one.

4. [Download](#download) and [install](#install) the new version, on a control plane node first. Then [switch kube-proxy](switch-kube-proxy.md) or [Cilium](use-with-cilium.md) again.

### If you have already replaced the binary

Bring these nodes back to the old version first:

1. If the log of proreus on a node says `unknown field`, it does not start because of a removed setting. Delete the settings in step 3 above from `/etc/proreus/config.toml`, and run `systemctl restart proreus`. The node has API access again.
2. If you have switched kube-proxy with the new version, switch it back with the new version too, once proreus runs on all nodes. Run `proreus disable kube-proxy` on a control plane node that has the new binary.
3. On every node that had `v0.1.0-rc.1` before and now has the new binary, [download](#download) the old one with `VERSION=v0.1.0-rc.1`, to the same place, and run its `install`. This also puts the old service file back:

   ```bash
   proreus install
   ```

   If it fails because a component `is not running`, wait a few minutes and run it again: the old version does not wait for components that are still restarting.

Then follow the steps above from the start, on all nodes with the old version. Leave nodes that never had it as they are.

## Uninstall

If kube-proxy or Cilium use proreus, switch them back first. Then, on every node:

```bash
proreus uninstall
```

The components get their original addresses back. The configuration file, the binary and the permissions stay. To remove them too:

```bash
rm -r /etc/proreus /usr/local/bin/proreus
# Once, on a control plane node
kubectl --kubeconfig /etc/kubernetes/admin.conf --namespace default delete role,rolebinding proreus
```
