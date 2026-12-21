# Use tokio and kube-rs, not Pingora

The project first planned to use Pingora. Its strength is HTTP proxying, but we use L4 passthrough (see [ADR-0001](./0001-l4-passthrough.md)) and would only use its health checks and backend selection. Watching the EndpointSlice needs a Kubernetes client either way, and we would still have to write L4 forwarding and the cutting of connections. We therefore use `tokio` and `kube-rs` directly, with one framework less.

## Considered Options

- **Pingora**: has a built-in `HttpHealthCheck`, which supports private CAs. Its network I/O is built on tokio too, and L4 forwarding, with one connection out for each one in, cannot use its shared upstream connections. We measured it as well, see below.
- **tokio and kube-rs (chosen)**: we write the health checks ourselves, which is little code.

## Measurements (2026-12-21)

A minimal L4 proxy on Pingora 0.9.1, with health checks and least-connections selection, against the first version of Proreus, which had the same features and no EndpointSlice watch yet. Both ran on one forwarding thread, in a 5-CPU arm64 VM with simulated API servers. The values are averages of two rounds; the memory of Pingora with 8 KiB buffers was measured once.

| | Proreus | Pingora, 8 KiB buffers | Pingora, 64 KiB buffers |
|---|---|---|---|
| CPU in 60 s with 3 idle connections | 60 ms | 375 ms | 385 ms |
| Memory (RSS) | 3.0 MB | 3.9 MB | 3.9 MB |
| Memory with 1,000 idle connections | 4.8 MB | 47 MB | 58 MB |
| Median latency of a 1 KiB request | 100 µs | 103 µs | 101 µs |
| New connections per second | 23,700 | 15,800 | 13,400 |
| Bulk transfer | 6.5 GB/s | 2.0 GB/s | 4.9 GB/s |

These numbers are only indicative: the Pingora version was a throwaway that nobody tuned. Its bulk transfer depends mostly on the size of the copy buffer. Its memory for idle connections does not: smaller buffers only saved 11 MB.

## Consequences

- If we ever terminate TLS and forward at L7, Pingora should be considered again.
