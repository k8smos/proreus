# Try proreus in kind

In this tutorial you create a small Kubernetes cluster on your own machine, install proreus on its nodes, and then stop an API server to see a worker node move to the other one.

You need [kind](https://kind.sigs.k8s.io/), kubectl and Docker, with about 2 GB of free memory. It takes about 10 minutes.

## Create the cluster

Create a cluster with two control plane nodes and a worker:

```bash
cat > proreus-kind.yaml <<EOF
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
nodes:
  - role: control-plane
  - role: control-plane
  - role: worker
EOF
kind create cluster --name proreus --config proreus-kind.yaml --wait 5m
```

The nodes are containers named `proreus-control-plane`, `proreus-control-plane2` and `proreus-worker`.

## Copy proreus to the nodes

Download proreus for Linux. The nodes run Linux even if your machine does not:

```bash
VERSION=v0.1.0-rc.1
ARCH=$(docker exec proreus-worker uname -m)
NAME=proreus-$VERSION-$ARCH-unknown-linux-musl
curl -fsSL "https://github.com/k8smos/proreus/releases/download/$VERSION/$NAME.tar.gz" | tar -xz
```

Copy it to every node:

```bash
for node in proreus-control-plane proreus-control-plane2 proreus-worker; do
  docker cp "$NAME/proreus" "$node:/usr/local/bin/proreus"
done
```

## Install it

Install it on the control plane nodes first, then on the worker:

```bash
docker exec proreus-control-plane proreus install
docker exec proreus-control-plane2 proreus install
docker exec proreus-worker proreus install
```

The output for the worker ends like this:

```text
Taking over kubelet ...
kube-proxy still bypasses proreus. Once all nodes have proreus, run
`proreus enable kube-proxy` on a CP node.
Done. This node now reaches the API servers through proreus.
```

All nodes have proreus now, so follow that advice:

```bash
docker exec proreus-control-plane proreus enable kube-proxy
```

## See the connections

Look at which API servers the worker's proreus is connected to:

```bash
docker exec proreus-worker sh -c "ss -Htnp state established '( dport = :6443 )' | grep proreus"
```

Each line is a connection. The fourth column is the API server, for example `10.89.0.4:6443`. Most likely you see two different addresses, because proreus spreads the connections.

## Stop an API server

Stop the API server of the first control plane node, by moving its manifest away:

```bash
docker exec proreus-control-plane mv /etc/kubernetes/manifests/kube-apiserver.yaml /root/
```

Wait half a minute, then look at what proreus did on the worker:

```bash
docker exec proreus-worker journalctl -u proreus -o cat -n 5
```

It reports that a backend was removed or is unhealthy. Look at the connections again:

```bash
docker exec proreus-worker sh -c "ss -Htnp state established '( dport = :6443 )' | grep proreus"
```

Now all of them go to the same API server, the one that still runs. The nodes did not notice:

```bash
kubectl get nodes
```

All three are still `Ready`, also the control plane node without an API server.

## Start it again

```bash
docker exec proreus-control-plane mv /root/kube-apiserver.yaml /etc/kubernetes/manifests/
```

After about a minute, `journalctl` on the worker shows that the API server is in the list again. New connections use both API servers again.

## Clean up

```bash
kind delete cluster --name proreus
rm -r proreus-kind.yaml "$NAME"
```

You have installed proreus on a cluster and seen it handle the loss of an API server. To use it on real nodes, continue with [Install, update and uninstall proreus](../how-to/install.md).
