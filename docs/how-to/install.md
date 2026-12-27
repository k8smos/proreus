# Install, update and uninstall proreus

Run all commands as root.

## Before you start

- The cluster was created with kubeadm, and the nodes use systemd. Proreus was tested on Debian and Flatcar, and on Fedora with the [examples for provisioning](provision.md).
- The node has already joined the cluster. It does not need to be `Ready`, so on a new cluster you can install proreus before the CNI plugin.
- Port 6543 on `127.0.0.1` is free.

## Download

On every node:

```bash
VERSION=v0.1.0-rc.1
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

Download the new version as above, then install it again, node by node. This also updates the service file, and keeps the configuration:

```bash
proreus install
```

This interrupts the connections of the node's components for a moment. They reconnect by themselves. `install` may restart one that has not reconnected yet.

If the update fails, `install` puts the previous service file back, and the service runs again if it did before. It cannot restore the binary that you overwrote: if the new version is the problem, download the old one again, put it in the same place and run `systemctl restart proreus`.

To go back to an older version after a successful update, run `proreus install` with the old binary. Restarting the service is not enough: a version that does not report to the watchdog of the new service file is ended every 30 seconds.

## Uninstall

If kube-proxy or Cilium use proreus, switch them back first. Then, on every node:

```bash
proreus uninstall
```

The components get their original addresses back. A node that was taken over by version 0.1.0-rc.1 gets the cluster endpoint instead, unless you run `proreus uninstall` with that version before you update. The configuration file, the binary and the permissions stay. To remove them too:

```bash
rm -r /etc/proreus /usr/local/bin/proreus
# Once, on a control plane node
kubectl --kubeconfig /etc/kubernetes/admin.conf --namespace default delete role,rolebinding proreus
```
