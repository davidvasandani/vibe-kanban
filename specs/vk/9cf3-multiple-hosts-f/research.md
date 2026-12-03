# Research: Local-first 1Password Connect reads

## Decisions

### 1. Where the local address comes from
**Decision:** one process-environment variable, `VK_OP_CONNECT_LOCAL_HOST`. The
VIP it replicates is the ambient `OP_CONNECT_HOST` (decision 2).
**Why:** the server already takes operator-owned 1Password settings from its
environment (`VK_SERVER_OP_CONNECT_TOKEN_FILE`, `environment_secrets.rs:270`).
Organization Env Vars are user input and must not choose where a token goes
(spec FR-1).
**Rejected:** a fixed `127.0.0.1` default (spec forbids it); an org Env Var;
a database setting (needs migration and UI for one deployment value).

### 2. Binding the local listener to one VIP
**Decision:** try the local listener only when the credential's normalized host
equals the server process's ambient `OP_CONNECT_HOST`, the operator's VIP that
`server_credentials` already pairs with the token file.
**Why:** an organization's `OP_CONNECT_HOST` is free text. Without a binding, a
token issued by some other Connect server would be sent to the operator's
listener, and the operator's token would follow any ambient host. The binding
is offline and deterministic.
**Rejected:** trusting the local listener for every Connect credential (leaks
tokens to a server they were not issued for); probing the listener to see if it
accepts the token (the probe is the leak); a second variable naming the VIP
(`VK_OP_CONNECT_LOCAL_FOR_HOST`), which duplicates a value the process already
has and can drift from it.

### 3. Reuse the breaker unchanged
**Decision:** keep `ConnectBreaker` as is.
**Why:** it is already keyed by host string, so local and VIP are separate keys
and FR-10 follows. Adding a field would fork a working structure (constitution
III, VI).
**Edge:** if local and VIP strings were equal they would share a key. They are
never both attempted then (FR-14).

### 4. Retry on any local failure
**Decision:** follow spec FR-5. Do not use `classify` to decide.
**Why:** `op read` prints one generic failure for several causes, and a local
listener can lack a vault or hold a stale token while the VIP is fine. The
constitution review line (transport-only fallback) predates this finding; the
spec's review note replaces it.
**Cost:** a bad org token produces a second rejected request at the VIP.

### 5. Error shape
**Decision:** one new variant for the two-endpoint failure and one `Via`
variant; single-endpoint errors untouched.
**Why:** FR-12 needs a cause per endpoint. Reusing `ReadFailed` would lose one.
Keeping the old shape for one endpoint satisfies FR-14.

### 6. Validation library
**Decision:** `url::Url`, already in `crates/services/Cargo.toml` (line 28).
**Why:** no new dependency. Hand parsing URLs invites the userinfo and port
bugs this check exists to catch.

### 7. Worker behavior
**Decision:** add no resolver call on workers.
**Why:** a search of `crates/server`, `crates/local-deployment` and
`crates/services` shows the resolver is called only from
`local-deployment/src/container.rs:5858`, `github_credentials.rs:128` and
`github_owner_tokens.rs:290`. Keeping it that way satisfies FR-15 and
constitution XXIII with no protocol change.

## Deployment

The VK rebuild module derives the local HTTP port from the enabled node-local
Connect service. It supplies the loopback URL to VK instances configured with
a Connect host. Nodes without Connect use the configured VIP directly.
In this checkout think4 and think5 enable Connect. Launch resolution happens
on the coordinator, so a worker's listener only benefits reads on that worker.
