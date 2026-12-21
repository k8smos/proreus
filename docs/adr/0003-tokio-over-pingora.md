# 使用 tokio + kube-rs，不使用 Pingora

專案最初打算使用 Pingora，但它的強項是 HTTP proxy，而我們採用 L4 passthrough（見 [ADR-0001](./0001-l4-passthrough.md)），只用得到它的 health check 和 backend 選擇。監看 EndpointSlice 仍需要 Kubernetes client，L4 轉發和切斷連線也要自己寫，因此直接使用 `tokio` 和 `kube-rs`，少帶一套框架。

## Considered Options

- **Pingora**：內建 `HttpHealthCheck`，也支援私有 CA。它的網路 I/O 同樣建立在 tokio 上；在一進一出的 L4 轉發中，也用不到共用後端連線的優勢。我們預期沒有明顯的效能差距，但尚未實測。
- **tokio + kube-rs（採用）**：health check 要自己寫，量不大。

## Consequences

- 若日後改為終止 TLS 並做 L7 轉發，應重新評估 Pingora。
