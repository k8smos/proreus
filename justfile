# List the recipes
default:
    @just --list

# Run every check that a change must pass
check:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets --locked -- --deny warnings
    cargo test --workspace --locked
    cargo deny check

# Compare CPU, memory and speed with another revision (needs Podman)
bench revision="main" rounds="3":
    bench/compare.sh {{ revision }} {{ rounds }}
