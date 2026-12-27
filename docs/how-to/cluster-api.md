# Deploy proreus with Cluster API

[cluster.yaml](../../examples/cluster-api/cluster.yaml) is an example of a cluster with 3 control plane nodes (CP nodes) and 1 worker. All of its nodes use proreus from the start, also those that Cluster API adds or replaces later.

Every new node does the following:

1. Before kubeadm: download proreus, compare its checksum, and start it as a service. If the download or the checksum fails, the node does not join.
2. Run `kubeadm init` or `kubeadm join`.
3. On a CP node, give all nodes the permission to read the list of API servers. This changes nothing if the permission exists.
4. Run `proreus takeover`, unless a step before it failed.

These steps are in `files`, `preKubeadmCommands` and `postKubeadmCommands`: for CP nodes in the `KubeadmControlPlane`, for workers in the `KubeadmConfigTemplate`. The cluster endpoint does not have to be known beforehand, because proreus gets it from the configuration that Cluster API writes for kubeadm.

The example was [tested](../results.md#cluster-api) with the Docker provider, which runs these steps itself. It was not tested on machines that run cloud-init.

## Before you start

- You have a management cluster with the kubeadm providers of Cluster API and the provider for your infrastructure. The example uses the API version `v1beta2`.
- The machine image has systemd, curl, containerd and Kubernetes, with kubectl on CP nodes.
- The example needs `v0.1.0-rc.2` or later, because earlier versions have no `proreus takeover`. Check that it has been [released](https://github.com/k8smos/proreus/releases).

## What to change

| In the example | Change it to |
|---|---|
| `PROREUS_SHA256`, for CP nodes and for workers | The checksum of the archive, from `SHA256SUMS` of the [release](https://github.com/k8smos/proreus/releases) |
| `v0.1.0-rc.2`, in both places | The version of proreus, together with the checksum |
| `x86_64`, in both places | `aarch64` on arm64, together with the checksum |
| `DevCluster` and `DevMachineTemplate` | The infrastructure of your provider. These are for the Docker provider, which is only meant for tests |
| `prod` | The name of your cluster |
| `v1.37.0` | Your version of Kubernetes, for which the machine image is made |
| `10.244.0.0/16` | What your CNI plugin needs |

The example does not work with the Ignition format of Cluster API, which Flatcar needs: the configuration for kubeadm is in another place there, and `/usr` is read-only.

## Create the cluster

In the management cluster:

```bash
kubectl apply -f cluster.yaml
```

Then install a CNI plugin in the new cluster. The nodes stay `NotReady` until then.

### If the cluster exists already

Add `files`, `preKubeadmCommands` and `postKubeadmCommands` from the example to your `KubeadmControlPlane`, and to a copy of your `KubeadmConfigTemplate`. If you want to use Cilium with proreus, add the `certSANs` as well: Cluster API sets them from the `KubeadmControlPlane`. Then continue as in [Update proreus](#update-proreus): Cluster API replaces all machines.

## Check the result

In the new cluster:

```bash
kubectl get nodes -o custom-columns='NAME:.metadata.name,PROREUS:.metadata.annotations.proreus/listen'
```

Every node shows `127.0.0.1:6543` once its takeover is complete. **Do not rely on the Machine for this**: Cluster API reports it as ready as soon as the node has joined, even if the takeover fails later. On a CP node, the takeover takes up to another minute, because it restarts the components one after the other.

Once all nodes show the local endpoint, [switch kube-proxy](switch-kube-proxy.md) or [Cilium](use-with-cilium.md) as well. This is needed only once: nodes that Cluster API adds later work from the start.

## Add or replace nodes

There is nothing to do for proreus. To add nodes, change `replicas` in `cluster.yaml` and apply it. To replace a node, delete its Machine in the management cluster, and Cluster API creates another one:

```bash
kubectl delete machine NAME
```

## Update proreus

The version is part of the configuration of the machines, so Cluster API updates proreus by replacing them:

1. Change the version and the checksum in the `KubeadmControlPlane`.
2. Change them in the `KubeadmConfigTemplate` as well, and give it a new name, such as `prod-workers-2`. Use the new name in the `MachineDeployment` too. Without a new name, the existing workers would keep the old version, and only new ones would get the new version.
3. Apply everything together:

   ```bash
   kubectl apply -f cluster.yaml
   ```

Cluster API then replaces one CP node after the other, and the workers at the same time. Delete the old `KubeadmConfigTemplate` when no machine uses it anymore.

Changes to the settings of proreus or to its service file work in the same way.

Do not run `proreus install` on the nodes to update them: Cluster API does not notice it, and the next new machine would have the old version again.

## Upgrade Kubernetes

Change the version of Kubernetes as usual with Cluster API. Nothing is needed for proreus. kube-proxy keeps using it as well, because Cluster API only changes the image in its DaemonSet, and does not run `kubeadm upgrade`. So you need neither the [kubeadm patch](switch-kube-proxy.md#keep-the-switch-during-upgrades) nor another `proreus enable kube-proxy`.

## If something fails

The log of the commands is in `/var/log/cloud-init-output.log` on the node.

- **A node does not join**, for example because the checksum is wrong: the other nodes are not affected, and Cluster API does not continue to replace machines. Correct the cause and apply it again, for workers with another new name of the `KubeadmConfigTemplate`. Cluster API replaces the failed worker by itself. A failed CP node blocks the correction until you delete its Machine:

  ```bash
  kubectl delete machine NAME
  ```

- **A node has joined, but does not show the local endpoint**: it works without proreus. If the log shows that `kubectl apply` failed, run that command again first. Then run `proreus takeover` on the node, it is safe to repeat. Or delete its Machine.
