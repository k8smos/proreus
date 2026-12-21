# Proreus

Proreus is a small proxy that runs on every node of a kubeadm cluster. It gives kubelet and the other node components a highly available, load-balanced connection to the Kubernetes API servers, without an external load balancer or a virtual IP.

> [!WARNING]
> Proreus has just finished its proof of concept. All acceptance criteria of the design are met, but it has not been used in production, there are no releases yet, and commands and configuration may still change. Do not use it for clusters that matter.

## What it does

- Listens on `127.0.0.1:6543` on each node, and forwards connections to a healthy API server without decrypting them.
- Checks `/readyz` of every API server, and moves connections away from one that fails.
- Follows the cluster when control plane nodes are added or removed.
- Takes over kubelet, and on control plane nodes also the scheduler and controller-manager. kube-proxy can be switched with one command, and Cilium with two Helm values.
- Restores the original addresses when it is uninstalled.

It is written in Rust, and uses about 7 MB of memory.

## Try it

There are no binaries yet, so build one on Linux with `cargo build --release`, and copy `target/release/proreus` to `/usr/local/bin` on every node. Then, as root:

```bash
# On every node, starting with a control plane node
proreus install

# On one control plane node, once all nodes have proreus
proreus enable kube-proxy
```

To remove it again:

```bash
# On one control plane node
proreus disable kube-proxy

# On every node
proreus uninstall
```

## Documentation

- [Design](docs/design.md): how it works and why, what was tested, and how it performs
- [Example configuration](config.example.toml)
- [Glossary](GLOSSARY.md)
- [Contributing](CONTRIBUTING.md)

User documentation will follow with the first release.

## License

[Apache-2.0](LICENSE)
