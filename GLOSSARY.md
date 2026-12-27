# Proreus

A local entry point to the Kubernetes API on every node, so that node components do not depend on any single control plane node. Named after the officer who commands the bow of an ancient Greek ship and keeps the lookout (πρῳρεύς), the counterpart of the helmsman at the stern (κυβερνήτης, Kubernetes).

## Language

### Contexts

**Forwarding**:
Bringing node clients to a backend: the backend list, health, choosing backends and cutting connections. It never changes a node or the cluster.
_Avoid_: load balancing

The other context is **Takeover**, see [Installation](#installation).

### Nodes and components

**CP node**:
A node that runs kube-apiserver.
_Avoid_: master

**Worker node**:
A node that does not run kube-apiserver.
_Avoid_: agent, slave

**Node client**:
A component that reaches the API through the local endpoint of its own node, such as kubelet, kube-proxy or the Cilium agent.
_Avoid_: downstream, user

### Connections

**Local endpoint**:
The loopback address and port that Proreus listens on, which node clients use as the address of the API server.
_Avoid_: VIP, frontend

**Cluster endpoint**:
The API address set when the cluster was created (`controlPlaneEndpoint`), a name or an IP that all nodes share.
_Avoid_: VIP, API address

**Backend**:
The kube-apiserver of one CP node as a forwarding target, identified by IP and port.
_Avoid_: upstream, server, master

**Local backend**:
The backend on the same CP node as Proreus. A worker node has none.
_Avoid_: local endpoint, self

**Passthrough**:
Forwarding a node client's encrypted traffic to a backend as it is, without terminating TLS.
_Avoid_: L7 proxy, TLS termination

**Claim**:
What a connection holds on the backend it was forwarded to, for as long as it is open. Claims count the connections of a backend, and cutting its connections ends them.
_Avoid_: lease, which is how a node or an API server shows that it is alive

### Lists of backends

**Seed**:
An address given by the user, only used to find the first backend, and again while no known backend is healthy. It is not authoritative.
_Avoid_: static backend, default server

**Backend list**:
The backends that the cluster names at the moment, or the saved list and the seeds until it has done so. The `default/kubernetes` EndpointSlice is the authority.
_Avoid_: pool, member list

**Removed backend**:
A backend that Proreus still knows although it has left the backend list. One that was found by trying the seeds again counts as removed too.
_Avoid_: dead backend, old backend

**Saved list**:
The last usable backend list, kept on disk for the next start.
_Avoid_: cache, state file

### Health

**Health check**:
The `/readyz` request that Proreus sends to a backend as itself, unrelated to passthrough traffic.
_Avoid_: probe

**Healthy backend**:
A backend that passes the health check thresholds and can receive new connections.
_Avoid_: alive, ready

**Fail-open**:
The state in which no known backend is healthy, but traffic is still forwarded and existing connections stay.
_Avoid_: panic mode

### Installation

**Takeover**:
Making kubelet and other node clients of a node that has already joined the cluster go through the local endpoint. It can be undone.
_Avoid_: join, bootstrap, migration

**Address**:
Where a node client connects to reach the API, and the name that it verifies there. It is in the node client's own configuration.
_Avoid_: endpoint alone, which could be the local or the cluster endpoint

**Original address**:
The address of a node client before the takeover.
_Avoid_: old address, previous server

**Restore**:
Undoing the takeover, so that the node clients use their original address again.
_Avoid_: rollback, release, uninstall

**Switch**:
Making kube-proxy use the local endpoint, on all nodes at once. It can be switched back.
_Avoid_: takeover, which is for the node clients of one node

**Reset**:
Something other than Proreus undoing the switch, usually `kubeadm upgrade`.
_Avoid_: restore, switch back
