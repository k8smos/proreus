# Upgrade a cluster that uses proreus

Upgrade the cluster with `kubeadm upgrade` as usual. Proreus can stay in place: kubelet, the scheduler and the controller-manager keep using it.

Only kube-proxy needs another step, because `kubeadm upgrade` resets its address to the cluster endpoint. Until then it works without proreus. After all nodes are upgraded, run this on a control plane node, as root:

```bash
proreus enable kube-proxy
```

With [Cluster API](cluster-api.md#upgrade-kubernetes), this step is not needed, because Cluster API does not run `kubeadm upgrade`.

With Cilium instead of kube-proxy, nothing else is needed.

On Flatcar, updates of the operating system do not affect proreus, as long as its binary is in `/opt/bin`.
