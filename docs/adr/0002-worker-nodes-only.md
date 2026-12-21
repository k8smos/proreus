# 只安裝在 worker node

狀態：已由 [ADR-0004](./0004-all-nodes-dedicated-port.md) 取代。

CP node 上的元件連 `localhost:6443` 就是本機 apiserver，所以 Proreus 只安裝在 worker node，並監聽相同的 `127.0.0.1:6443`。如此一來，全叢集共用設定的 DaemonSet（kube-proxy、Cilium）在兩種節點上都能使用同一個位址。這與 RKE2 的模式相同。

## Considered Options

- **所有節點都安裝（Talos KubePrism 的模式）**：CP node 的本機 apiserver 故障時仍可 failover，但要處理與 apiserver 的 port 衝突，也要避免 CP kubelet 連到較舊的 apiserver 而違反 version skew policy。
- **只裝 worker（採用）**：範圍較小；CP kubelet 交給 kubeadm 的 `ControlPlaneKubeletLocalMode`（1.35 GA）處理。

## Consequences

- 本機 apiserver 故障時，該 CP node 上走 localhost 的元件不會 failover。我們接受這點：那台 CP node 本來就已故障。
- Local endpoint 的 port 必須與 apiserver 相同，且 apiserver 必須監聽 loopback。
