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
| `proreus_takeover_in_place` | Gauge | `node_client` | 1 if the component is set to use proreus, 0 if it is not, or if its kubeconfig cannot be read. Checked every 5 minutes. |

`backend` is the address of the API server, such as `10.0.0.11:6443`. Only API servers in the current list are shown. While none of them is healthy, Proreus may use one that has left the list, which does not appear here.

`node_client` is `kubelet`, `kube-scheduler` or `kube-controller-manager`. A component without a kubeconfig on this node has no value. When the value is 0, the log contains a warning with the reason. To repair it, run `proreus install` again, or `proreus takeover` if you deployed proreus without `install`.

On control plane nodes, `node_client` can also be `kube-proxy`, once it has been [switched](../how-to/switch-kube-proxy.md). The value is 0 if something has reset it, usually `kubeadm upgrade`. This takes two checks to notice. To repair it, run `proreus enable kube-proxy`.

The value for `kube-proxy` disappears within about 10 minutes after you switch it back with `disable`. The same happens after a reset if somebody has deleted the Role or the RoleBinding `proreus-kube-proxy` in `kube-system`: proreus can then no longer notice the reset. `proreus enable kube-proxy` creates them again, and repairs the reset.
