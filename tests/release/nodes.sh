#!/usr/bin/env bash
# Reboots the nodes of a cluster, cuts their power and upgrades Kubernetes, and
# checks that all node clients keep using Proreus.
#
# Usage: tests/release/nodes.sh --cp SSH... --worker SSH... --power-off COMMAND
#          --power-on COMMAND --kubernetes VERSION --output FILE [--ssh-config FILE]
#
# --cp, --worker  An SSH destination, repeated for every node of the cluster. The
#                 power is cut at the first CP node and at the first worker.
# --power-off     Cuts the power at once, without a shutdown. Runs on this machine
#                 with the SSH destination as its argument, as does --power-on.
# --kubernetes    The version to upgrade to, such as 1.38.0.
# --output        Where to write the results, as Markdown.
#
# The cluster needs at least 3 CP nodes, so that etcd survives the loss of one, and
# Proreus on every node, with kube-proxy switched. All nodes run Debian, Fedora
# with SELinux enforcing, or Flatcar, with Kubernetes installed as in examples/.
# Takes about 15 minutes. The nodes are changed: use a cluster made for this.

# shellcheck disable=SC2046,SC2086 # Lists of nodes are split into words on purpose.
set -eu

here=$(dirname "$0")
# shellcheck source=lib.sh
. "$here/lib.sh"

# Connections are cut up to 25 seconds after a CP node dies, and some time to look.
CUT_LIMIT=60
# A node becomes NotReady 50 seconds after its last heartbeat. If the leading
# controller-manager fails as well, it takes about 15 seconds longer.
FAILURE_DURATION=90
PATCHES=/etc/kubernetes/patches
PATCH="$here/../../deploy/kubeadm-patches/kubeproxydaemonset+strategic.json"

power_off='' power_on='' target='' off=''

own_option() {
  case $1 in
    --power-off) power_off=$2 ;;
    --power-on) power_on=$2 ;;
    --kubernetes) target=${2#v} ;;
    *) return 1 ;;
  esac
}

cleanup() {
  [ -z "$off" ] || $power_on "$off" || log "$off is still without power"
}

boot_id() { on "$1" 'cat /proc/sys/kernel/random/boot_id'; }

# rebooted NODE BOOT_ID: the node has started since it had this boot ID.
rebooted() {
  local now
  now=$(boot_id "$1") || return 1
  echo "boot ID $now"
  [ "$now" != "$2" ]
}

# Proreus has not been started again by systemd since the node booted.
never_failed() {
  local restarts
  restarts=$(on "$1" 'systemctl show --property NRestarts --value proreus')
  [ "$restarts" -eq 0 ] || fail "Proreus on $1 was restarted $restarts times"
}

wait_for_recovery() {
  local node
  wait_until "$RECOVERY_LIMIT" "all nodes are Ready" all_ready "$first_cp"
  for node in $(nodes); do
    wait_until "$RECOVERY_LIMIT" "$node uses Proreus" uses_proreus "$node"
    never_failed "$node"
  done
}

reboot_nodes() {
  local node
  for node; do
    boot_id "$node" > "$work/boot.$node"
    # The connection may end before the command does.
    on "$node" 'systemctl reboot' || true
  done
  for node; do
    wait_until "$RECOVERY_LIMIT" "$node reboots" rebooted "$node" "$(cat "$work/boot.$node")"
  done
  wait_for_recovery
}

# not_connected NODE ADDRESS: Proreus has no connection to the API server there.
not_connected() {
  # Health checks only have one for a moment.
  # shellcheck disable=SC2016
  on "$1" '! ss -Htnp state established dst "$1" | grep "\"proreus\""' "$2"
}

address() {
  kubectl_on "$first_cp" "get node $(node_name "$1") \
    --output jsonpath='{.status.addresses[?(@.type==\"InternalIP\")].address}'"
}

# cut_power NODE OBSERVER: the other nodes must not notice.
cut_power() {
  local lost=$1 observer=$2 address boot start node
  address=$(address "$lost")
  boot=$(boot_id "$lost")
  readiness "$observer" | grep -v "^$(node_name "$lost") " > "$work/before"
  start=$(date +%s)
  off=$lost
  $power_off "$lost"
  if is_cp "$lost"; then
    for node in $(nodes); do
      [ "$node" = "$lost" ] ||
        wait_until "$CUT_LIMIT" "$node has no connection to $lost" not_connected "$node" "$address"
    done
    cut=$(($(date +%s) - start))
  fi
  while [ $(($(date +%s) - start)) -lt "$FAILURE_DURATION" ]; do sleep 1; done
  readiness "$observer" > "$work/now"
  grep "^$(node_name "$lost") " "$work/now" | grep -qv ' True ' ||
    fail "$lost is still Ready, so its power was not cut"
  grep -v "^$(node_name "$lost") " "$work/now" | diff "$work/before" - >&2 ||
    fail "other nodes were not Ready while $lost was without power"
  for node in $(nodes); do
    [ "$node" = "$lost" ] || wait_until 30 "$node uses Proreus" uses_proreus "$node"
  done
  $power_on "$lost"
  off=''
  wait_until "$RECOVERY_LIMIT" "$lost starts" rebooted "$lost" "$boot"
  wait_for_recovery
}

# The addresses that the node clients use. A worker only has the first file.
servers() {
  on "$1" 'cd /etc/kubernetes
    grep --no-messages server: kubelet.conf controller-manager.conf scheduler.conf || [ $? -eq 2 ]'
}

# install_packages NODE PACKAGE...: installs these packages of the target version.
install_packages() {
  local destination=$1
  shift
  # shellcheck disable=SC2016
  on "$destination" '
    version=$1 minor=v${1%.*}
    shift
    . /etc/os-release
    case $ID in
      debian)
        export DEBIAN_FRONTEND=noninteractive
        sed -i "s#/v[0-9.]*/deb/#/$minor/deb/#" $(grep -l pkgs.k8s.io -r /etc/apt/sources.list.d)
        apt-get --quiet=2 --option DPkg::Lock::Timeout=300 update
        for package; do set -- "$@" "$package=$version-*"; shift; done
        apt-get --quiet=2 --option DPkg::Lock::Timeout=300 --allow-change-held-packages \
          install --yes "$@"
        apt-mark hold kubeadm kubectl kubelet ;;
      fedora)
        sed -i "s#/v[0-9.]*/rpm/#/$minor/rpm/#" $(grep -l pkgs.k8s.io -r /etc/yum.repos.d)
        for package; do set -- "$@" "$package-$version"; shift; done
        dnf install --quiet --assumeyes "$@" ;;
      flatcar)
        # One system extension contains all of them. A running kubelet does not notice.
        case $(uname -m) in aarch64) arch=arm64 ;; *) arch=x86-64 ;; esac
        name=kubernetes-v$version-$arch.raw
        [ "$(readlink /etc/extensions/kubernetes.raw)" != "/opt/extensions/$name" ] || exit 0
        cd /opt/extensions
        curl -fsSLO "https://extensions.flatcar.org/extensions/$name"
        curl -fsSL https://extensions.flatcar.org/extensions/SHA256SUMS |
          grep " $name\$" | sha256sum --check
        ln -sf "/opt/extensions/$name" /etc/extensions/kubernetes.raw
        systemd-sysext refresh ;;
      *) echo "cannot upgrade $ID" >&2; exit 1 ;;
    esac' "$target" "$@" > "$work/packages" 2>&1 || fail "$destination: $(cat "$work/packages")"
}

has_version() {
  kubectl_on "$first_cp" "get node $(node_name "$1") \
    --output jsonpath='{.status.nodeInfo.kubeletVersion}'" > "$work/version" || return 1
  cat "$work/version"
  [ "$(cat "$work/version")" = "v$target" ]
}

# As in docs/how-to/upgrade-the-cluster.md, but without draining.
upgrade() {
  local node command
  for node in $(nodes); do
    log "upgrading $node"
    servers "$node" > "$work/servers"
    install_packages "$node" kubeadm
    if [ "$node" = "$first_cp" ]; then
      command="apply --yes v$target --patches $PATCHES"
    elif is_cp "$node"; then
      command="node --patches $PATCHES"
    else
      command=node
    fi
    ! is_cp "$node" || on "$node" "mkdir -p $PATCHES
      cat > $PATCHES/$(basename "$PATCH") <<'END'
$(cat "$PATCH")
END"
    on "$node" "kubeadm upgrade $command" > "$work/upgrade" 2>&1 ||
      fail "$node: $(tail -20 "$work/upgrade")"
    install_packages "$node" kubelet kubectl
    on "$node" 'systemctl daemon-reload; systemctl restart kubelet'
    wait_until "$RECOVERY_LIMIT" "$node runs $target" has_version "$node"
    servers "$node" | diff "$work/servers" - >&2 || fail "the takeover on $node was undone"
  done
  wait_for_recovery
  kubectl_on "$first_cp" 'rollout status --timeout=5m --request-timeout=0 \
    --namespace kube-system daemonset kube-proxy' > /dev/null
  kubectl_on "$first_cp" "get daemonset kube-proxy --namespace kube-system \
    --output jsonpath='{.spec.template.spec.volumes[*]}{.spec.template.spec.containers[*].image}'" \
    > "$work/kube-proxy"
  grep -q proreus-kube-proxy "$work/kube-proxy" || fail "the upgrade reset kube-proxy"
  grep -q ":v$target" "$work/kube-proxy" || fail "kube-proxy was not upgraded"
}

# Fails on any denial, because the cluster runs nothing else that could cause one.
check_denials() {
  local node
  for node in $(nodes); do
    # shellcheck disable=SC2016
    on "$node" '
      # Fails if there is no log, which would prove nothing.
      cat /var/log/audit/audit.log* | grep "avc: *denied" |
        sed "s/.*audit(\([0-9]*\).*/\1 &/" | awk -v start="$1" "\$1 >= start" || true
      test -s /var/log/audit/audit.log' "$started" > "$work/denials"
    [ ! -s "$work/denials" ] || fail "SELinux denials on $node: $(cat "$work/denials")"
  done
}

parse "$@"
[ -n "$power_off" ] && [ -n "$power_on" ] && [ -n "$target" ] || usage 2 >&2
[ "$(count $cps)" -ge 3 ] || fail "etcd only survives the loss of a CP node with 3 of them"
open_cluster
[ "$kubernetes" != "$target" ] || fail "the cluster already runs Kubernetes $target"
started=$(on "$first_cp" 'date +%s')
worker=$(nth 1 $workers)
second_cp=$(nth 2 $cps)

write_heading "$kubernetes, then $target"
result '| Test | Result |'
result '|---|---|'

log "rebooting $worker"
reboot_nodes "$worker"
log "rebooting $second_cp"
reboot_nodes "$second_cp"
result '| A worker, then a CP node rebooted | All node clients use Proreus again |'

log "rebooting all nodes at once"
start=$(date +%s)
reboot_nodes $(nodes)
result "| All nodes rebooted at once | All node clients use Proreus again, $(($(date +%s) - start)) seconds after the command |"

log "cutting the power of $first_cp"
cut_power "$first_cp" "$second_cp"
result "| Power of a CP node cut for $FAILURE_DURATION seconds | No connection to it is left on any other node after $cut seconds. The others stay \`Ready\`, and it recovers |"

log "cutting the power of $worker"
cut_power "$worker" "$first_cp"
result "| Power of a worker cut for $FAILURE_DURATION seconds | The others stay \`Ready\`, and it recovers |"

upgrade
result "| \`kubeadm upgrade\` from $kubernetes to $target with the patch, without draining | The takeover stays in place on all nodes, and kube-proxy stays switched |"

case $system in
  *SELinux*)
    check_denials
    result '| SELinux denials during all of these tests | None in the audit log |' ;;
esac
passed=yes
