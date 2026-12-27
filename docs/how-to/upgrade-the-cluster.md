# Upgrade a cluster that uses proreus

Upgrade the cluster with `kubeadm upgrade` as usual. Proreus can stay in place: kubelet, the scheduler and the controller-manager keep using it.

Only [kube-proxy](switch-kube-proxy.md) needs attention, because `kubeadm upgrade` resets its switch to proreus. Until it is switched again, it works without proreus.

## To Kubernetes 1.37 or later

[Put the patch on every control plane node](switch-kube-proxy.md#keep-the-switch-during-upgrades) once, after you have switched kube-proxy. Then name its directory at **every** upgrade, on **every** control plane node, because kubeadm does not remember it:

```bash
# First control plane node
kubeadm upgrade apply v1.38.0 --patches /etc/kubernetes/patches
# Every other control plane node
kubeadm upgrade node --patches /etc/kubernetes/patches
```

Only the control plane node that is upgraded last writes the configuration of kube-proxy, so this node alone decides whether the switch is kept.

What counts is the version of kubeadm: the one that upgrades a cluster from 1.36 to 1.37 can already use the patch.

## To Kubernetes 1.36, or after an upgrade without the patch

kubeadm 1.36 ignores the patch. After all nodes are upgraded, run this on a control plane node, as root:

```bash
proreus enable kube-proxy
```

This is safe to repeat. If the switch was kept, it changes nothing.

With kubeadm 1.37 or later and the patch on this node, kubeadm can repair it as well:

```bash
kubeadm upgrade node phase addon kube-proxy --patches /etc/kubernetes/patches
```

## Notice a reset

If you forget this, every control plane node logs a warning 5 to 10 minutes after the reset:

```bash
journalctl --unit proreus --priority warning | grep 'enable kube-proxy'
```

If you collect the [metrics](../reference/metrics.md), `proreus_takeover_in_place{node_client="kube-proxy"}` changes to 0 on every control plane node. Within 5 minutes after the repair, it is 1 again. Workers do not report this.

## With Cluster API

Cluster API does not run `kubeadm upgrade`, so kube-proxy stays switched. Neither the patch nor another `enable` is needed, see [Deploy proreus with Cluster API](cluster-api.md#upgrade-kubernetes).

## Other components

With Cilium instead of kube-proxy, nothing else is needed.

On Flatcar, updates of the operating system do not affect proreus, as long as its binary is in `/opt/bin`.
