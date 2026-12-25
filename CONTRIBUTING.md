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

For a change to installing, removing or switching components, also run the test on a real cluster. It needs [kind](https://kind.sigs.k8s.io/), and takes a few minutes. [tests/kind.rs](tests/kind.rs) explains how to use Podman, or a system other than Linux:

```bash
cargo test --test kind -- --ignored
```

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

- Keep decisions apart from network and time, so that they can be tested alone, like `src/pool.rs`.
- Start a bug fix with a test that fails because of the bug.
- Explain in the pull request why a new dependency is needed.

## Performance

Low CPU and memory use is a main goal. For a change that affects forwarding, health checks or dependencies, run `bench/compare.sh`, which compares the working tree with `main`, and include the results in the pull request. It needs Podman, with more than 2 GB of memory for the build.

## Commits and pull requests

Use [Conventional Commits](https://www.conventionalcommits.org/), for example `feat: watch the API server list`.

`main` only changes through pull requests that pass CI. Each one is squashed into a single commit: the title of the pull request becomes its subject, and the description its body. So write the title as a Conventional Commit, and explain in the description why the change is needed.

## Releases

1. Set the version in `Cargo.toml` and in the download commands in `docs`, together with `Cargo.lock`, and merge it.
2. Tag that commit on `main` with the same version, such as `v0.1.0`, and push the tag. When CI passes, GitHub publishes the binaries as a pre-release.
