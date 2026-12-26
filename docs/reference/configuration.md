# Configuration

Proreus reads `/etc/proreus/config.toml` when it starts. After a change, run `systemctl restart proreus`. An unknown key is an error.

[config.example.toml](../../config.example.toml) contains all keys with their defaults.

| Key | Default | Meaning |
|---|---|---|
| `listen` | `"127.0.0.1:6543"` | Where node components connect. It must be a loopback address. |
| `metrics_listen` | Not set | Where to serve [metrics](metrics.md). They are off without it. |
| `seeds` | Required | IPs or host names of API servers, with an optional port (6443 by default). Used until the cluster provides the list, and again while no known API server is healthy. |
| `kubeconfig` | `"/etc/kubernetes/kubelet.conf"` | The identity for health checks and for reading the list of API servers. Its `server` is ignored. The file, and the files it refers to, must belong to root or be readable by everyone. |
| `saved_list` | `"/var/lib/proreus/backends"` | Where to keep the last known list for the next start. The service can only write below `/var/lib/proreus`. |
| `log_level` | `"info"` | `trace`, `debug`, `info`, `warn` or `error` |
| `log_format` | `"text"` | `text` or `json` |

The service has no capabilities, so `listen` and `metrics_listen` need a port from 1024 on. `proreus install` refuses other ports, and a `saved_list` outside `/var/lib/proreus`, before it changes anything.

To change `listen`, uninstall proreus first and install it again afterwards. Otherwise the components keep using the old address.

## `[health]`

How often proreus requests `/readyz` from each API server, and what follows from the answers.

| Key | Default | Meaning |
|---|---|---|
| `interval_ms` | `5000` | Time between checks, varied by up to 20% |
| `all_unhealthy_interval_ms` | `1000` | The same, while no API server is healthy |
| `timeout_ms` | `3000` | Limit for one check |
| `failure_threshold` | `3` | Failures in a row that make an API server unhealthy |
| `success_threshold` | `2` | Successes in a row that make it healthy again |

## `[connection]`

| Key | Default | Meaning |
|---|---|---|
| `dial_timeout_ms` | `2000` | Limit for connecting to an API server, before the next one is tried |
| `tcp_user_timeout_ms` | `30000` | Closes a connection when sent data stays unacknowledged for this long |
| `not_ready_grace_ms` | `15000` | How long connections stay on an API server that is alive but not ready |
| `removed_grace_ms` | `30000` | How long connections stay on an API server that left the list. They stay longer until a healthy one in the list passes its checks |
