# Proreus

在每個節點上提供本機的 Kubernetes API 入口，讓節點元件不必依賴任何單一 control plane node。名稱取自古希臘船頭的指揮官兼瞭望員（πρῳρεύς），與船尾的舵手（κυβερνήτης，Kubernetes）相對。

## Language

### 節點與元件

**CP node**:
執行 kube-apiserver 的節點。
_Avoid_: master

**Worker node**:
不執行 kube-apiserver 的節點。
_Avoid_: agent、slave

**Node client**:
同一個節點上透過 local endpoint 連到 API 的元件，例如 kubelet、kube-proxy、Cilium agent。
_Avoid_: downstream、user

### 連線

**Local endpoint**:
節點上由 Proreus 監聽的 loopback 位址與 port，node client 以此作為 API server 的位址。
_Avoid_: VIP、frontend

**Cluster endpoint**:
叢集建立時設定的 API 位址（`controlPlaneEndpoint`），可以是名稱或 IP，所有節點共用。
_Avoid_: VIP、API address

**Backend**:
一台 CP node 上可供轉發的 kube-apiserver，以 IP 和 port 識別。
_Avoid_: upstream、server、master

**Local backend**:
與 Proreus 位於同一台 CP node 的 backend。Worker node 沒有 local backend。
_Avoid_: local endpoint、self

**Passthrough**:
不終止 TLS，把 node client 的加密流量原樣送到 backend 的轉發方式。
_Avoid_: L7 proxy、TLS termination

### CP 清單

**Seed**:
使用者提供的初始位址，只用來第一次找到 backend，不是權威資料。
_Avoid_: static backend、default server

**Backend list**:
目前已知的所有 backend，以 `default/kubernetes` 的 EndpointSlice 為權威來源。
_Avoid_: pool、member list

**Saved list**:
存在磁碟上的最後一份可用 backend list，供重啟時使用。
_Avoid_: cache、state file

### 健康狀態

**Health check**:
Proreus 以自己的身分向 backend 發出的 `/readyz` 請求，與 passthrough 的流量無關。
_Avoid_: probe

**Healthy backend**:
通過 health check 門檻，可接受新連線的 backend。
_Avoid_: alive、ready

**Fail-open**:
所有 backend 都不健康時，仍照常轉發且不切斷既有連線的狀態。
_Avoid_: panic mode

### 安裝

**Takeover**:
讓已加入叢集的節點上，kubelet 等 node client 改為經過 local endpoint 的動作，可以還原。
_Avoid_: join、bootstrap、migration
