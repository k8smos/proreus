# 安裝在所有節點，並使用獨立的 port

取代 [ADR-0002](./0002-worker-nodes-only.md)。

kubeadm 讓 CP node 的 kubelet 固定連本機 apiserver，因此 apiserver 一故障，整台 CP node 就會變成 `NotReady`。我們改為在所有節點安裝 Proreus，並監聽 `127.0.0.1:6543`，讓 CP node 的元件可以 failover，把故障範圍縮小到那一個 apiserver。CP node 上的 controller-manager 和 scheduler 也一併接管，否則它們仍會隨本機 apiserver 失效。這與 Talos KubePrism 的模式相同。

ADR-0002 當初的顧慮這樣處理：獨立的 port 不會與 apiserver 衝突；CP node 優先使用本機 apiserver，避免升級期間 kubelet 連到較舊的 apiserver。

## Considered Options

- **只裝 worker，使用 6443（ADR-0002）**：CP node 不需安裝，但本機 apiserver 故障時無法 failover。
- **所有節點，使用獨立的 port（採用）**。
- **Port 7445（KubePrism）、7643**：同樣可行。選擇 6543 是因為好記；代價是與 `6443` 只差一個數字，且 IANA 已登記給很少見的 `lds-distrib`，部分 PostgreSQL 連線池也使用它。

## Consequences

- Proreus 故障也會影響 CP node 的 kubelet、controller-manager 和 scheduler。
- 全叢集共用設定的 DaemonSet（kube-proxy、Cilium）必須等所有節點都安裝後才能切換。
- 無法再用 `/etc/hosts` 接管，因為它不能改變 port。
- 升級期間本機 apiserver 又剛好故障時，CP node 的 kubelet、controller-manager、scheduler 可能短暫連到較舊的 apiserver。
