# Configuration

Proreus reads `/etc/proreus/config.toml` when it starts. After a change, run `systemctl restart proreus`, which [briefly interrupts](../how-to/install.md#update-proreus) the API access of the node. An unknown key is an error, and proreus does not start. This includes the keys that [`v0.1.0-rc.1` had](../how-to/install.md#upgrade-from-v010-rc1).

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

| Key | Default | Meaning |
|---|---|---|
| `interval_ms` | `5000` | Time between requests for `/readyz` to each API server, varied by up to 20%. While no API server is healthy, it is at most 1 second, varied in the same way |

A longer interval puts less load on the API servers, but failures are noticed later. From about 10 seconds, this has [more consequences](../design.md#fixed-values). All other values for health checks and connections are fixed, see [Fixed values](../design.md#fixed-values).
