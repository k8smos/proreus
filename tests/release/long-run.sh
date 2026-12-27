#!/usr/bin/env bash
# Watches Proreus for a long time, which includes a rotation of kubelet's
# certificate on every node, and records memory, CPU, restarts and warnings.
#
# Usage: tests/release/long-run.sh --cp SSH... --worker SSH... --output FILE
#          [--duration DURATION] [--interval SECONDS] [--ssh-config FILE]
#
# --cp, --worker  An SSH destination, repeated for every node of the cluster.
# --duration      7d by default. Anything shorter only tries out the script. At
#                 least 30m, because Kubernetes issues no certificate for less than
#                 10 minutes.
# --interval      Time between two samples, 60 seconds by default.
# --output        Where to write the results, as Markdown. All samples are written
#                 next to it, as FILE.csv.
#
# The cluster needs Proreus on every node, with kube-proxy switched. This machine
# has to stay on. A sample that fails, for example without a network, is left out,
# but the run fails if no sample was taken for a twentieth of its time. It also fails
# after any warning, so that somebody looks at it. Turn off automatic updates that
# restart the machines.
#
# At the start, every kubelet gets a certificate that is only valid for a seventh of
# the run, for one day at most. kubelet replaces it by itself before it expires. The
# certificate from then on has the usual lifetime, so do not run this on a cluster
# that matters.

# shellcheck disable=SC2046,SC2086 # Lists of nodes are split into words on purpose.
set -eu

here=$(dirname "$0")
# shellcheck source=lib.sh
. "$here/lib.sh"

# How much memory may grow after the first tenth of the run. Proreus uses about
# 6 MB, and what it keeps does not depend on time, so a leak is the only reason.
GROWTH_LIMIT_KB=1024
CERTIFICATE=/var/lib/kubelet/pki/kubelet-client-current.pem

duration=$((7 * 24 * 3600)) interval=60

own_option() {
  case $1 in
    --duration)
      case $2 in
        *d) duration=$((${2%d} * 24 * 3600)) ;;
        *h) duration=$((${2%h} * 3600)) ;;
        *m) duration=$((${2%m} * 60)) ;;
        *) echo "--duration needs a number with d, h or m" >&2; exit 2 ;;
      esac ;;
    --interval) interval=$2 ;;
    *) return 1 ;;
  esac
}

# Replaces kubelet's certificate, as kubelet itself does it: with a request that the
# cluster approves, because it comes from the node that the certificate is for.
shorten_certificate() {
  # shellcheck disable=SC2016
  on "$1" '
    umask 077
    lifetime=$1 current=$2 name=long-run-$(hostname | tr "[:upper:]" "[:lower:]")-$(date +%s)
    export KUBECONFIG=/etc/kubernetes/kubelet.conf
    directory=$(mktemp -d)
    trap "rm -r $directory" EXIT
    cd "$directory"
    subject=$(openssl x509 -in "$current" -noout -subject -nameopt multiline |
      sed -n "s/ *commonName *= //p")
    openssl ecparam -name prime256v1 -genkey -noout -out key
    openssl req -new -key key -subj "/O=system:nodes/CN=$subject" -out request
    cat > request.yaml <<END
apiVersion: certificates.k8s.io/v1
kind: CertificateSigningRequest
metadata: {name: $name}
spec:
  signerName: kubernetes.io/kube-apiserver-client-kubelet
  expirationSeconds: $lifetime
  usages: [digital signature, client auth]
  request: $(base64 < request | tr -d "\n")
END
    kubectl create --filename request.yaml > /dev/null
    for _ in $(seq 30); do
      kubectl get csr "$name" --output jsonpath="{.status.certificate}" | base64 -d > certificate
      [ ! -s certificate ] || break
      sleep 1
    done
    [ -s certificate ] || { echo "the certificate was not issued" >&2; exit 1; }
    new=${current%/*}/kubelet-client-$name.pem
    cat certificate key > "$new"
    ln -sfn "$new" "$current"
    systemctl restart kubelet
    date --date "$(openssl x509 -in "$current" -noout -enddate | cut -d= -f2)" +%s
  ' "$2" "$CERTIFICATE"
}

# Prints the time of the node, the process ID, resident memory in kB, CPU time in ms, automatic restarts
# and the number of warnings since a time.
sample() {
  # shellcheck disable=SC2016
  on "$1" '
    pid=$(systemctl show --property MainPID --value proreus)
    memory=$(awk "/^VmRSS:/ {print \$2}" "/proc/$pid/status")
    cpu=$(awk -v hertz="$(getconf CLK_TCK)" "{printf \"%d\", (\$14 + \$15) * 1000 / hertz}" "/proc/$pid/stat")
    restarts=$(systemctl show --property NRestarts --value proreus)
    warnings=$(journalctl --unit proreus --priority warning --since "@$1" --output cat --quiet | wc -l)
    echo "$(date +%s),$pid,$memory,$cpu,$restarts,$warnings"' "$2"
}

# take_sample NODE: adds a sample to the file, and keeps it as the last one.
take_sample() {
  local values
  values=$(sample "$1" "$(cat "$work/started.$1")") || return 1
  echo "$values" > "$work/last.$1"
  echo "$(node_name "$1"),$values" >> "$samples"
}

# The certificate was replaced, Proreus loaded the new one, and has received the API
# server list again with it. The connection of kubelet itself is checked as well.
rotated() {
  # shellcheck disable=SC2016
  on "$1" '
    end=$(date --date "$(openssl x509 -in "$2" -noout -enddate | cut -d= -f2)" +%s)
    [ "$end" -gt "$1" ] || { echo "kubelet still uses the short certificate"; exit 1; }
    replaced=$(stat --format %Y "$(readlink --canonicalize "$2")")
    journalctl --sync
    log=$(journalctl --unit proreus --since "@$replaced" --output cat)
    echo "$log" | grep --quiet "loaded credentials" || { echo "not loaded"; exit 1; }
    echo "$log" | awk "/loaded credentials/ {loaded = 1} loaded" |
      grep --quiet "received the API server list" ||
      { echo "no API server list since then"; exit 1; }
    echo "$replaced"' "$2" "$CERTIFICATE"
}

# Prints the number of samples of a node, the longest time between two of them, the
# memory after a tenth of the run, and the most warnings. The journal may drop old
# ones during the run, so the last sample is not enough for these.
summarize() {
  awk -F, -v node="$(node_name "$1")" -v start="$(cat "$work/started.$1")" -v duration="$duration" '
    BEGIN { last = start }
    $1 == node {
      count++
      if ($2 - last > gap) gap = $2 - last
      last = $2
      if (early == "" && $2 >= start + duration / 10) early = $4
      if ($7 > warnings) warnings = $7
    }
    END { print count + 0, gap + 0, early + 0, warnings + 0 }' "$samples"
}

parse "$@"
[ "$duration" -ge 1800 ] || { echo "--duration must be at least 30m" >&2; exit 2; }
lifetime=$((duration / 7))
[ "$lifetime" -ge 600 ] || lifetime=600
[ "$lifetime" -le 86400 ] || lifetime=86400
samples=$output.csv
open_cluster

log "giving every kubelet a certificate for $lifetime seconds"
for node in $(nodes); do
  shorten_certificate "$node" "$lifetime" > "$work/expiry.$node"
done
all_use_proreus
# Proreus looks for a new certificate every 10 seconds.
sleep 15

started=$(date +%s)
echo node,time,pid,memory_kb,cpu_ms,restarts,warnings > "$samples"
for node in $(nodes); do
  # The clocks of the machines may differ.
  on "$node" 'date +%s' > "$work/started.$node"
  take_sample "$node"
  cp "$work/last.$node" "$work/first.$node"
done
log "taking samples for $duration seconds"
while [ $(($(date +%s) - started)) -lt "$duration" ]; do
  for node in $(nodes); do
    take_sample "$node" 2> "$work/reason" || log "no sample of $node: $(cat "$work/reason")"
    # Now, because the journal may not keep it until the end. The output is a value
    # for later, so messages of SSH must not get into it.
    if [ ! -e "$work/rotated.$node" ] &&
      rotated "$node" "$(cat "$work/expiry.$node")" > "$work/rotation" 2> "$work/reason"; then
      mv "$work/rotation" "$work/rotated.$node"
      log "the certificate on $node was rotated"
    fi
  done
  sleep "$interval"
done

write_heading "$kubernetes"
result "A run of $((duration / 3600)) hours and $((duration % 3600 / 60)) minutes with a sample every $interval seconds. At the start, every kubelet got a certificate for $((lifetime / 60)) minutes."
result
result '| Node | Memory after a tenth of the run | At the end | CPU per hour | Restarts | Warnings | Certificate rotated | Samples, longest gap |'
result '|---|---|---|---|---|---|---|---|'
problems=''
for node in $(nodes); do
  name=$(node_name "$node")
  wait_until 3600 "$node answers" take_sample "$node"
  IFS=, read -r now pid memory cpu restarts _ < "$work/last.$node"
  IFS=, read -r first_time first_pid _ first_cpu _ < "$work/first.$node"
  read -r count gap early warnings <<< "$(summarize "$node")"

  if [ "$pid" != "$first_pid" ]; then
    problems="$problems, $name: Proreus was restarted"
  fi
  [ "$warnings" -eq 0 ] || problems="$problems, $name: $warnings warnings"
  [ $((memory - early)) -le "$GROWTH_LIMIT_KB" ] || problems="$problems, $name: more memory"
  [ "$gap" -le $((duration / 20)) ] || problems="$problems, $name: no sample for $gap seconds"
  if [ -e "$work/rotated.$node" ]; then
    minutes=$((($(cat "$work/rotated.$node") - $(cat "$work/started.$node")) / 60))
    rotation="After $minutes minutes"
    [ "$now" -gt "$(cat "$work/expiry.$node")" ] ||
      problems="$problems, $name: the replaced certificate has not expired yet"
  else
    rotation=No
    problems="$problems, $name: the certificate was not rotated, or Proreus did not use the new one"
  fi
  result "| $name | $early kB | $memory kB | $(((cpu - first_cpu) * 3600 / (now - first_time))) ms | $restarts | $warnings | $rotation | $count, $gap s |"
  if [ "$warnings" -gt 0 ]; then
    # shellcheck disable=SC2016
    on "$node" 'journalctl --unit proreus --priority warning --since "@$1" --quiet' \
      "$(cat "$work/started.$node")" >&2
  fi
done
[ -z "$problems" ] || fail "${problems#, }"

all_use_proreus
passed=yes
