# shellcheck shell=bash
# Sourced files share variables and functions with the checks.
# shellcheck disable=SC2034
# Shared by the checks in this directory. Source it, then call `parse` and `open_cluster`.
#
# The machines are the nodes of an existing kubeadm cluster with Proreus. They are
# only reached through SSH, as a user that is root or may use sudo without a password.
# The API servers and Proreus listen on their default ports.

# Otherwise a machine that does not answer could look like one without any load.
set -o pipefail

LOCAL_ENDPOINT=127.0.0.1:6543
LOCAL_API_SERVER="--server=https://127.0.0.1:6443 --tls-server-name=kubernetes"
# For everything that has no limit in the design, such as the boot of a machine.
RECOVERY_LIMIT=300

cps='' workers='' output='' ssh_config=''

usage() {
  # The comment at the top of the script is its documentation.
  sed -n '2,/^$/s/^# \{0,1\}//p' "$0"
  exit "$1"
}

# Handles the options that all checks share. `own_option` handles the others: it
# gets an option and its value, and fails if it does not know the option.
parse() {
  while [ $# -gt 0 ]; do
    [ "$1" != --help ] || usage 0
    [ $# -ge 2 ] || { echo "$1 needs a value" >&2; exit 2; }
    case $1 in
      --cp) cps="$cps $2" ;;
      --worker) workers="$workers $2" ;;
      --ssh-config) ssh_config=$2 ;;
      --output) output=$2 ;;
      *) own_option "$1" "$2" || { echo "unknown option $1" >&2; exit 2; } ;;
    esac
    shift 2
  done
  [ -n "$cps" ] && [ -n "$workers" ] && [ -n "$output" ] || usage 2 >&2
}

# From here on, the check ends with a result.
begin() {
  # The results are written step by step, and only complete with the last line.
  : > "$output"
  work=$(mktemp -d)
  passed=no
  trap finish EXIT
  trap 'exit 130' INT TERM
}

# Runs at the end of every check, whatever ended it.
finish() {
  local status=$?
  trap - EXIT
  cleanup || status=1
  rm -r "$work"
  if [ "$passed" = yes ] && [ "$status" -eq 0 ]; then
    log "PASSED, results in $output"
    exit 0
  fi
  printf '\n**Failed**, so these results are incomplete.\n' >> "$output"
  [ ! -e "$work.reason" ] || { result; cat "$work.reason" >> "$output"; }
  rm -f "$work.reason"
  log "FAILED, incomplete results in $output"
  exit 1
}

# Checks that change something outside the cluster's own state replace this.
cleanup() { :; }

log() { echo "$(date +%H:%M:%S) $*" >&2; }
fail() { log "error: $*"; echo "$*" > "$work.reason"; exit 1; }
result() { printf '%s\n' "$*" >> "$output"; }

nodes() { echo "$cps $workers"; }
count() { echo $#; }
# nth NUMBER ITEM...
nth() { shift "$1"; echo "$1"; }

# on DESTINATION SCRIPT [ARGUMENT]...: runs a script as root.
on() {
  local destination=$1 script=$2
  shift 2
  # The arguments must not contain spaces or quotes.
  printf '%s\n' "$script" | ssh ${ssh_config:+-F "$ssh_config"} \
    -o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=5 -o ServerAliveCountMax=3 \
    "$destination" "if [ \$(id -u) = 0 ]; then sh -eu -s $*; else sudo -n sh -eu -s $*; fi"
}

# kubectl_on CP_NODE ARGUMENTS: uses the API server of that CP node, without Proreus.
kubectl_on() {
  on "$1" "kubectl --kubeconfig=/etc/kubernetes/admin.conf --request-timeout=5s \
    $LOCAL_API_SERVER $2"
}

# wait_until SECONDS WHAT COMMAND...: tries again until the command succeeds. The
# command explains on standard output or standard error why it did not.
wait_until() {
  local limit=$1 what=$2 start
  start=$(date +%s)
  shift 2
  until "$@" > "$work/reason" 2>&1; do
    if [ $(($(date +%s) - start)) -ge "$limit" ]; then
      fail "not within $limit seconds: $what: $(cat "$work/reason")"
    fi
    sleep 2
  done
}

# Prints the name, the Ready condition and its last change for every node.
readiness() {
  kubectl_on "$1" "get nodes --output jsonpath='{range .items[*]}{.metadata.name} \
{.status.conditions[?(@.type==\"Ready\")].status} \
{.status.conditions[?(@.type==\"Ready\")].lastTransitionTime}{\"\\n\"}{end}'"
}

# all_ready CP_NODE
all_ready() {
  readiness "$1" > "$work/ready" || return 1
  cat "$work/ready"
  # shellcheck disable=SC2046
  [ "$(grep -c ' True ' "$work/ready")" -eq "$(count $(nodes))" ]
}

node_name() { cat "$work/name.$1"; }

is_cp() { case " $cps " in *" $1 "*) ;; *) return 1 ;; esac; }

# Every node client of the node has connections to the API, and only through the
# local endpoint. `Ready` does not prove this, see docs/design.md.
uses_proreus() {
  local clients='kubelet kube-proxy'
  ! is_cp "$1" || clients="$clients kube-scheduler kube-controller"
  # shellcheck disable=SC2016
  on "$1" '
    local_endpoint=$1
    shift
    connections=$(ss -Htnp state established)
    for client; do
      addresses=$(echo "$connections" | grep "\"$client\"" | awk "{print \$4}" |
        grep -E ":(6443|6543)$" | sort -u || true)
      if [ "$addresses" != "$local_endpoint" ]; then
        echo "$client uses:" $addresses
        exit 1
      fi
    done' "$LOCAL_ENDPOINT" "$clients"
}

# Lists of nodes are split into words on purpose, here and in the checks.
# shellcheck disable=SC2086
all_use_proreus() {
  local node
  wait_until "$RECOVERY_LIMIT" "all nodes are Ready" all_ready "$first_cp"
  for node in $(nodes); do
    wait_until "$RECOVERY_LIMIT" "$node uses Proreus" uses_proreus "$node"
  done
}

# Checks the machines, and learns their names in the cluster.
open_cluster() {
  local node
  begin
  : > "$work/systems"
  for node in $(nodes); do
    # shellcheck disable=SC2016
    on "$node" '
      . /etc/os-release
      case $ID in
        fedora)
          [ "$(getenforce)" = Enforcing ] || { echo "SELinux is not enforcing" >&2; exit 1; }
          PRETTY_NAME="$PRETTY_NAME, SELinux enforcing" ;;
      esac
      systemctl is-active --quiet proreus || { echo "Proreus does not run" >&2; exit 1; }
      binary=$(systemctl show --property ExecStart proreus | sed "s/.*path=\([^ ;]*\).*/\1/")
      echo "$PRETTY_NAME, $(uname -m)"
      echo "$(containerd --version | awk "{print \$3}" | sed "s/^v//")"
      echo "$("$binary" --version | awk "{print \$2}")"
      hostname | tr "[:upper:]" "[:lower:]"' > "$work/node" || fail "$node cannot be used"
    head -3 "$work/node" | tr '\n' '|' >> "$work/systems"
    echo >> "$work/systems"
    tail -1 "$work/node" > "$work/name.$node"
  done
  [ "$(sort -u "$work/systems" | wc -l)" -eq 1 ] ||
    fail "the nodes differ: $(sort -u "$work/systems")"
  IFS='|' read -r system containerd proreus _ < "$work/systems"

  first_cp=$(nth 1 $cps)
  wait_until "$RECOVERY_LIMIT" "all nodes are Ready" all_ready "$first_cp"
  for node in $(nodes); do
    grep -q "^$(node_name "$node") " "$work/ready" || fail "$node is not in the cluster"
    wait_until 60 "$node uses Proreus" uses_proreus "$node"
  done
  # A node can be Ready although its Pods get no network. The upgrade needs one.
  kubectl_on "$first_cp" 'rollout status --timeout=60s --request-timeout=0 \
    --namespace kube-system deployment coredns' > /dev/null || fail "CoreDNS does not run"
  kubernetes=$(kubectl_on "$first_cp" \
    "get nodes --output jsonpath='{.items[*].status.nodeInfo.kubeletVersion}'" |
    tr ' ' '\n' | sort -u)
  [ "$(echo "$kubernetes" | wc -l)" -eq 1 ] || fail "kubelet versions differ: $kubernetes"
  kubernetes=${kubernetes#v}
  cluster="CP nodes: $(count $cps), workers: $(count $workers). $system, containerd $containerd"
  log "$cluster, Kubernetes $kubernetes, Proreus $proreus"
}

# Starts the part of the results for the cluster, in the form of docs/results.md.
write_heading() {
  result "$(date +%Y-%m-%d), Proreus $proreus."
  result
  result "$cluster, Kubernetes $1."
  result
}
