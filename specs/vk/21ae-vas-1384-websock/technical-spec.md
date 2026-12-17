# Technical spec: websocket keepalive (VAS-1384)

## Problem
Stream websockets send no Ping. Cloudflare drops idle sockets at ~125s, clients reconnect and
re-fetch full snapshots (diff stream: 64-89 MB per reconnect).

## Design
- Single choke point: `MaybeSignedWebSocket` (`crates/server/src/middleware/signed_ws.rs`),
  used by every stream handler through `socket.recv()` in its `select!` loop.
- `recv()` waits at most `keepalive` past the last *send*; on expiry it sends `Message::Ping`
  (bounded by a 10s timeout) and keeps waiting. A failed/stalled ping returns `Err`, which every
  handler already treats as close.
- `send()` records `last_sent`, so a busy stream never pings (traffic already keeps it alive).
- Interval: default 30s, `VK_WS_KEEPALIVE_SECS` overrides, `0` disables.
- Relay-signed sockets: `relay-ws` wraps the ping in a signed envelope and drops Ping/Pong on
  receipt (`relay-ws/src/signed.rs`), so the ping keeps the outer connection alive but never
  surfaces as data. `ws-bridge/src/ws_io.rs` already maps Ping both ways.
- Client idle timers (`streamJsonPatchEntries` idleTimeoutMs, `HISTORY_STREAM_IDLE_TIMEOUT_MS`):
  browsers answer pings natively and never expose them to JS, so pings do not count as data. No
  frontend change.
- `cluster_metrics` keeps its own ping/pong liveness logic; its sends go through `send()`, so the
  generic keepalive simply defers to it.

## Tests
Plain-socket tests over a local axum server: ping after interval with no data; no ping when
disabled; clean close when the client closes.

## Acceptance (post-deploy, not verifiable here)
Access-log median websocket life >> 125s; coordinator "Connection reset without closing
handshake" rate near zero.
