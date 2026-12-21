# Forward with L4 passthrough, without terminating TLS

kubelet proves its identity to kube-apiserver with a client certificate. If the proxy terminated TLS, the API server would no longer see that certificate, so the proxy would need a highly privileged credential that can act for other identities, on every node. One compromised node could then endanger the whole cluster. We therefore forward the encrypted traffic only, and balance connections rather than requests.

## Considered Options

- **L7 proxy**: could balance each request, but has the identity and privilege problem above.
- **L4 passthrough (chosen)**: the API server sees the real identity, and the proxy needs no high privileges.

## Consequences

- A long-lived connection stays on one backend; spreading connections again relies on the API server's `--goaway-chance`.
- `/readyz` health checks still work: they are separate HTTPS requests by the proxy itself, and need no access to the forwarded traffic.
