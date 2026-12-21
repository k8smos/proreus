# 轉發採用 L4 passthrough，不終止 TLS

kubelet 以 client certificate 向 kube-apiserver 證明身分。若在 proxy 終止 TLS，apiserver 就看不到這張憑證，proxy 必須改持能代傳身分的高權限憑證，並部署到每個節點，任何一台被攻破都可能危及整個叢集。因此我們只轉發加密流量，以「連線」而非「請求」為單位平衡負載。

## Considered Options

- **L7 proxy**：可逐請求平衡，但有上述的身分與權限問題。
- **L4 passthrough（採用）**：身分直達 apiserver，proxy 不需要高權限。

## Consequences

- 長連線會固定在同一個 backend；重新分配依賴 apiserver 的 `--goaway-chance`。
- `/readyz` health check 仍然可行：它是 proxy 自己發出的獨立 HTTPS 請求，不需要解密轉發的流量。
