# Switch kube-proxy to proreus

All kube-proxy Pods share one configuration, so switch it once all nodes have proreus. This guide is for the kube-proxy that kubeadm installs.

On one control plane node, as root:

```bash
proreus enable kube-proxy
```

This restarts kube-proxy node by node. If a node does not have proreus yet, the command names it and changes nothing. If kube-proxy cannot connect through proreus, the command switches it back to the original address.

The command does not change kubeadm's ConfigMap. It creates one of its own, `proreus-kube-proxy`, and patches the DaemonSet to use it.

## Keep the switch during upgrades

`kubeadm upgrade` writes the DaemonSet again, which resets the switch. From Kubernetes 1.37 on, kubeadm can apply the change itself. Put the patch on **every** control plane node, with the version of proreus that you use. The patch is available from `v0.1.0-rc.2` on; check that it has been [released](https://github.com/k8smos/proreus/releases):

```bash
VERSION=v0.1.0-rc.2
PATCH=kubeproxydaemonset+strategic.json
mkdir -p /etc/kubernetes/patches
curl -fsSL -o "/etc/kubernetes/patches/$PATCH" \
  "https://raw.githubusercontent.com/k8smos/proreus/$VERSION/deploy/kubeadm-patches/$PATCH"
```

If you already use a directory for kubeadm patches, put the file there, because kubeadm only takes one directory. Then [use it at every upgrade](upgrade-the-cluster.md).

Run `proreus enable kube-proxy` before the first upgrade with the patch: with the patch alone, new kube-proxy Pods wait for a ConfigMap that does not exist yet. For the same reason, if you create a cluster with the patch (`patches.directory` in the kubeadm `InitConfiguration`), kube-proxy only starts once you have run `enable`.

## Add a node later

Run `kubeadm join`, then `proreus install`. Until proreus is installed, kube-proxy fails on the new node. It recovers by itself.

## Switch back

```bash
proreus disable kube-proxy
```

Then remove the patch from **every** control plane node, if you use it. Otherwise the next `kubeadm upgrade` makes new kube-proxy Pods wait for a ConfigMap that no longer exists:

```bash
rm /etc/kubernetes/patches/kubeproxydaemonset+strategic.json
```

Do this before you uninstall proreus from any node.

## If you deploy proreus without `proreus install`

Run this on every node first. It also tells the cluster that the node has proreus:

```bash
proreus takeover
```
