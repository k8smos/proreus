#!/bin/sh
# Compares the working tree with another revision, in a Podman container.
# Usage: bench/compare.sh [REVISION] [ROUNDS]
#
# To compare something else as well, put an executable that takes proreus's
# config file as its only argument in target/bench/extra/.
set -eu

revision=${1:-main}
rounds=${2:-3}
cd "$(git rev-parse --show-toplevel)"
out=target/bench

rm -rf "$out/base-source" "$out/bin"
mkdir -p "$out/base-source" "$out/bin" "$out/extra"
git archive "$revision" | tar -x -C "$out/base-source"

podman run --rm -v "$PWD:/source" \
  -v proreus-bench-registry:/usr/local/cargo/registry \
  -v proreus-bench-target:/build -e CARGO_TARGET_DIR=/build \
  docker.io/library/rust:1-alpine sh -euc '
    export RUSTUP_TOOLCHAIN=$(rustup toolchain list | head -1 | cut -d" " -f1)
    apk add --quiet --no-progress cmake g++ linux-headers make musl-dev perl
    bin=/source/target/bench/bin
    cd /source/target/bench/base-source
    cargo build --quiet --release --locked --bin proreus
    cp /build/release/proreus "$bin/base"
    cd /source
    cargo build --quiet --release --locked --workspace
    cp /build/release/proreus "$bin/head"
    cp /build/release/bench "$bin/bench"
  '
podman run --rm --privileged -v "$PWD:/source:ro" -w /source \
  docker.io/library/alpine:3 sh bench/run.sh "$rounds"
