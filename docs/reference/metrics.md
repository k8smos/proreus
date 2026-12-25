# Metrics

Proreus serves metrics in the Prometheus text format at `GET /metrics`, on the address in [`metrics_listen`](configuration.md). They are off by default.

There is no TLS and no login. With an address that other machines can reach, limit who may connect with a firewall.

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `proreus_backend_healthy` | Gauge | `backend` | 1 if the API server passes its health checks, otherwise 0 |
| `proreus_backend_connections` | Gauge | `backend` | Connections that are forwarded to the API server now |
| `proreus_backend_connect_failures_total` | Counter | `backend` | Failed attempts to connect to the API server |
| `proreus_rejected_connections_total` | Counter | | Connections closed because no API server was reachable |
| `proreus_backend_list_received_timestamp_seconds` | Gauge | | When the cluster last sent the list of API servers, as a Unix time. 0 if it has not since the start. |

`backend` is the address of the API server, such as `10.0.0.11:6443`. Only API servers in the current list are shown. While none of them is healthy, Proreus may use one that has left the list, which does not appear here.
