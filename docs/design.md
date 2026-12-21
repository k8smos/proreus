# Proreus 設計

狀態：設計已確認，目前是 PoC。已實作最小可用版本（seed、轉發、health check、backend 選擇與切斷連線），尚未在真正的叢集測試。用詞定義見 [GLOSSARY.md](../GLOSSARY.md)。

## 問題

在沒有外部 load balancer 的 kubeadm 叢集裡，worker node 的 kubelet 通常只指向一個 API 位址。該位址背後的 CP node 故障時，即使其他 CP node 正常，worker 也會失聯。Talos、k3s/RKE2、k0s、Kubespray 各有內建解法，但都綁在自己的發行版或安裝工具裡。[local-apiserver-lb](https://github.com/cooloo9871/local-apiserver-lb)（Go，Apache-2.0）則是為 kubeadm worker 設計的獨立元件，架構與本設計非常接近。Proreus 是以 Rust 實作、由 k8smos 自行維護的版本，並以它作為效能對照組。

目標是讓 kubeadm 的節點也有 RKE2 agent 和 Talos KubePrism 那樣內建的 API server HA 與負載平衡。RKE2 把「加入叢集的位址」和「平常連線的位址」分開，agent 自己產生指向 `127.0.0.1` 的 kubeconfig。kubeadm 則把同一個位址一路沿用：

```text
controlPlaneEndpoint → cluster-info → bootstrap-kubelet.conf → kubelet.conf
```

所以 proreus 除了提供本機的負載平衡，也要把 `kubelet.conf` 的位址改為 local endpoint。

已有可靠的 HA load balancer 時，proreus 的好處較小，主要是讓節點不受 load balancer 或其網路故障影響。

## 範圍

第一版包含：

- kubeadm 叢集的所有節點（CP node 與 worker node），以 systemd service 執行，見 [ADR-0004](./adr/0004-all-nodes-dedicated-port.md)
- 節點到 kube-apiserver 的 HA 與負載平衡
- 自動接管 kubelet，以及 CP node 上的 kube-controller-manager 和 kube-scheduler

第一版不包含：

- 外部 `kubectl`、CI 與節點 join 的入口，這些仍走 cluster endpoint（由 router、load balancer、VIP 或 DNS 提供）
- 自動設定 kube-proxy 或 Cilium（只提供文件）
- 產生 discovery file 的指令
- DNS SRV、static Pod 模式、deb/rpm、專用憑證的簽發與輪替

## 架構

```text
                 每個 CP node / worker node
 kubelet ────┐
 kube-proxy ─┼─> 127.0.0.1:6543 (proreus) ══ TLS passthrough ══> CP node 1..N :6443
 Cilium ─────┘            │
                          ├── GET /readyz（獨立的 HTTPS 連線）──> 每個 backend
                          └── watch EndpointSlice ─────────────> 任一 healthy backend
```

- 轉發：L4 passthrough，見 [ADR-0001](./adr/0001-l4-passthrough.md)
- 技術：Rust、`tokio`、`kube-rs`，見 [ADR-0003](./adr/0003-tokio-over-pingora.md)
- 監聽 `127.0.0.1:6543`，可修改，但同一叢集的所有節點必須相同，因為 kube-proxy 和 Cilium 的設定全叢集共用
- 核心程式不綁定 systemd：log 寫到 stdout，設定由檔案或參數傳入

## Backend list

1. 啟動時讀取 saved list 和 seed。Seed 可為 IP 或主機名稱，主機名稱會使用所有 A/AAAA 記錄。
2. 有可用憑證後，watch `default/kubernetes` 的 EndpointSlice，以它為準。
3. 每次更新都寫入 saved list。
4. Watch 中斷或清單變空時，保留最後一份可用清單。

不使用 `kubernetes` Service 的 ClusterIP，因為它依賴 kube-proxy 或 Cilium 先正常運作。

## 憑證與權限

以一個 kubeconfig 路徑設定身分，兩種用法共用同一套程式：

| 用法 | 優點 | 代價 |
|---|---|---|
| `kubelet.conf`（預設） | 自動輪替，不需另外簽發 | audit log 無法與 kubelet 區分 |
| 專用 kubeconfig | 權限較小，audit log 清楚 | 使用者自行簽發與輪替 |

- 只取用其中的 CA 和 client 憑證，**忽略 `server`**，否則接管後會連回自己。
- 憑證檔案更新後必須重新載入。
- 兩種用法都需要 RBAC：只允許 list/watch `default` namespace 中的 `kubernetes` EndpointSlice。kubelet 預設沒有這項權限。
- 憑證或 RBAC 尚未就緒時，以 seed 或 saved list 繼續轉發。

## Health check

| 項目 | 預設值（皆可調） |
|---|---|
| 請求 | `GET /readyz`，以叢集 CA 驗證 |
| 間隔 | 5 秒，加上隨機偏移 |
| 逾時 | 2 秒 |
| 判定不健康 | 連續失敗 3 次 |
| 判定恢復 | 連續成功 2 次 |

- 啟動時先視所有 backend 為健康，不等第一次檢查。
- 有憑證就使用憑證，沒有則匿名。匿名收到 401/403 視為健康。
- 全部 backend 都不健康時，間隔縮短為 1 秒（同樣加上隨機偏移），以加快恢復。
- 約 15 秒可判定故障。1,000 個節點時，每個 backend 約收到每秒 200 次檢查，大叢集應拉長間隔。
- 只靠 EndpointSlice 不夠：apiserver 異常終止後，預設要等 15 秒的 lease 過期才會移除。

## 選擇 backend 與切斷連線

- **Worker node**：每條新連線選擇本機連線數最少的 healthy backend，同數時隨機。
- **CP node**：優先使用 local backend（位址屬於本機的 backend），不健康時才依 worker 的規則選擇其他 backend。恢復後新連線回到 local backend，不主動切斷轉出去的連線。
  - 這是為了遵守 kubelet、controller-manager、scheduler 都不可比 apiserver 新的規則：升級期間，其他 CP 的 apiserver 可能較舊。只有升級中本機 apiserver 又剛好故障時，才可能短暫違反，我們接受這點。
- 連線失敗時立刻嘗試下一個 backend，不等 health check，也不計入 health check 的失敗次數。
- Backend 變為不健康時，立刻停止分配新連線，既有連線依原因處理：
  - **沒有收到 HTTP 回應**（拒絕連線、逾時）：立刻切斷，讓 node client 重連。
  - **有回應但 `/readyz` 失敗**：保留連線，30 秒後仍未恢復才切斷，避免 apiserver 短暫不穩時大量重連。
- Backend 從清單移除時，立刻停止分配新連線；30 秒後仍未回到清單才切斷既有連線，避免清單短暫變動造成重連。
- 轉發的連線設定 `TCP_USER_TIMEOUT` 30 秒：送出的資料超過 30 秒沒有回應就關閉，補上 health check 抓不到的網路中斷。
- 全部不健康時 fail-open：照常轉發，不切斷連線；CP node 仍先嘗試 local backend。有 backend 恢復後，才切斷仍不健康的 backend 上的連線。
- 故障原因改變時，以最近一次 health check 為準。
- 節點之間不協調，所以平均是統計上的。100 個 worker、3 個 backend、每個 worker 一條連線時，每個 backend 約 33 ± 5 條。
- 建議在 apiserver 開啟 `--goaway-chance`，讓 backend 恢復後連線逐漸重新分配。

## 接管方式

把以下 kubeconfig 的 `server` 改為 `https://127.0.0.1:6543`，並設定 `tls-server-name: kubernetes`。不需重簽憑證。

- 所有節點：`kubelet.conf`
- CP node：另外包含 `controller-manager.conf` 和 `scheduler.conf`，讓本機 apiserver 故障時它們也能 failover。不修改 `admin.conf`，因為它供管理員使用，也常被複製到其他機器。

說明：

- 使用 `127.0.0.1` 而不是 `localhost`：後者可能先解析為 `::1`，而 proreus 只監聽 `127.0.0.1`。Talos KubePrism 也因此從 `localhost` 改為 `127.0.0.1`。
- `tls-server-name` 使用 `kubernetes`，因為 kubeadm 的 apiserver 憑證預設包含它，但不含 `127.0.0.1`。
- 新叢集建議在 `kubeadm init` 時把 `127.0.0.1` 和 `localhost` 加入 `certSANs`。只接管 kubelet 時不強制。
- 不提供以 `/etc/hosts` 接管的方式：它只能換 IP、不能換 port，也可能被 cloud-init 等工具還原。

Proreus 啟動時檢查一次上述檔案的接管是否仍有效，不符就記錄警告，不自動修改。檔案尚不存在時略過。不做定期檢查：主要只有 kubelet 重新 bootstrap 時會被改掉，情況少見，代價是要到下次啟動才會發現。

## Join 流程

### 預設：join 後接管

1. 照常 `kubeadm join`（或在第一台 CP 執行 `kubeadm init`），此時走 cluster endpoint。
2. `proreus install` 接管並重啟相關元件，步驟見[安裝與移除](#安裝與移除)。

適用所有叢集和兩種節點。`kubelet.conf` 在 join 時才由 kubelet 產生，所以無法事先修改。`kubeadm join <位址>` 的位址只用來取得 `cluster-info`，不會寫進 `kubelet.conf`。

CP node 的 `kubelet.conf` 預設指向本機 apiserver。`kubeadm upgrade` 只在 `server` 等於 cluster endpoint 時才會修改它（依原始碼），所以不會還原接管。更新 `controller-manager.conf` 和 `scheduler.conf` 的憑證時，也會保留原本的 `server`（依原始碼，待實測）。

### 選用：worker 以 discovery file 加入（待 lab 實測）

從 join 開始就走 local endpoint，前提是 apiserver 憑證包含 `127.0.0.1`，因為 kubeadm 不會保留檔案裡的 `tls-server-name`。

1. 管理員產生檔案。所有 worker 共用，CA 不變就不用重做：

   ```bash
   kubectl -n kube-public get configmap cluster-info \
     -o jsonpath='{.data.kubeconfig}' \
     | sed 's#server: .*#server: https://127.0.0.1:6543#' \
     > discovery.yaml
   ```

2. 在 worker 部署檔案並啟動 proreus。
3. 加入叢集：

   ```bash
   kubeadm join \
     --discovery-file /etc/proreus/discovery.yaml \
     --tls-bootstrap-token <token>
   ```

檔案不含密鑰，但 worker 會信任其中的 CA，必須以可信任的管道發送。

Join 前還沒有叢集 CA 與憑證：此時以 seed 轉發，health check 採匿名且不驗證憑證；join 完成後自動切換為完整模式。kubelet 自己的 TLS 驗證不受影響。

### 不修改 `cluster-info`

它全叢集共用，無法依節點角色給不同位址。改成 local endpoint 會讓所有還沒執行 proreus 的節點都無法 join。

## 安裝與移除

提供單一執行檔。`proreus install` 的步驟：

1. 確認 local endpoint 的 port 可用，被占用就停止。
2. 安裝並啟動 systemd service，確認能透過 local endpoint 連到 apiserver。
3. 備份後修改 `kubelet.conf`。
4. 重啟 kubelet，並確認節點維持 `Ready`。
5. CP node 再依序處理 scheduler、controller-manager：備份、修改 kubeconfig、重啟 static Pod，確認恢復後才處理下一個。

任一步失敗就還原。CP node 應逐台安裝。安裝程式只修改當台節點，不修改叢集的 ConfigMap。

`proreus uninstall` 的步驟：

1. 決定要還原的位址：有備份時使用備份中的 `server` 和 `tls-server-name`；沒有備份時（例如以 discovery file 加入），使用 `cluster-info` 記錄的位址。
2. 確認該位址連得上，且能通過 TLS 驗證。失敗就停止，不做任何修改。
3. 只改回 `kubelet.conf` 的 `server` 和 `tls-server-name`，不以備份覆蓋整個檔案，以免蓋掉之後的其他變更。
4. 重啟 kubelet。CP node 再以相同方式還原 `controller-manager.conf` 和 `scheduler.conf`，並重啟 static Pod。
5. 確認節點為 `Ready` 且所有元件都恢復後，才停止並移除 proreus。

沒有設定 seed 時，`install` 使用 `kubelet.conf` 原本的位址（worker 是 cluster endpoint，CP 通常是本機 apiserver），取得 EndpointSlice 後改用真正的 CP 清單。解析到 loopback 的 seed 一律拒絕。

### 不使用 `install` 的部署

`install` 只是便利指令。執行檔、設定檔和 systemd service 都就位時，proreus 必須能直接運作，並提供 service 範例供以下情境使用：

- **Ignition / cloud-init**：開機時寫入檔案並啟用 service。Join 的 service 要排在 proreus 之後，並在 `kubelet.conf` 已存在時略過。
- **Cluster API**：worker 與 CP 的設定本來就分開。以 `KubeadmConfigTemplate`（worker）和 `KubeadmControlPlane`（CP）中的 `files` 部署 proreus，並用 `postKubeadmCommands` 在 join 後接管。
- **映像檔**（例如 ParticleOS）：建置時直接包含 proreus。

### 支援的作業系統

不列固定清單，符合以下條件即可：使用 systemd、有地方放執行檔、可修改 `kubelet.conf`。執行檔路徑可設定，例如 Flatcar 的 `/usr` 唯讀，要使用 `/opt/bin`。第一版實測 Debian 和 Flatcar。

不支援 Talos（內建 KubePrism）和 Bottlerocket。

## Cluster endpoint 的建議

Proreus 不決定 `controlPlaneEndpoint`，只提供建議。它是加入叢集和外部存取的入口，**不可設為 local endpoint**。

| 環境 | 建議 |
|---|---|
| 有內部 DNS | 名稱，由 DNS 指向 CP 或 load balancer |
| 沒有 DNS，但有 VIP 或 load balancer | 可直接使用它的 IP |
| 兩者都沒有 | 名稱，由管理員在各節點的 `/etc/hosts` 指向任一台 CP 的真實 IP |

不建議直接使用某台 CP 的 IP：該 CP 移除後，新節點就難以加入。

名稱建議：

- 使用 `kube-apiserver.<cluster>.<網域>`，每個叢集一個名稱，例如 `kube-apiserver.prod.example.com`。沒有網域時可用 `kube-apiserver.<cluster>.internal`。
- 不要只用 `kube-apiserver`：多個叢集會撞名。
- 不要使用 `kubernetes.default.svc`：`/etc/hosts` 會影響 hostNetwork Pod。
- 不要使用 `.local`：它保留給 mDNS。

## 其他元件（僅文件）

kube-proxy 和 Cilium 的設定全叢集共用，所以要等**所有節點**（包含 CP node）都安裝完成才能切換。切換後，新節點也要有 proreus 才能正常運作。

- **kube-proxy**：由管理員把 `kube-proxy` ConfigMap 的 `server` 改為 `https://127.0.0.1:6543`，並設定 `tls-server-name: kubernetes`，再 rolling restart DaemonSet。kubeadm 會依 `controlPlaneEndpoint` 重新產生它，每次升級後都要檢查。
- **Cilium**：設定 `k8sServiceHost=127.0.0.1` 和 `k8sServicePort=6543`，憑證應需包含 `127.0.0.1`（待實測）。既有叢集要更新 `kubeadm-config` 的 `certSANs`，再逐台重簽 apiserver 憑證。

## 可觀測性

Log，以及預設只監聽 loopback 的 Prometheus metrics，至少包含：

- 各 backend 的健康狀態與連線數
- 連線失敗次數
- Backend list 的最後更新時間

啟動時若發現接管已失效，記錄警告。

## 驗收標準

在 3 CP + 2 worker 的 kubeadm 叢集上：

- [ ] 任一 CP node 斷電或 apiserver 停止，worker 維持 `Ready`
- [ ] 只停止某台 CP 的 apiserver，該 CP node 仍維持 `Ready`，其 controller-manager 和 scheduler 也繼續運作；恢復後新連線回到 local backend
- [ ] `kubeadm upgrade` 後，所有節點的接管都仍有效，包含 controller-manager 和 scheduler
- [ ] `/readyz` 短暫失敗（少於 30 秒）時，既有連線不會被切斷
- [ ] 新增或移除 CP node，backend list 自動更新
- [ ] 所有 CP node 重啟後，worker 自行恢復
- [ ] Seed 已過期時重啟 proreus，仍能以 saved list 連線
- [ ] kubelet 憑證輪替後，watch 不中斷或自動恢復
- [ ] `uninstall` 後 kubelet 改回原本的位址且節點維持 `Ready`，包含以 discovery file 加入、沒有備份的節點
- [ ] 要還原的位址連不上時，`uninstall` 會停止且不修改節點
- [ ] 重開機後 kubelet 仍經過 proreus（必須使用真正的 VM，不能只用容器節點）
- [ ] `kubelet.conf` 被改掉後，proreus 啟動時出現警告
- [ ] 不執行 `install`，只靠檔案與 service 部署也能運作
- [ ] 以上在 Debian 和 Flatcar 都通過
- [ ] 延遲、CPU 與記憶體用量都不比 local-apiserver-lb（Go）差，並以降低 CPU 與記憶體用量為主要目標；同時記錄直連的數據作為基準

## Lab 驗證結果（2026-12-21）

環境：tk8s 建立的 3 CP + 3 worker、Kubernetes 1.37.4、Cilium 1.20.6（取代 kube-proxy）。以 local-apiserver-lb（commit `5aea32c`）驗證架構，**不是 proreus 本身的測試**。當時只安裝在 worker node，並使用 `127.0.0.1:6443`，部分流程以 `/etc/hosts` 接管。

已證實：

- Cluster endpoint 是名稱時，改 `/etc/hosts` 即可讓 kubelet 經過 local endpoint。
- `kubelet.conf` 改用 `127.0.0.1` + `tls-server-name: kubernetes` 可行，不需重簽憑證；還原後節點恢復原本的連線。
- 新 worker 可在 join 前先啟動 proxy，並在原本入口被封鎖時完成 join。
- `kubeadm upgrade node`（同版本）不會改動 worker 的 `kubelet.conf`。
- 以 `resourceNames` 限制的 RBAC 可 list/watch 單一 EndpointSlice，但請求必須帶 `fieldSelector=metadata.name=kubernetes`，否則回 403。
- apiserver 停止、CP 容器被強制停止、CP 網路中斷時，worker 的 `Ready` 狀態都沒有改變。
- 3 台 CP 同時重啟後，worker 在 API 恢復後 3 秒內更新 lease，kubelet 不需重啟。

對實作的影響：

- **`/etc/hosts` 可能被還原**：節點容器重啟後，kubelet 繞過 proxy，節點仍顯示 `Ready`。這是容器節點重建造成的，一般機器不會如此；但 cloud-init 設定 `manage_etc_hosts: true` 時，每次開機也會覆寫。因此不採用這種接管方式。
- **執行中的 hostNetwork Pod 不會看到新的 `/etc/hosts`**：Cilium agent 要重建 Pod 才會改走 local endpoint。
- **CP 恢復期間，EndpointSlice 會短暫缺少仍可用的 backend**：曾因此切斷 3 條連線，支持移除後等待 30 秒的設計。
- **同分時固定選第一個 backend，會讓各節點集中到同一台**：支持同分時隨機選擇。
- **`kube-rs` 不會重新載入 client 憑證檔**（依原始碼）：憑證檔更新後必須重建 client。

尚未驗證：

- kubelet 憑證實際輪替
- 跨版本升級，以及增減不同 IP 的 CP node
- kube-proxy 的設定流程（lab 沒有 kube-proxy）
- Cilium 使用 `k8sServiceHost=127.0.0.1` 時，是否確實需要額外的 `certSANs`
- 以 discovery file 加入
- 安裝在 CP node，以及優先使用 local backend
- 在真正的 VM 上重開機，以及 Flatcar
- 效能比較，待 proreus 可執行後在相同條件下進行
