# Run as root with kubelet's credentials, in a systemd sandbox

Proreus needs an identity to watch the EndpointSlice, and uses the client certificate of kubelet, which only root can read. A dedicated certificate would protect little while Proreus runs as root, because root can read kubelet's certificate anyway, so the two only make sense together. Kubernetes never approves such certificates automatically: every node would need an approval when it joins and again at each renewal. For the first version, we therefore keep root and kubelet's credentials, and let systemd remove what the proxy does not need: all capabilities, and write access to everything except its own state directory.

## Considered Options

- **Root without a sandbox (the proof of concept)**: nothing to set up, but a compromised proxy controls the whole node.
- **Another user with a dedicated certificate**: a compromised proxy could not act as the node. It needs something that approves and renews certificates, and is planned for a later version.
- **Root in a sandbox (chosen)**: works with the files that kubeadm creates, and makes it much harder to change the node through the proxy.

## Consequences

- A compromised proxy can still read kubelet's certificate and act as this node. The sandbox does not prevent that.
- The audit log cannot tell Proreus from kubelet.
- The sandbox only applies to the service. The commands that change the node or the cluster are run by an administrator, outside of it, so they can stay in the same binary.
