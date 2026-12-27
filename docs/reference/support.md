# Support and limits

What proreus `0.1.x` supports, what was tested, and what it does not do. A CP node is a control plane node.

## Supported

| | |
|---|---|
| Kubernetes | Clusters created with kubeadm, 1.36 to 1.38 |
| Operating system | Distributions with systemd 249 or later that can run these versions of Kubernetes |
| Network | IPv4 |
| Size | Up to 100 nodes |

Not supported:

- IPv6 and dual-stack
- Kubernetes 1.35 and earlier
- Talos, which has KubePrism for the same purpose, and Bottlerocket
- [Upgrading directly from `v0.1.0-rc.1`](../how-to/install.md#upgrade-from-v010-rc1)

## Tested

The [results](../results.md) contain every test, with its versions and dates. In short:

| | Tested with |
|---|---|
| Kubernetes | 1.36, 1.37 and 1.38, and upgrades with `kubeadm upgrade` from 1.36 to 1.37 and from 1.37 to 1.38 |
| Operating system | Debian 13, Flatcar 4757.2.5 and 4757.2.6, and Fedora 45 with SELinux enforcing |
| CNI plugin | flannel and kindnet with kube-proxy, and Cilium 1.20.6 instead of kube-proxy |
| Provisioning | The examples for cloud-init, Ignition and Cluster API, the last one only with the Docker provider |
| Size | Clusters of up to 6 nodes. For 100 nodes, only the load that their health checks cause was measured, with 100 processes on one node |

Not tested:

- RHEL and its derivatives
- Physical machines, and x86_64 on virtual machines. On x86_64, only the automatic tests run, in kind
- The download from GitHub: the tests used binaries from CI
- The full run of 7 days that is planned before `v0.1.0`. So far, it was only run for 30 minutes
- SELinux for containers (`enable_selinux` in containerd)

## Limits

**Availability**

- When proreus itself does not run, there is no fallback: the components of this node have no API access until systemd has started it again. If this takes longer, the node becomes `NotReady`, as with any loss of the API.
- [Updating or restarting](../how-to/install.md#update-proreus) proreus interrupts the connections of this node.
- A failed API server is noticed after 10 to 25 seconds with the default settings. Connections to it can hang until then.
- When etcd has no quorum, proreus cannot help. A CP node that restarts at that time can start its etcd [a few minutes late](../results.md#on-flatcar), but recovers by itself.

**Security**

- The service runs as root in a sandbox, and can [still read kubelet's credentials](../how-to/install.md#know-what-the-service-can-do). On a CP node, whoever controls it can control the whole cluster.
- Running without root, or with a certificate of its own that proreus issues and renews, is not possible yet.

**Operation**

- Proreus reports when a component bypasses it, but does not repair this by itself.
- With Kubernetes 1.36, or without the kubeadm patch, `kubeadm upgrade` [resets kube-proxy](../how-to/upgrade-the-cluster.md).
- Once kube-proxy or Cilium use proreus, every new node needs proreus too.
- There is no command for Cilium, only [a guide](../how-to/use-with-cilium.md).
- Proreus has no endpoint that reports its own state. [Check the path to the API](../how-to/install.md#check-the-path-to-the-api) with `curl` instead.
- Proreus only serves the components of its own node. `kubectl` on other machines, CI and joining nodes keep using the [cluster endpoint](../design.md#recommendations-for-the-cluster-endpoint).

## Compatibility

From `v0.1.0` on, [commands](commands.md) and [configuration](configuration.md) stay compatible within `0.1.x`: what works with one of these versions also works with every later one, so you can update without changing your scripts or configuration files.

- `0.2.0` may break this. Its release notes will say what to change.
- A release candidate, such as `v0.1.0-rc.2`, does not promise this yet.
