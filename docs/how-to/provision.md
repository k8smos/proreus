# Deploy proreus while provisioning nodes

These examples create a kubeadm cluster whose nodes use proreus from their first boot, without manual steps on the node. A CP node is a control plane node.

| | The first CP node | Every other CP node and worker |
|---|---|---|
| cloud-init, for Debian and Fedora | [first-cp-node.yaml](../../examples/cloud-init/first-cp-node.yaml) | [joining-node.yaml](../../examples/cloud-init/joining-node.yaml) |
| Ignition, for Flatcar | [first-cp-node.yaml](../../examples/ignition/first-cp-node.yaml) | [joining-node.yaml](../../examples/ignition/joining-node.yaml) |

At the first boot, a node does the following, and stops at the first step that fails:

1. Install containerd and Kubernetes.
2. Download proreus, compare its checksum, and start it as a service.
3. Run `kubeadm init` or `kubeadm join`. The first CP node then gives all nodes the permission to read the list of API servers, which a cluster needs once.
4. Run `proreus takeover`.

The parts for Kubernetes are the minimum that kubeadm needs. If you already have your own, only take over the parts for proreus, in the same order.

## Before you start

- Choose a [cluster endpoint](../design.md#recommendations-for-the-cluster-endpoint), and make sure that every new node can resolve it. At first it must point at the first CP node.
- Every machine needs a hostname of its own, and an SSH key for you. Most platforms provide both. Otherwise, add them to the examples.
- The examples need `v0.1.0-rc.2` or later, because earlier versions have no `proreus takeover`.

## What to change

| In the examples | Change it to |
|---|---|
| `kube-apiserver.prod.example.com` | Your cluster endpoint |
| `PROREUS_SHA256` | The checksum of the archive, from `SHA256SUMS` of the [release](https://github.com/k8smos/proreus/releases) |
| `v0.1.0-rc.2` | The version of proreus, together with the checksum |
| `x86_64` in the name of the archive | `aarch64` on arm64, together with the checksum |
| `podSubnet` | What your CNI plugin needs |
| The version of Kubernetes: `kubernetesVersion`, and with cloud-init also the package repository `v1.38` | The same minor version in all files |
| Only for Ignition: the Kubernetes system extension and its checksum | Another version or `arm64`, from the [sysext bakery](https://github.com/flatcar/sysext-bakery/releases) |
| `TOKEN`, `CA_CERT_HASH`, `CERTIFICATE_KEY` | See [Add the other nodes](#add-the-other-nodes) |

## Create the first CP node

With **cloud-init**, pass the file to the machine as user data.

With **Ignition**, translate the file with [Butane](https://coreos.github.io/butane/) first. Run this in the root of this repository, because the example includes files from `deploy`:

```bash
butane --strict --files-dir . examples/ignition/first-cp-node.yaml > first-cp-node.ign
```

The node stays `NotReady` until you install a CNI plugin.

## Add the other nodes

1. On the first CP node, create the token. The output also contains the hash of the CA certificate, which starts with `sha256:`:

   ```bash
   kubeadm token create --print-join-command
   ```

2. Only for CP nodes, upload the certificates. The last line of the output is the certificate key:

   ```bash
   kubeadm init phase upload-certs --upload-certs
   ```

3. Put the values into `joining-node.yaml`. For a CP node, also uncomment `controlPlane` and `certificateKey`: remove the `#` and one space after it, so that `controlPlane` is in line with `discovery`.
4. Create the machines in the same way as the first one. Add CP nodes one at a time.

The token is valid for 24 hours, and the certificate key for 2 hours. Until then, whoever can read the user data of a machine can use them to join the cluster, and with the certificate key as a CP node. Keep them out of version control.

Once all nodes have proreus, [switch kube-proxy](switch-kube-proxy.md) or [Cilium](use-with-cilium.md) as well. Nodes that you add later work from the start, because proreus runs before they join.

## Check the result

On the node:

```bash
cloud-init status --long                        # with cloud-init
systemctl status kubeadm-init kubeadm-join      # with Ignition: one of them exists
grep server: /etc/kubernetes/kubelet.conf
```

The address is `https://127.0.0.1:6543`. You can also [check the path to the API](install.md#check-the-path-to-the-api). What happened is in `/var/log/cloud-init-output.log`, or in the journal of the service.

- **`kubeadm` failed**, or a step before it: correct the cause and create the machine again.
- **`kubectl apply` failed**: the cluster exists. Run the command again, then `proreus takeover`.
- **Only `proreus takeover` failed**: the node has joined and works without proreus. Run the command again, it is safe to repeat.
- **The checksum was wrong**: with cloud-init, the node stops before it installs proreus. With Ignition, it does not boot, and only the console shows the reason.
- **The machine restarted before it was finished**: create it again. cloud-init does not continue, although its status is `done`.

After a reboot, the node does not join again: cloud-init runs these commands only once for each machine, and the service for Ignition is skipped when `kubelet.conf` exists.
