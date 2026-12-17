# Prior knowledge (VAS-1384)
Knowledge base not reachable from this session (tool servers disconnected); recalled from the repo only.
- `cluster_metrics` already does ping/pong liveness, only on plain sockets: signed relay sockets
  drop control frames (`MaybeSignedWebSocket::is_signed` doc, `relay-ws/src/signed.rs`).
- Related: VAS-1383 shrank diff payloads; reconnect churn remains.
