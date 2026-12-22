# MCP Crate — Agent Guidelines

The `mcp` crate is the Vibe Kanban MCP (Model Context Protocol) server. It exposes
Vibe Kanban's organisations, projects, issues, workspaces, repositories, and
coding-agent sessions as MCP tools, so external MCP clients (Claude Code, Claude
Desktop, Cursor, Raycast, etc.) can drive Vibe Kanban programmatically.

> See also: [root AGENTS.md](../../AGENTS.md) for repo-wide conventions, and
> [`crates/remote/AGENTS.md`](../remote/AGENTS.md) for the hosted Cloud server.

## Architecture

```
MCP client (Claude Code / Desktop / Cursor / …)
  └── spawns subprocess:  npx -y vibe-kanban@latest --mcp
        └── vibe-kanban-mcp  (this crate, stdio transport)
              └── HTTP → local Vibe Kanban backend  (/api/*)
```

The MCP server is a **stdio** process. It speaks JSON-RPC over stdin/stdout to the
client that launched it, and translates tool calls into HTTP requests against a
**locally running Vibe Kanban backend**. It does not listen on a port and is not
reachable over the network.

Key source:

- `src/bin/vibe_kanban_mcp.rs` — binary entrypoint, arg parsing, backend
  resolution, transport bootstrap (`.serve(stdio())` at `:42`).
- `src/task_server/mod.rs` — `McpServer` struct, `new_global` / `new_orchestrator`
  constructors (`:59-77`), `init()` startup context fetch (`:87-99`).
- `src/task_server/handler.rs` — `ServerHandler` impl (`get_info`, instructions).
- `src/task_server/tools/` — the tool implementations.

## Launch modes

`vibe-kanban-mcp --mode <global|orchestrator>` (default: `global`).

| Mode | Tools | Context |
|------|-------|---------|
| `global` | All tools | None required; backend trusts the local caller. |
| `orchestrator` | Subset scoped to the active workspace + orchestrator session | Resolved from the launching process's `cwd` and the backend port file. |

`global` is what external clients use. `orchestrator` is used by coding agents
running *inside* a Vibe Kanban workspace, where the working directory identifies
the workspace (`fetch_context_at_startup`, `mod.rs:105-120`). In `global` mode a
missing/failed context fetch is non-fatal — `init()` simply drops the
`get_context` tool.

Both modes include the background-helper tools (`spawn_background_helper`,
`list_background_helpers`, `stop_background_helper`,
`src/task_server/tools/background_helpers.rs`). These are the sanctioned way for
an agent to keep a long-lived subprocess (watcher, tunnel, log follower) running
past the end of its turn: the backend spawns the helper as a tracked
`BackgroundHelper` execution process in its own process group, so the turn-end
process-group reap cannot hit it, while it stays visible in the Processes tab,
survives server restarts like a dev server, and is stopped on workspace archive.
Agents should use these instead of `setsid`/`nohup` tricks, which leak untracked
orphans.

Both modes also include the poller tools (`spawn_poller`, `list_pollers`,
`stop_poller`, `src/task_server/tools/pollers.rs`). A poller *is* a background
helper — the backend compiles the agent's command and interval into a loop
script and starts it as the same tracked `BackgroundHelper` execution process —
so it inherits the whole lifetime story above, and the two share one concurrency
budget rather than getting a cap each. What pollers add is the repeating-interval
shape agents otherwise reach for their CLI's own monitor/watch tools to get; those
are terminated when the turn ends, so `spawn_poller` is the sanctioned
replacement, exactly as the helper tools are for `setsid`/`nohup`. That durability
sentence lives in the `spawn_poller` tool description on purpose: it is what makes
an agent pick this over its CLI's mechanism, so keep it there if the wording is
revised. `interval_secs` is required and never defaulted — a defaulted interval
is a hot loop — and out-of-range values are refused rather than clamped.

`list_pollers` reads `GET /api/workspaces/{id}/execution/pollers`, which filters
on `run_reason == BackgroundHelper && poller.is_some()`, so plain helpers stay on
their own endpoint and the two lists do not overlap. Stopping goes through the
generic `POST /api/execution-processes/{id}/stop` — there is deliberately no
poller-specific stop route. Note that `stop_poller` and `stop_background_helper`
both skip the `resolve_workspace_id` + `scope_allows_workspace` check their
spawn/list siblings run; that asymmetry is intentional parity between the two
tools, tracked for a separate decision covering both rather than fixed on one
side.

## Reading a session before following up

An orchestrator that calls `run_session_prompt` and then only polls
`get_execution` for `status`/`exit_code` is driving blind — it never sees what
the agent actually said, so a follow-up nudge can't respond to anything real.
Two tools close that gap (`src/task_server/tools/sessions.rs`):

- **`get_execution.final_message`** — the last non-empty `AssistantMessage`
  text for that execution, or `null` if the turn never produced one (e.g. it
  errored before responding). Populated on every `get_execution` call, so a
  routine status poll is enough for "what did it just say?".
- **`list_recent_messages`** — the last N normalized messages (newest last),
  structured as `{ role, text, created_at, execution_id }` plus the same
  `final_message`/`status`/`exit_code` `get_execution` returns. Accepts
  `session_id` (resolves the session's latest `CodingAgent` execution) or
  `execution_id` directly; `limit` defaults to 20 (max 100); `roles` optionally
  filters to a comma-separated subset of `user`/`assistant`/`system`/`tool`.
- **`list_all_messages`** — the same response and target/filter behavior, but
  returns every message in the selected execution's available settled
  normalized projection and always reports `has_more: false`. Use it when a
  decision may be older than the recent reader's 100-message maximum. This is
  “all normalized messages Vibe Kanban has available,” not an unbounded raw-log
  replay: an oversized legacy execution without a materialized cache still uses
  the historical normalizer's newest-2,000-raw-message safety window and
  includes its explicit earlier-messages-omitted notice.

- **`search_session_messages`** — the whole session, not one turn: every
  non-dropped `CodingAgent` execution, oldest first, each message tagged with
  `execution_id` and `turn_index`. Filters: `since`/`until` (RFC 3339,
  inclusive), `query` (case-insensitive substring matched against the
  *untruncated* text, with a `match_snippet` per hit), `roles`, and
  `execution_id`. Paged with `limit` (default 50, max 200), `offset`, and
  `order` (`asc`/`desc`); the response carries `total_matches` and `has_more`.
  Served by `GET /api/sessions/{id}/history`
  (`crates/server/src/routes/sessions/history.rs`). Most normalizers leave
  entry timestamps unset, so a message's effective time falls back to its
  turn's `started_at` (`created_at` stays null, `turn_started_at` is
  explicit): time filtering is effectively per turn. Turns outside the window
  are pruned from execution metadata before any log is read; the rest load
  sequentially (cold legacy turns share the historical-normalization permit)
  under a 20 s budget. A budget miss returns `complete: false` plus
  `unscanned_execution_ids` instead of a silently partial answer; a turn
  whose log cannot be read is listed in `unreadable_execution_ids` (also
  `complete: false`) rather than counted as an empty, searched turn.

All of these are read-only projections of the same normalized-logs pipeline the UI's
conversation view and `.../normalized-logs/ws` already use
(`ContainerService::normalized_entries`,
`crates/services/src/services/container.rs`) — served via
`GET /api/execution-processes/{id}/messages`,
`GET /api/sessions/{id}/messages` and `GET /api/sessions/{id}/history`
(`crates/server/src/routes/execution_processes.rs`,
`crates/server/src/routes/sessions/`). None of them opens a websocket or
adds a second store: for a finished process this reads the on-disk normalized
log cache; for a running one it reads the in-memory `MsgStore`. Tool-result and
message text is truncated (4000 chars) before it leaves the backend, so a
large diff or command dump in the conversation can't blow up the response —
use the logs websocket in the UI for the full untruncated transcript.

Use `list_recent_messages` (or `get_execution.final_message`) before every
follow-up `run_session_prompt`; use `list_all_messages` when the recent window
does not contain enough context, and `search_session_messages` for earlier
turns or to find something by time or keyword. A nudge that ignores the agent's messages is
the same blind retry regardless of how it's phrased.

## Recovering a wedged MCP session

Two scoped tools restart executor state without replacing durable user state:

- `restart_session(session_id?, workspace_id?)` queues a fresh coding-agent
  process through the ordinary continuation handoff. In orchestrator mode both
  IDs default to the current context. A session may call the tool on itself: the
  backend commits the restart reservation before the current turn exits, then
  the exit monitor starts the continuation with the existing transcript.
- `restart_workspace(workspace_id?, session_id?)` is heavier. The backend stops
  every workspace-owned process, cold-starts the selected coding-agent session,
  and replays persistent dev-server/background-helper actions that have durable
  launch definitions. Worktree files, Git state, sessions, and conversations
  are not recreated or reset.

Both return a structured recovery generation and per-server registry state.
`connecting` is bounded: executor startup inventory must resolve within 30
seconds or VK publishes a named terminal failure. A successful connection with
zero registered tools is represented separately from a ready tool inventory.

Codex supports `refresh_mcp_tools` through its app-server reload/status protocol.
Claude Code does **not** support in-place refresh and returns `unsupported` with
`restart_session` as remediation. A fresh Claude process does report its
registered tool names in `system/init.tools`; VK captures that executor-owned
inventory so configured-but-absent servers end in `not_registered` instead of
“still connecting” indefinitely.

### The recovery ladder (in the server instructions)

`RECOVERY_LADDER` (`src/task_server/handler.rs`) is appended to the
instructions in every mode.

First the agent reads the error. For a gateway 401 with `token_expired` or
`invalid_token`, call `reauthenticate` with the response's `reauth_target`
(for example `mcp-gateway:sgsc-mcp`), or use `list_reauth_targets` when absent.
Poll `list_reauth_runs` while running, then retry after success. If tools remain
absent, call `refresh_mcp_tools`, or `restart_session` when refresh is unsupported
(Claude Code). A `refused` result names the required human action. Backend targets
such as `sgsc:dp` repair a backend grant rather than the gateway entry credential.

When the error carries `"vk_reported": true`, the
backend answered and explained the failure (authentication, an org token that
is configured but unavailable, a merge refusal, GitHub's own message). No rung
can fix that, so the agent acts on the message and quotes it. The ladder is
only for transport and tool-discovery failures:

1. Retry the call.
2. Call `refresh_mcp_tools` with `workspace_id`, plus `session_id` when the
   workspace has several sessions. An `unsupported` result counts as done.
3. Call `restart_workspace` with `workspace_id`.
4. Only then fall back, and say so in the final report, naming the rung
   reached or the reported error.

Rungs 2 and 3 are VK calls too. When the server itself is unreachable (for
example a Cloudflare 5xx page), go from 1 straight to 4.

Three facts shape this (`vk/7561-investigate-vibe`):

- A workspace agent usually reaches the shared HTTP server in Global mode
  with no context, so no id defaults from context.
- `default_session_id` falls back to the workspace's *only* session. It never
  guesses between several.
- `ToolError.reported` and `kind` come from the response envelope. Only
  envelope-decoded errors are `reported`; transport and proxy failures are
  not.

The text also says:

- a harness "failed to connect" notice for a *differently named* entry is not
  evidence that this server is down (`vk/91d8`);
- scripts get an owner-routed token from
  `GH_REPO=<owner>/<repo> gh auth token`.

Keep the rungs pointing at tools that both routers register.
`recovery_ladder_is_given_in_order_in_every_mode` pins this.

### Shadowed project `.mcp.json` entries

A repository `.mcp.json` can define its own entry for a URL VK already
provides through a deployment runtime route (`VIBE_MCP_RUNTIME_ROUTES`,
public URL → loopback Caddy that adds the Cloudflare Access token).
homelab's `vibe-kanban → https://vibe.vasandani.dev/mcp` is one. In a
sandbox its `${VIBE_KANBAN_*}` header variables are unset, so Cloudflare
answers `302 text/html`. Claude Code then reports
`CLIENT_HTTP_UNEXPECTED_CONTENT`, while the managed `vibe_kanban` entry
works fine. If the project entry uses the *same* name, it replaces the
managed entry and the session gets zero VK tools.

`ClaudeCode::spawn_internal` therefore appends
`--settings {"disabledMcpjsonServers":[…]}` for project entries that meet
two conditions:

- the entry's `url`/`httpUrl` is either side of a runtime route;
- the launched agent's own `$HOME/.claude.json` (the execution's scoped
  home) already has a user-scope entry on the **same** route.

Without that replacement the project entry may be the session's only
connection, and it is kept. Claude Code reads `.mcp.json` from the launch
directory and every ancestor, so all of them are scanned, which covers a
nested `default_working_dir`. A profile that already passes `--settings` is
left alone, with a warning. The repository file itself is never edited. See
`shadowed_project_mcp_servers` and `routed_mcp_server_keys` in
`crates/executors/src/mcp_config.rs`.

## Pull request tools

`create_pr`, `get_pr`, `list_pr_checks`, `merge_pr` and `update_pr`
(`src/task_server/tools/pull_requests.rs`) are registered in both modes.
They are workspace-scoped and pass `scope_allows_workspace`. `repo_id`
defaults to the workspace's only repo. `create_pr` reuses the Create PR
route. The others call `/api/workspaces/{id}/pull-requests/{status,checks,merge,update}`
(`crates/server/src/routes/workspaces/pr.rs`), backed by the default-unsupported
`GitHostProvider` PR methods, which only GitHub implements
(`crates/git-host`). Things to know before changing them:

- **Check coverage is explicit.** Check runs, commit statuses and Actions
  jobs are read independently. Actions jobs stand in *only* when check runs
  are unreadable. `complete` is true only when check runs and statuses were
  both read in full, and a source that reports more entries than were
  fetched is marked `truncated`. Fine-grained PATs commonly get 403 on check
  runs and statuses but can read Actions. Never request GraphQL
  `statusCheckRollup`: without the Checks permission the whole query fails.
- **The merge gate needs two witnesses.** `merge_gate` wants VK's own
  reading of the checks to be passing or none, *and* GitHub's
  `mergeable_state` to be `clean` or `has_hooks`. That way a partially
  readable check list is never enough by itself. `force` skips only this
  gate. Drafts, conflicts (`dirty`) and non-open PRs are always refused.
- **The merge is SHA-guarded.** `PUT pulls/{n}/merge` sends the evaluated
  `head_sha`, so a push that lands in between gets a 409 rather than an
  unchecked merge. Branch deletion is a remote `DELETE git/refs/heads/…`.
  Never use `gh pr merge --delete-branch`, which switches branches in the
  cwd.
- **Credentials.** Every `gh` call runs with `cwd = repo.path`, and `gh pr`
  subcommands pass `--repo`. The deployment's owner-routed `gh` wrapper
  (homelab `vibe-kanban-rebuild.nix`) routes `gh api` by the
  `repos/<owner>/<repo>/…` endpoint, since `gh api` has no `--repo`, so a PR
  on another remote's owner uses that owner's token. A PR URL that none of
  the checkout's remotes own is refused.
- **Errors reach the agent.** Every route error uses
  `error_with_data_and_message`. The MCP envelope decoder
  (`decode_envelope`) also reports status, content type and a ≤ 500-char
  body excerpt for non-2xx or non-JSON responses, and uses `error_data` when
  a route sent no message.

## Backend resolution (important)

`resolve_base_url` (`src/bin/vibe_kanban_mcp.rs:100-134`) decides which backend the
MCP talks to, in this priority order:

1. **`VIBE_BACKEND_URL`** — full URL, used verbatim. **Preferred.**
2. **`MCP_HOST`/`MCP_PORT`** (falling back to `HOST` / `BACKEND_PORT` / `PORT`) —
   assembled into `http://host:port`.
3. **Port file** — `${TMPDIR:-/tmp}/vibe-kanban/vibe-kanban.port`, written by the
   running backend. Read via `read_port_file` (`crates/utils/src/port_file.rs`).

The URL is resolved **once at process start** and cached for the life of the
subprocess (one MCP client session).

### Failure mode: intermittent availability via the port file

When neither `VIBE_BACKEND_URL` nor the port env vars are set, the MCP depends on
the port file. Historically that path had three sharp edges, each now addressed in
code (see **Resilience** below):

- **Read-once, no retry.** `read_port_file` used to do `fs::read_to_string(path)?`
  and fail on the first miss. The error propagated out of `resolve_base_url`, so the
  binary exited **before** `serve(stdio())` — the MCP server never connected for that
  session. → *Now retried with backoff.*
- **Non-atomic write.** The backend wrote the port file in place
  (`fs::write`, no temp+rename). During a backend restart there was a sub-second
  window where the file was empty or partial; an MCP launched in that window read
  garbage and exited. → *Now written atomically via temp+rename.*
- **No staleness check, cached URL.** The reader never verified the port was
  listening, and the resolved URL was cached for the whole session. If the backend
  later restarted on a different port, the long-lived MCP kept pointing at the dead
  one — the server stayed "connected" but every tool call failed until the client
  session was restarted. → *Now re-resolved and retried on connection failure.*

Together these presented as **"the MCP is only available intermittently"**, correlated
with backend restarts rather than anything in the client config. The classic symptom
of the third edge: the tool **reconnects at the tooling layer, but every backend call
fails** (e.g. "Unable to connect. Is the computer able to access the url?").

### Resilience (implemented)

Backend resolution now self-heals without any config change:

- **Atomic port-file writes** — `write_port_file_with_proxy`
  (`crates/utils/src/port_file.rs`) writes to a process-unique `*.tmp` file and
  `rename`s it into place, so readers never observe an empty/partial file.
- **Retry-with-backoff reads** — `read_port_info` retries the read a bounded number
  of times (~1s total) to ride out the restart window instead of failing on the
  first miss.
- **Reconnect-on-failure** — `McpServer` holds `base_url` behind an
  `Arc<RwLock<String>>`. When a tool's HTTP call fails with a transient connection
  error (`send_with_reconnect` in `src/task_server/tools/mod.rs`), the server
  re-resolves the backend URL (`crate::backend::resolve_base_url`), retargets the
  request at the new host/port, and retries once. A long-lived session therefore
  follows the backend across a restart+port-change instead of staying pinned to the
  dead port. URL changes and retries are logged at `warn`.

### Still preferred: pin the backend URL

Set `VIBE_BACKEND_URL` in the MCP server entry's `env` so resolution is
deterministic and never touches the port file at all. This is durable only if the
backend listens on a fixed port (e.g. `PORT`/`BACKEND_PORT` pinned in `.env` or the
service definition).

For a self-hosted/prod server, the most durable form is to pin both
`BACKEND_PORT` and `VIBE_BACKEND_URL` in the service manager's environment so the
server *and* the coding agents it launches inherit them. See the example
`vibe-kanban.service.example` + `vibe-kanban.env.example` at the repo root
(front the loopback port with a reverse proxy — see `Caddyfile.example`). Those
examples also run **our** build — the compiled `server` binary directly rather
than the public `npx vibe-kanban` package — and set `VIBE_KANBAN_MCP_COMMAND`
(see below) so launched agents spawn our MCP binary too.

### Launching our MCP build in agents (not the public package)

The MCP entry written into launched agents' configs comes from
`crates/executors/default_mcp.json`, whose default is `npx -y vibe-kanban@latest
--mcp` — the **public** package. A self-hosted deployment overrides this without
patching the file via two env vars read by `PRECONFIGURED_MCP_SERVERS`
(`crates/executors/src/mcp_config.rs`):

- `VIBE_KANBAN_MCP_COMMAND` — the executable (e.g. the co-located
  `vibe-kanban-mcp` binary from `local-build.sh`). Running the binary directly
  needs no args (defaults to global mode).
- `VIBE_KANBAN_MCP_ARGS` — optional whitespace-separated args; e.g. to pin a
  privately published package: `command=npx`,
  `args="-y @ourscope/vibe-kanban@X.Y.Z --mcp"`.

Unset ⇒ the public default is used unchanged, so this is opt-in and doesn't
affect normal/public installs.

```json
{
  "mcpServers": {
    "vibe_kanban": {
      "command": "npx",
      "args": ["-y", "vibe-kanban@latest", "--mcp"],
      "env": { "VIBE_BACKEND_URL": "http://127.0.0.1:3334" }
    }
  }
}
```

> **Caveat:** Vibe Kanban's "Settings → MCP Servers → Save Settings" rewrites this
> entry from `crates/executors/default_mcp.json`, which has no `env` block, so a UI
> save strips `VIBE_BACKEND_URL`. Re-pin after saving, or export
> `VIBE_BACKEND_URL` in the environment that launches the agent so it is inherited
> regardless of the config file.

Pinning is still the most deterministic option, but it is no longer *required* for
stability — the resolution path is now robust on its own (retry-with-backoff reads
and atomic writes in `crates/utils/src/port_file.rs`, reconnect-on-failure in this
crate). See **Resilience** above.

## How config reaches Vibe Kanban-launched agents

When Vibe Kanban launches a coding agent, it writes MCP config into **that agent's
own global config file** — not a per-session temp file. The canonical default lives
in `crates/executors/default_mcp.json` (embedded at build time as
`PRECONFIGURED_MCP_SERVERS`, `crates/executors/src/mcp_config.rs:25-27`).

Per-executor destinations (`crates/executors/src/executors/mod.rs:127-171`):

| Executor | Config file | MCP key | Format |
|----------|-------------|---------|--------|
| Claude Code | `~/.claude.json` | `mcpServers` | JSON |
| Cursor | `~/.cursor/mcp.json` | `mcpServers` | JSON |
| Codex | `~/.codex/config.toml` | `mcp_servers` | TOML |
| Amp | `~/.config/amp/settings.json` | `amp.mcpServers` | JSON |
| Gemini | `~/.gemini/settings.json` | `mcpServers` | JSON |
| Opencode | `~/.config/opencode/opencode.json[c]` | `mcp` | JSON/JSONC |
| Copilot | `~/.copilot/mcp-config.json` | `mcpServers` | JSON |
| Droid | `~/.factory/mcp.json` | `mcpServers` | JSON |
| Qwen | `~/.qwen/settings.json` | `mcpServers` | JSON |

The canonical stdio definition is adapted to each executor's schema on save by
`apply_adapter` (`crates/executors/src/mcp_config.rs:379-413`). The settings UI
(`packages/web-core/src/shared/dialogs/settings/settings/McpSettingsSection.tsx`)
reads/writes via `GET`/`POST /api/mcp-config`
(`crates/server/src/routes/config.rs:300-407`), which merges into the agent's file
and preserves JSONC comments / TOML structure.

**Most common "my agent doesn't see the MCP" cause:** the MCP Servers page is
**per-executor**. Config saved while one executor is selected lands in that
executor's file only. If your workspaces launch a different executor, switch the
dropdown to match and re-save. Verify with:

```bash
grep -l "vibe.kanban" ~/.claude.json ~/.cursor/mcp.json ~/.codex/config.toml \
  ~/.config/amp/settings.json ~/.gemini/settings.json \
  ~/.config/opencode/opencode.json* ~/.copilot/mcp-config.json \
  ~/.factory/mcp.json ~/.qwen/settings.json 2>/dev/null
```

Note that `~` is the agent's `$HOME`. If sessions run in a sandbox with a different
`$HOME`, the config files above will not exist there.

## Configuring an external client manually

Any MCP client can launch the stdio server directly:

```json
{
  "mcpServers": {
    "vibe_kanban": {
      "command": "npx",
      "args": ["-y", "vibe-kanban@latest", "--mcp"]
    }
  }
}
```

Arguments after `--mcp` are passed through to the `vibe-kanban-mcp` binary
(e.g. `--mode orchestrator`). Add an `env` block with `VIBE_BACKEND_URL` to pin the
backend as described above.

## Remote OAuth access (ChatGPT and other OAuth-only MCP clients)

Some remote MCP clients can only authenticate with OAuth: ChatGPT custom
connectors, claude.ai and similar. They cannot hold the deployment's static
bearer or Cloudflare Access service-token headers. For them, the VK
**server** (not this crate) embeds a small OAuth 2.1 authorization server,
`crates/server/src/mcp_oauth/`. The MCP transport itself is still the
deployment's stdio→Streamable-HTTP bridge (supergateway) running this crate
in `global` mode, so OAuth clients get the full global tool set.

- **Opt-in.** `VK_MCP_OAUTH_PUBLIC_URL` (a bare `https` origin, or `http` on
  loopback) names the issuer. Unset, every route below answers `404`.
- **Endpoints.**
  - Discovery: `/.well-known/oauth-protected-resource[/oauth/mcp]`
    (RFC 9728) and `/.well-known/oauth-authorization-server` (RFC 8414).
  - Dynamic registration: `POST /oauth/register` (RFC 7591).
  - Consent: `GET/POST /oauth/authorize`, a server-rendered page.
  - Tokens: `POST /oauth/token`.
  - The reverse proxy's token check: `/api/mcp-oauth/verify`.
  - Owner management: `GET /api/mcp-oauth/grants` and
    `DELETE /api/mcp-oauth/grants/{id}`.
- **Resource.** The protected resource is `<issuer>/oauth/mcp`. The reverse
  proxy `forward_auth`s it to `/api/mcp-oauth/verify` (`204` or `401` with
  `WWW-Authenticate: Bearer resource_metadata=…` and a JSON-RPC body), then
  rewrites it to the bridge's `/mcp`. It is deliberately **not** the
  existing `/mcp`. That route trusts Access-only headers, and an edge bypass
  for OAuth clients would make those headers forgeable.
- **Security properties.**
  - Authorization codes need PKCE S256 and are single use, valid for 60 s.
  - Access tokens last 1 h. Refresh tokens last 30 d and rotate on use.
  - Reusing a rotated refresh token, or replaying a code, revokes the grant.
  - Every secret is stored only as a SHA-256 hash.
  - Unknown clients or unregistered redirect URIs get an error page and are
    never redirected.
  - The consent form carries a one-time server-side token and is
    `no-store` and non-framable.
  - Registration is bounded: at most 200 clients, and clients that never
    obtain a grant are pruned after 24 h.
- **Consent is the human gate.** `/oauth/authorize` must sit behind the
  host's own login (Cloudflare Access SSO in the reference deployment). Only
  discovery, registration, token and `/oauth/mcp` may skip it at the edge.
- **Deployment.** For the reference deployment (`vibe.vasandani.dev`; edge
  bypass restricted to OpenAI's published connector ranges, Caddy route on
  think2), see homelab `docs/vibe-kanban-mcp-deployment.md`. Admitting
  another vendor (e.g. claude.ai) needs only an edge allowlist for its
  egress. VK's code is vendor-neutral.

The stdio path described above is unaffected and remains the supported route
for locally running agents.

## Testing

```bash
cargo test -p mcp
```

Unit tests live alongside the code (e.g. arg parsing in
`src/bin/vibe_kanban_mcp.rs`). Add tests for new tools and for backend-resolution
edge cases.

## Issue comment delivery tools

`create_issue_comment`, `list_issue_comments` and `deliver_issue_comment` live in
`src/task_server/tools/issue_comments.rs`. They are registered in **global mode
only**, because orchestrator mode deliberately has no remote-issue tools.

- **No delivery logic here.** The tools call the backend's shared delivery path:
  `POST /api/issue-comments`, `POST /api/issue-comment-deliveries` and
  `GET /api/issues/{id}/comments`. These are owned by
  `crates/server/src/issue_comment_delivery.rs`, so the MCP and the issue panel
  report the same persisted outcome.
- **`intent` is required, with no default.** It is `note` or `reply_to_agent`.
  Intent is never inferred from the comment text.
- **The idempotency key is fixed in the MCP process.** `comment_id` is generated
  here when the caller omits it, and it is returned. A retried call with the
  same id therefore cannot create a second comment or delivery.
- For an owner-bound conditional reply, pass `expected_execution_id`,
  `expected_author_id`, `target_session_id` and the caller's persisted
  `comment_id`. The coordinator verifies its authenticated identity before
  saving. Use the same comment ID and arguments to read a repeated submission.
  The coordinator dispatches the saved reply independently of the MCP request.
- A saved guarded reply can be pending or dispatching while the coordinator
  correlates its worker execution. Read the delivery state and execution ID.
  Worker admission alone leaves the receipt pending. The worker exit and any
  resulting effect have their own evidence.
- **The loop guard needs the origin.** The MCP sends `origin_session_id`
  (`orchestrator_session_id`) and `origin_workspace_id` (`scoped_workspace_id`)
  from its context. The backend uses them for the self-target and
  hop-count guards.

