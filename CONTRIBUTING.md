# Contributing

Everything in this repository is in English: code, logs, documentation and commit messages.

## Checks

Run these before every commit. They must pass without warnings, and the last one needs `cargo-deny`:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- --deny warnings
cargo test --workspace --locked
cargo deny check
```

They enforce, among others:

- No `unsafe` code.
- No `unwrap()` outside tests. Use `expect()` only for what cannot fail, with the reason as its message.
- No dependencies with known vulnerabilities or licenses that are not listed in `deny.toml`.

For a change to installing, removing or switching components, also run the test on a real cluster. It needs [kind](https://kind.sigs.k8s.io/), and takes about half an hour. [tests/kind.rs](tests/kind.rs) explains how to use Podman, or a system other than Linux:

```bash
cargo test --test kind -- --ignored
```

For a change to forwarding, also break CP nodes of a cluster with 3 CP nodes and 2 workers. This takes about 15 minutes and 4 GB of memory:

```bash
cargo test --test kind_failures -- --ignored --nocapture
```

It does not run on pull requests. The [Failures](.github/workflows/failures.yaml) workflow runs it on `main` every day, and on any branch on request: `gh workflow run failures.yaml --ref BRANCH`. If it only fails sometimes, do not just run it again: open an issue with the log.

## Style

Follow the [Google Rust Style Guide](https://google.github.io/styleguide/rustguide.html), except for rules marked for a single codebase, such as Chrome or Fuchsia. Where this file is stricter, it wins.

The tools do not check these rules, so watch for them:

- A `use` statement imports from one module only.
- Types are imported and used by name. Functions of other modules are called with their module: `time::sleep()`.
- Traits that are only needed for their methods are imported inside the function that uses them.

Use the terms in [GLOSSARY.md](GLOSSARY.md), in code as well as in documentation.

## Comments

Improve names and split functions before explaining code in a comment.

| What to explain | Where |
|---|---|
| Why the design is this way | [docs/design.md](docs/design.md), or an ADR in [docs/adr](docs/adr) if the decision is hard to reverse |
| What an item does, and its limits | A doc comment (`///` or `//!`), if it says more than the name and signature |
| Why a line that looks wrong is right | A `//` comment. This is its only use. |

## Design and tests

The code has two bounded contexts, defined in the [glossary](GLOSSARY.md):

| Context | Where | What it may change |
|---|---|---|
| Forwarding | `src/forwarding` | Its own saved list, nothing else on the node or in the cluster |
| Takeover | `src/takeover` | The node, and the cluster where a command needs it. The regular check of the takeover only reads and reports |

They share the local endpoint, the configuration file, logging and serving metrics, and do not use each other's code.

In both, keep policy apart from mechanism:

- **Policy** decides, such as which backend to use or what is left to do for a node client. It takes facts and the time as input and does no other I/O than logging, so that it can be tested alone, like `src/forwarding/backends.rs` and `src/takeover/policy.rs`. A small decision can stay next to its mechanism, as a function of its own.
- **Mechanism** carries it out: sockets, TLS, files, systemd, processes and the Kubernetes API. It collects the facts, but does not decide.

Do not add an abstraction before it has a use:

- A trait needs at least two real implementations, or a test that cannot be written well without it.
- A layer or a module needs more to do than to pass calls on.
- systemd and Kubernetes are not mocked: that would not prove that a real node works. Test the policy alone, and the rest on a real cluster.

Also:

- Start a bug fix with a test that fails because of the bug.
- Explain in the pull request why a new dependency is needed.

## Performance

Low CPU and memory use is a main goal. For a change that affects forwarding, health checks or dependencies, run `bench/compare.sh`, which compares the working tree with `main`, and include the results in the pull request. It needs Podman, with more than 2 GB of memory for the build.

## Commits and pull requests

Use [Conventional Commits](https://www.conventionalcommits.org/), for example `feat: watch the API server list`.

`main` only changes through pull requests that pass CI. Each one is squashed into a single commit: the title of the pull request becomes its subject, and the description its body. So write the title as a Conventional Commit, and explain in the description why the change is needed.

## Releases

A version is first published as a release candidate, and tested as users get it:

1. Publish a release candidate, such as `v0.1.0-rc.2`:
   1. Set the version in `Cargo.toml`, in the download commands in `docs` and in the `examples`, together with `Cargo.lock`, and merge it.
   2. Tag that commit on `main` with the same version, and push the tag. When CI passes, GitHub publishes the binaries as a pre-release.
2. Create the test clusters with the published binaries, and run all [checks on real machines](#checks-on-real-machines), including the full 7 days. Merge the results into [docs/results.md](docs/results.md).
3. If the behavior of the proxy changes after that, publish a new release candidate and run all checks again, including the 7 days.
4. Only when all checks have passed, publish the final version, such as `v0.1.0`, in the same way as in step 1. It may only differ from the last release candidate in the version and the documentation.

### Checks on real machines

Some checks need real machines or a lot of time, so CI does not run them. Each is a script in [tests/release](tests/release), and `--help` explains its options:

| Script | What it checks | Clusters | Time |
|---|---|---|---|
| `nodes.sh` | Reboots, power loss and `kubeadm upgrade` | One each with Debian, Flatcar and Fedora with SELinux enforcing | 15 minutes each |
| `long-run.sh` | Memory, CPU, restarts and warnings, while kubelet's certificate is rotated | Any one of them | 7 days |
| `health-checks.sh` | The load that the health checks of 100 Proreus processes cause on an API server | Any one of them | 4 minutes |

The machines are VMs that you create for this, because the scripts restart them, cut their power and replace certificates. Each cluster needs 3 CP nodes and a worker:

1. Create it with the [examples for provisioning](docs/how-to/provision.md), with the minor version of Kubernetes before the latest one, so that there is something to upgrade to.
2. Install a CNI plugin, and run `proreus enable kube-proxy`.
3. Run `health-checks.sh` and `long-run.sh` before `nodes.sh`, which upgrades the cluster.

The scripts only know what you pass to them: how to reach the nodes with SSH, and for `nodes.sh` two commands that cut the power of a machine and turn it on again:

```bash
tests/release/nodes.sh --cp cp1 --cp cp2 --cp cp3 --worker worker1 \
  --power-off ./power-off.sh --power-on ./power-on.sh \
  --kubernetes 1.38.0 --output nodes.md
```

Each script ends with `PASSED` or `FAILED`, and exits with 0 only if it passed. It writes its results as Markdown. Before you add them to the document, remove the names of the machines, and add what was not tested. If a script fails, do not just run it again: open an issue with its output.
