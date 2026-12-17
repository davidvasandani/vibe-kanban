# Spec: stream websocket keepalive (VAS-1384)
Why: Cloudflare drops idle websockets at ~125s, forcing reconnect + snapshot refetch.
What: every stream websocket sends a Ping after ~30s of send-idleness; configurable; failure closes.
Out of scope: frontend changes (browsers handle pings natively).
Clarified: relay-signed pings are wrapped and dropped on receipt, so they never count as data.
