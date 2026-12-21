# Install on worker nodes only

Status: superseded by [ADR-0004](./0004-all-nodes-dedicated-port.md).

On a CP node, components that connect to `localhost:6443` reach the local API server, so Proreus is only installed on worker nodes, where it listens on the same `127.0.0.1:6443`. DaemonSets that share one configuration across the cluster (kube-proxy, Cilium) can then use the same address on both kinds of node. RKE2 works the same way.

## Considered Options

- **Install on all nodes (as Talos KubePrism does)**: a CP node can fail over when its own API server is down, but the port conflicts with the API server, and the kubelet on a CP node must not reach an older API server, which would violate the version skew policy.
- **Workers only (chosen)**: smaller scope; kubeadm's `ControlPlaneKubeletLocalMode` (GA in 1.35) takes care of the kubelet on CP nodes.

## Consequences

- When the local API server is down, components on that CP node that use localhost do not fail over. We accept this: that CP node is already broken.
- The local endpoint must use the same port as the API server, and the API server must listen on loopback.
