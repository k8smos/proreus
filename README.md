# Proreus

Proreus is a small proxy that runs on every node of a kubeadm cluster. It gives kubelet and the other node components a highly available, load-balanced connection to the Kubernetes API servers, without an external load balancer or a virtual IP.

> [!WARNING]
> Proreus has just finished its proof of concept. It met its [acceptance criteria](docs/results.md#acceptance-criteria-of-the-proof-of-concept), but it has not been used in production, and commands and configuration may still change until `v0.1.0`. Do not use it for clusters that matter.

## What it does

- Listens on `127.0.0.1:6543` on each node, and forwards connections to a healthy API server without decrypting them.
- Checks `/readyz` of every API server, and moves connections away from one that fails.
- Follows the cluster when control plane nodes are added or removed.
- Takes over kubelet, and on control plane nodes also the scheduler and controller-manager. kube-proxy can be switched with one command, and Cilium with two Helm values.
- Restores the original addresses when it is uninstalled, or with a command of its own.

It is written in Rust, and uses about 7 MB of memory.

## Get started

- [Try it in kind](docs/tutorials/try-in-kind.md), on your own machine
- [Install it](docs/how-to/install.md) on the nodes of a cluster

Before you install it, read what is [supported, and the limits](docs/reference/support.md).

All guides and references are in the [documentation](docs/README.md). The [design](docs/design.md) explains how proreus works and why. The [results](docs/results.md) show what was tested, and how it performs.

To work on proreus itself, see [Contributing](CONTRIBUTING.md).

## License

[Apache-2.0](LICENSE)
