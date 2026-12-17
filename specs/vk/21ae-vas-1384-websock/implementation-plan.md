# Implementation plan
1. `MaybeSignedWebSocket`: add `keepalive`, `last_sent`; `send()` records time.
2. `recv()` loops with `timeout_at(last_sent + interval)`; on expiry sends bounded Ping; error => close.
3. Env `VK_WS_KEEPALIVE_SECS` (default 30, 0 disables).
4. Tests: ping after idle, disabled, clean close.
5. fmt, clippy, tests; Codex review; PR; merge on green CI.
