# Switch kube-proxy with a ConfigMap of its own and a patched DaemonSet

kubeadm has no setting for the address that kube-proxy uses. The first version changed kubeadm's `kube-proxy` ConfigMap, which every `kubeadm upgrade` writes again, so the switch was always lost, and nothing could prevent that. `proreus enable kube-proxy` now creates the ConfigMap `proreus-kube-proxy`, a copy of kubeadm's kubeconfig with the address of the local endpoint, and patches the DaemonSet to take the kubeconfig from there. From Kubernetes 1.37 on, kubeadm can apply the same patch during an upgrade, which keeps the switch.

An [experiment](https://github.com/k8smos/proreus/issues/2#issuecomment-8062454781) with Kubernetes 1.36 to 1.38 showed that this works, also when the API server certificates do not contain `127.0.0.1`.

## Considered Options

- **Change kubeadm's ConfigMap (the proof of concept)**: needs no patch and no permission, but every upgrade resets it, and kubeadm's patches do not cover ConfigMaps.
- **Start kube-proxy with `--master`**: needs no ConfigMap, but clears `tls-server-name`, so certificates without `127.0.0.1` fail.
- **A ConfigMap of its own and a patch of the DaemonSet (chosen)**.

## Consequences

- The patch must be on every CP node and used at every upgrade: kubeadm does not remember it, and only the CP node that is upgraded last writes the DaemonSet. On 1.36, or without the patch, an upgrade still resets kube-proxy, and `enable` has to be run again.
- The patch must be removed from every CP node after `disable`. Otherwise, the next upgrade makes new kube-proxy Pods wait for a ConfigMap that does not exist.
- After a reset, the ConfigMap is still there. The annotation `proreus/switched` on it says that the switch was completed, which tells a reset apart from an `enable` or `disable` that is still running.
- A new Pod gets the new address at once. With the old way, kubelet could start it with an [outdated copy](../results.md#in-kind) of kubeadm's ConfigMap, if its watch had been interrupted just before. This is still possible when `enable` changes an existing `proreus-kube-proxy`, which only happens when `listen` or kubeadm's kubeconfig has changed.
- All nodes may read this one ConfigMap, which contains no secrets. Without this permission, kubelet could no longer read it exactly when kube-proxy was reset.
