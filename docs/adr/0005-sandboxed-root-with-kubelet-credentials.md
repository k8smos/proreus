# Run as root with kubelet's credentials, in a systemd sandbox

Proreus needs an identity to watch the EndpointSlice, and uses the client certificate of kubelet, which only root can read. A dedicated certificate would protect little while Proreus runs as root, because root can read kubelet's certificate anyway, so the two only make sense together. Kubernetes never approves such certificates automatically: every node would need an approval when it joins and again at each renewal. For the first version, we therefore keep root and kubelet's credentials, and let systemd remove what the proxy does not need: all capabilities, and write access to everything except its own state directory.

## Considered Options

- **Root without a sandbox (the proof of concept)**: nothing to set up, but a compromised proxy controls the whole node.
- **Another user with a dedicated certificate**: a compromised proxy could not act as the node. It needs something that approves and renews certificates, and is planned for a later version.
- **Root in a sandbox (chosen)**: works with the files that kubeadm creates, and makes it much harder to change the node through the proxy.

## Consequences

- A compromised proxy can still read kubelet's certificate and act as this node. The sandbox does not prevent that.
- On a CP node, it can also read `admin.conf`, `controller-manager.conf` and the private key of the cluster CA, and so control the whole cluster. The sandbox protects the node from changes, not the secrets on it. See below for why we accept this.
- The audit log cannot tell Proreus from kubelet.
- The sandbox only applies to the service. The commands that change the node or the cluster are run by an administrator, outside of it, so they can stay in the same binary.

## Why the first version accepts the risk on CP nodes

- **Hiding single files would not solve it.** The proxy reads `controller-manager.conf` to check the takeover, not only at startup but, with [#12](https://github.com/k8smos/proreus/issues/12), every 5 minutes. It needs access to the file all the time, and these credentials alone are enough to take control of the cluster. Hiding only `admin.conf` and the CA key would suggest a protection that does not exist.
- **The real solution is to run without root**, so that the proxy cannot read any of these files. This needs the dedicated certificate described above, and the check of the takeover has to work without reading the credentials. It is planned for a later version, see [#20](https://github.com/k8smos/proreus/issues/20).
- **Leaving out CP nodes would cost too much.** Their components would again depend on the local API server alone, see [ADR-0004](0004-all-nodes-dedicated-port.md).
- **The proxy is hard to attack.** It only listens on loopback, apart from the optional metrics, does not decrypt the traffic that it forwards, and is written in Rust without `unsafe` code of its own. This makes an attack less likely, but not less severe.

Whoever cannot accept this risk should not run this version on CP nodes.
