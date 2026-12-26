# Switch kube-proxy to proreus

kube-proxy has one configuration for the whole cluster, so switch it once all nodes have proreus. This guide is for the kube-proxy that kubeadm installs.

On one control plane node, as root:

```bash
proreus enable kube-proxy
```

This restarts kube-proxy node by node. If a node does not have proreus yet, the command names it and changes nothing. If kube-proxy cannot connect through proreus, the original address is restored.

Repeat the command after every `kubeadm upgrade`, because kubeadm resets the address.

## Add a node later

Run `kubeadm join`, then `proreus install`. Until proreus is installed, kube-proxy fails on the new node. It recovers by itself.

## Switch back

```bash
proreus disable kube-proxy
```

Do this before you uninstall proreus from any node.

## If you deploy proreus without `proreus install`

Run this on every node first. It also tells the cluster that the node has proreus:

```bash
proreus takeover
```
