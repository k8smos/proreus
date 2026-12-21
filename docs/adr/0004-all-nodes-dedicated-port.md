# Install on all nodes, on a port of its own

Supersedes [ADR-0002](./0002-worker-nodes-only.md).

kubeadm points the kubelet of a CP node at the local API server, so when that API server fails, the whole CP node becomes `NotReady`. We now install Proreus on all nodes, listening on `127.0.0.1:6543`, so that components on a CP node can fail over and the failure stays limited to that one API server. The takeover includes controller-manager and scheduler on CP nodes, which would otherwise still fail together with the local API server. Talos KubePrism works the same way.

The concerns of ADR-0002 are handled as follows: a port of its own does not conflict with the API server, and a CP node prefers its local API server, so that its kubelet does not reach an older one during an upgrade.

## Considered Options

- **Workers only, on 6443 (ADR-0002)**: nothing to install on CP nodes, but no failover when the local API server is down.
- **All nodes, on a port of its own (chosen)**.
- **Port 7445 (KubePrism) or 7643**: would work as well. 6543 is easy to remember; the price is that it differs from `6443` by a single digit, that IANA has assigned it to the rarely seen `lds-distrib`, and that some PostgreSQL connection poolers use it.

## Consequences

- A failure of Proreus also affects kubelet, controller-manager and scheduler on CP nodes.
- DaemonSets that share one configuration across the cluster (kube-proxy, Cilium) can only be switched once Proreus runs on all nodes.
- `/etc/hosts` can no longer be used for the takeover, because it cannot change the port.
- If the local API server fails during an upgrade, kubelet, controller-manager and scheduler on that CP node may briefly reach an older API server.
