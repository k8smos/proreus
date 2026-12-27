#!/usr/bin/env bash
# Measures the load that the health checks of many Proreus processes, as many as a
# cluster has nodes, cause on an API server.
#
# Usage: tests/release/health-checks.sh --cp SSH... --worker SSH... --output FILE
#          [--processes NUMBER] [--window SECONDS] [--ssh-config FILE]
#
# --cp, --worker  An SSH destination, repeated for every node of the cluster. The
#                 processes run on the first worker, with the credentials of its
#                 kubelet, and need about 1 GB of memory for 100 of them.
# --processes     100 by default.
# --window        How long to measure, 60 seconds by default: once without the
#                 processes, once with them, and once without them again.
# --output        Where to write the results, as Markdown.
#
# The cluster needs Proreus on every node, with kube-proxy switched. Nothing on it is
# changed: the processes and their files are removed at the end.

# shellcheck disable=SC2046,SC2086 # Lists of nodes are split into words on purpose.
set -eu

here=$(dirname "$0")
# shellcheck source=lib.sh
. "$here/lib.sh"

# What 100 processes may add to the CPU use of an API server, in ms per second: a
# tenth of a CPU. More processes may add more, in proportion.
CPU_LIMIT=100
# The default interval of the health checks, with which the processes run.
INTERVAL=5
# Different in every run, so that the log only contains this one.
UNIT="proreus-health-checks-$$"
DIRECTORY=/run/$UNIT

processes=100 window=60 worker=''

own_option() {
  case $1 in
    --processes) processes=$2 ;;
    --window) window=$2 ;;
    *) return 1 ;;
  esac
}

cleanup() {
  [ -z "$worker" ] || on "$worker" "systemctl stop $UNIT 2>/dev/null || true
    rm -rf $DIRECTORY"
}

# Starts the processes in one unit, so that stopping it ends all of them.
start_processes() {
  # shellcheck disable=SC2016
  on "$worker" '
    count=$1 directory=$2 unit=$3
    binary=$(systemctl show --property ExecStart proreus | sed "s/.*path=\([^ ;]*\).*/\1/")
    seeds=$(sed -n "/^seeds/p" /etc/proreus/config.toml)
    [ ! -e "$directory" ] || { echo "$directory exists already" >&2; exit 1; }
    mkdir "$directory"
    for number in $(seq "$count"); do
      cat > "$directory/$number.toml" <<END
listen = "127.0.0.1:$((20000 + number))"
metrics_listen = "127.0.0.1:$((30000 + number))"
saved_list = "$directory/$number.backends"
$seeds
END
    done
    systemd-run --quiet --unit "$unit" --property LimitNOFILE=65536 sh -c "
      for number in \$(seq $count); do $binary $directory/\$number.toml & done
      wait"' "$processes" "$DIRECTORY" "$UNIT"
}

# Every process runs, has received the API server list, and finds all API servers
# healthy. This also shows that none of them failed several checks in a row.
all_healthy() {
  # shellcheck disable=SC2016
  on "$worker" '
    healthy=0
    for number in $(seq "$1"); do
      curl --silent --max-time 3 "http://127.0.0.1:$((30000 + number))/metrics" > "$3/metrics" || continue
      [ "$(grep -c "^proreus_backend_healthy{.* 1$" "$3/metrics")" -eq "$2" ] || continue
      ! grep -q "^proreus_backend_list_received_timestamp_seconds 0$" "$3/metrics" || continue
      healthy=$((healthy + 1))
    done
    echo "$healthy of $1 processes find all API servers healthy"
    [ "$healthy" -eq "$1" ]' "$processes" "$(count $cps)" "$DIRECTORY"
}

# Prints the time in ms, the CPU time of the API server in ms, and the number and the
# total seconds of its answers to /readyz.
api_server() {
  # shellcheck disable=SC2016
  on "$1" '
    pid=$(pgrep --exact kube-apiserver)
    metrics=$(kubectl --kubeconfig=/etc/kubernetes/admin.conf '"$LOCAL_API_SERVER"' get --raw /metrics |
      grep "^apiserver_request_duration_seconds_\(sum\|count\){.*subresource=\"/readyz\"")
    echo "$(date +%s%3N)" \
      "$(awk -v hertz="$(getconf CLK_TCK)" "{printf \"%d\", (\$14 + \$15) * 1000 / hertz}" "/proc/$pid/stat")" \
      "$(echo "$metrics" | awk "/_count/ {n += \$NF} /_sum/ {s += \$NF} END {print n, s}")"'
}

# measure NAME: writes, for every CP node, the CPU use in ms per second, the checks
# per second and their average duration in ms during the window.
measure() {
  local node
  for node in $cps; do api_server "$node" > "$work/before.$node"; done
  sleep "$window"
  for node in $cps; do
    api_server "$node" | paste -d ' ' "$work/before.$node" - | awk '{
      seconds = ($5 - $1) / 1000; checks = $7 - $3
      printf "%.1f %.1f %.2f\n", ($6 - $2) / seconds, checks / seconds,
        checks ? ($8 - $4) * 1000 / checks : 0
    }' > "$work/$1.$node"
  done
}

parse "$@"
open_cluster
write_heading "$kubernetes"

log "measuring without the processes"
measure first
worker=$(nth 1 $workers)
log "starting $processes processes on $worker"
start_processes
wait_until 120 "all processes are ready" all_healthy
memory=$(on "$worker" "cat \$(systemctl show --property ControlGroup --value $UNIT | sed 's#^#/sys/fs/cgroup#')/cgroup.procs |
  xargs -I PID awk '/^VmRSS:/ {print \$2}' /proc/PID/status | sort -n | awk '{a[NR] = \$1} END {print a[int((NR + 1) / 2)]}'")
log "measuring with them"
measure loaded
all_healthy > "$work/reason" || fail "$(cat "$work/reason")"
failures=$(on "$worker" "journalctl --unit $UNIT --output cat --quiet | grep -c 'is unhealthy' || true")
[ "$failures" -eq 0 ] || fail "$failures times, a process found an API server unhealthy"
cleanup
worker=''
log "measuring without them again"
sleep 5
measure second

result "$processes processes on one worker, each with the default interval of $INTERVAL seconds, checked every API server. Without them, only the $(count $(nodes)) nodes and the probes of kubelet do. Measured for $window seconds each. A process uses $memory kB of memory (median)."
result
result '| API server on | CPU without them, before and after | CPU with them | Difference for each check | Checks per second | Average duration of a check |'
result '|---|---|---|---|---|---|'
limit=$((CPU_LIMIT * processes / 100))
for node in $cps; do
  paste -d ' ' "$work/first.$node" "$work/loaded.$node" "$work/second.$node" |
    awk -v name="$(node_name "$node")" -v limit="$limit" -v expected="$((processes / INTERVAL))" '{
      added = $4 - ($1 + $7) / 2; checks = $5 - ($2 + $8) / 2
      printf "| %s | %.0f and %.0f ms/s | %.0f ms/s | %.1f ms | %.1f, before %.1f | %.1f ms, before %.1f ms |\n",
        name, $1, $7, $4, checks ? added / checks : 0, $5, $2, $6, $3
      # The jitter is up to 20%, but evens out over many checks.
      if (checks < expected * 0.9 || checks > expected * 1.1) {
        print "error: " checks " more checks per second instead of " expected > "/dev/stderr"; bad = 1
      }
      if (added > limit) { print "error: " added " ms/s more CPU" > "/dev/stderr"; bad = 1 }
      exit bad
    }' >> "$output"
done
passed=yes
