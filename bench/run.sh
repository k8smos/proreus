#!/bin/sh
# Measures every proxy in target/bench. Runs inside the container that
# compare.sh starts, with the simulated API servers behind a virtual link.
set -eu

rounds=$1
bench=target/bench/bin/bench
proxy=127.0.0.1:6543
servers="10.99.0.1:6443 10.99.0.2:6443 10.99.0.3:6443"
state=$(mktemp -d)
trap 'kill $(jobs -p) 2>/dev/null || true' EXIT

in_backend_network() { nsenter --net=/run/netns/backend "$@"; }

apk add --quiet --no-progress iproute2
ip netns add backend
ip link add front type veth peer name back netns backend
ip addr add 10.99.0.254/24 dev front
ip link set front up
in_backend_network ip link set lo up
in_backend_network ip link set back up
for server in $servers; do
  in_backend_network ip addr add "${server%:*}/24" dev back
done
# shellcheck disable=SC2086
in_backend_network "$bench" backend "$state" $servers &
for _ in $(seq 50); do
  [ -s "$state/kubeconfig" ] && break
  sleep 0.1
done

cat > "$state/config.toml" <<EOF
seeds = ["10.99.0.1", "10.99.0.2", "10.99.0.3"]
kubeconfig = "$state/kubeconfig"
saved_list = "$state/backends"
EOF

start() {
  "$1" "$state/config.toml" > "$state/$(basename "$1").log" 2>&1 &
  pid=$!
  sleep 2
}
stop() {
  kill -KILL "$pid"
  wait "$pid" 2>/dev/null || true
}
cpu_ms() { awk '{print ($14 + $15) * 10}' "/proc/$pid/stat"; }
memory() { awk '/^Rss:|^Private_Dirty:/ {printf "%s %d kB  ", $1, $2}' "/proc/$pid/smaps_rollup"; }
measure() {
  before=$(cpu_ms)
  result=$("$bench" "$@")
  echo "$name | $1 | $result | cpu $(($(cpu_ms) - before)) ms | $(memory)"
}

for _ in $(seq "$rounds"); do
  for path in target/bench/bin/base target/bench/bin/head target/bench/extra/*; do
    [ -x "$path" ] || continue
    name=$(basename "$path")
    start "$path"
    measure idle "$proxy" 3 60
    measure steady "$proxy" 5 20
    measure latency "$proxy" 50000
    measure churn "$proxy" 8 2000
    measure bulk "$proxy" 4 4096
    measure busy "$proxy" 2 10
    stop

    start "$path"
    "$bench" idle "$proxy" 1000 12 > /dev/null &
    idle=$!
    sleep 8
    echo "$name | 1000 idle connections | $(memory)"
    wait "$idle"
    stop
  done
done
grep -iE "warn|error" "$state"/*.log || true
