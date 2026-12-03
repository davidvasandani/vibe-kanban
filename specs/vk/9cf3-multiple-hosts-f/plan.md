# Implementation Plan: Local-first 1Password Connect reads

**Spec**: `./spec.md`
**Status**: Draft
**Also read**: `./technical-spec.md`, `./implementation-plan.md`, `./prior-knowledge.md`

## Technical Context

- Language: Rust (`crates/services`), docs in MDX, deployment in Nix.
- The whole change lives in one module:
  `crates/services/src/services/environment_secrets.rs` (1336 lines). Its
  pieces:
  - `Credentials { connect: Option<(host, token)>, service_account }`, built by
    `select_credentials` (line 379).
  - `read_with_credentials` (line 440): Connect first under
    `breaker.attempt_timeout`, then the service account.
  - `ConnectBreaker` (line 45): process-wide, keyed by the host string, 10 s
    attempt timeout, 60 s cooldown.
  - `read_reference` (line 524): maps `InvalidValue` before any fallback.
  - `read_command` (line 497): strips every ambient `OP_*` variable, then sets
    only the chosen credential.
- Two callers feed the same resolver (constitution XXI, one convention):
  - `crates/local-deployment/src/container.rs:5858` resolves organization Env
    Vars at launch. The token is the org's `OP_CONNECT_TOKEN`.
  - `crates/services/src/services/github_credentials.rs:125` and
    `github_owner_tokens.rs:290` resolve GitHub owner tokens. The token is the
    org's, or the operator's `VK_SERVER_OP_CONNECT_TOKEN_FILE` with the ambient
    `OP_CONNECT_HOST` (`server_credentials`, line 280).
- Nothing outside `environment_secrets.rs` calls `op` directly. A grep for
  `environment_secrets` across `crates/server`, `crates/local-deployment` and
  `crates/services` finds no worker-side resolver call. FR-15 therefore holds if
  this change adds none.
- `url = "2.5"` is already a dependency of `crates/services`.
- Deployment: the VK Nix module lives in the `homelab` repository. **It was not
  readable from this session** (also noted in the spec). Every Nix step below
  is a plan to be confirmed against that repo, not a verified fact.

## Architecture & Approach

### A. Host configuration (one non-secret variable plus the ambient VIP)

Read from the server process environment, the same trust source as
`VK_SERVER_OP_CONNECT_TOKEN_FILE`. Never from organization Env Vars (FR-1).

| Variable | Meaning |
|---|---|
| `VK_OP_CONNECT_LOCAL_HOST` | URL of this host's own Connect listener. Unset on the coordinator and any host without one. |
| `OP_CONNECT_HOST` (ambient, already present) | The operator's VIP (`http://<vip>:8081` in the deployment). The server already pairs it with `VK_SERVER_OP_CONNECT_TOKEN_FILE`. It is the binding for the local listener. |

**Why bind to the ambient VIP.** The request adds a hard requirement: do not
send operator or org tokens to untrusted endpoints. An organization may point
`OP_CONNECT_HOST` at any Connect server it owns. The local listener belongs to
the operator and replicates the operator's VIP. Without a binding, such an
org's token would be sent to the operator's listener, a token sent to an
endpoint it was not issued for. So the local attempt is made **only when the
credential's own normalized host equals the server process's ambient
`OP_CONNECT_HOST`**. This is a pure string comparison on normalized URLs, so it
needs no network call. The same rule covers the operator token, whose host is
that ambient value. A second variable naming the VIP would only duplicate a
value the process already has and could drift from it, so none is added.

### B. Parse once, fail loud (new pure function)

`LocalConnect::from_env(env: impl Fn(&str) -> Option<String>)`. It follows the
`server_credentials_from` pattern (line 284), so tests inject the environment.

- `VK_OP_CONNECT_LOCAL_HOST` unset or blank: `Ok(None)`. No local attempt, no
  log (FR-4, FR-14). The ambient `OP_CONNECT_HOST` is not inspected.
- Local set but ambient `OP_CONNECT_HOST` missing, blank or unparseable, or
  local unparseable: configuration error naming the variable. It never echoes
  the value. This is a new `EnvironmentSecretError` variant
  (`LocalConnectConfig { variable }`), mapped to `BadRequest` like its
  siblings in `crates/server/src/error.rs:198`. A half-configured host must
  not quietly fall back to sending tokens somewhere unintended.
- Validation uses `url::Url`:
  - scheme `http` or `https`;
  - a host is present;
  - no userinfo, query or fragment;
  - the host is not an unspecified address (`0.0.0.0`, `::`).
- Normalization: lowercase scheme and host, drop the default port and trailing
  slash. It is applied to the local address, the ambient VIP and the
  credential's host before comparison.
- If local equals the VIP after normalization, `from_env` returns a value that
  produces no local attempt (FR-14).

Not enforced: loopback-only. See Open Question 2.

### C. Endpoint list per lookup

Change `Credentials.connect` from one pair to a token plus an ordered endpoint
list:

```text
connect: Option<ConnectCredential { token, endpoints: Vec<Endpoint> }>
Endpoint { host: String, kind: Local | Vip }
```

`select_credentials` gains a `&LocalConnect` argument. It builds
`[Local?, Vip]`. Local is included only when:

1. a local address is configured, and
2. the normalized credential host equals the ambient `OP_CONNECT_HOST`, and
3. it differs from the credential host (so no duplicate, FR-11/FR-14).

The existing literal-pair validation (`IncompleteConnect`, `usable_literal`)
runs first and unchanged (FR-8, FR-9). The same `token` is used for every
endpoint. There is no other token source (FR-8).

`resolve_with_provider` takes the `LocalConnect` next to `fallback` and is
called from `resolve_environment_secrets`, which reads it from the process
environment. This is the only new entry point.

### D. Resolution loop

Replace the single Connect block in `read_with_credentials` with a loop over
`endpoints`, then the existing service-account step. For each endpoint:

1. Skip it if `breaker.is_silent(endpoint.host)`. The breaker is already keyed
   by host string, so a silent local address never suppresses the VIP and the
   other way round (FR-10). No change to `ConnectBreaker`.
2. Run `read_reference` under `breaker.attempt_timeout`.
3. `Ok(value)` returns at once (FR-6).
4. `Err(InvalidValue)` returns at once. No VIP, no service account (FR-7).
5. Any other error or a timeout: record `(kind, cause)`. On timeout call
   `mark_silent(host)`. Continue to the next endpoint. The stderr
   classification is recorded for the message but never decides whether to
   retry (FR-5).

After the loop, the service-account step is unchanged (FR-9). It still runs
only after every attempted endpoint failed. A host that is silent counts as a
failed attempt, as it does today (line 474).

Each attempt spawns its own `op` child through `read_command`. That function
already clears every ambient `OP_*` variable and sets only the chosen
credential. The `VK_OP_CONNECT_LOCAL_*` names are not `OP_*`, and the child
sets only `OP_CONNECT_HOST`/`OP_CONNECT_TOKEN`, so the child never sees
them. Argv stays token-free.

Time budget: two attempts at 10 s is 20 s, inside `RESOLVE_TIMEOUT` (30 s).
Breaker memory makes the slow case rare. The service-account read after two
timeouts can still hit the 30 s total and return `TimedOut`. That is the
existing outcome for an overrun, and it is documented, not changed.

### E. Errors and logs (FR-12, FR-13; constitution LV)

- Add `Via::ConnectLocal`: "the local 1Password Connect listener
  (VK_OP_CONNECT_LOCAL_HOST)". It names the input, not the address.
- Add `EnvironmentSecretError::ConnectFailed { variable, local: LookupFailure,
  vip: LookupFailure }`, returned when both endpoints were attempted and no
  service account succeeded. Its message names both configuration inputs, the
  cause for each, and the remedy text `LookupFailure` already carries.
- A single-endpoint install still returns today's `ReadFailed { via: Connect }`
  unchanged, so those messages and tests do not move (FR-14).
- Update `resolve_with_binary`'s `map_err` (line 424) and `without_variable`
  (line 239) so the new variant gets the variable name the same way.
- Log: the existing `tracing::warn!` pattern with `variable`, `?cause`,
  `timed_out`, and the endpoint `kind`. Never the address, token, reference or
  value.

### F. Credential isolation (the user's explicit requirement)

| Risk | Control |
|---|---|
| Org token sent to the operator's listener | Local attempt only when the credential's host equals the ambient `OP_CONNECT_HOST` (A, C). |
| Operator token sent to an org-chosen host | Unchanged: `server_credentials` pairs the file token with the ambient `OP_CONNECT_HOST`, never with org Env Vars. |
| Local address taken from org input | Read only from the process environment; `OP_CONNECT_HOST` stays the org's (FR-1, FR-2). |
| Another host's listener contacted | Each host reads only its own variable. No discovery. No code on workers. |
| Worker re-derives the endpoint | No resolver call is added on workers. A test asserts the resolver's only callers are the existing ones (see Test plan). |
| Token reaches logs, errors or argv | New messages carry names and categories only. `read_command` is reused as is. A capture test checks it. |
| Token forwarded after redirect or alternate identity | None added. The token is never substituted. A missing or invalid org token fails exactly as before (FR-8). |
| Half-configured host (local set, no ambient VIP) | `from_env` errors; it does not guess. |
| Service account tried while a Connect endpoint was never attempted | It still waits for every attempted endpoint. A binding mismatch skips the local attempt only; the VIP attempt still happens. |

### G. Nix deployment (homelab, to confirm)

Done in the `homelab` repository, not here. Steps:

1. Find the VK service module and the option that already supplies
   `OP_CONNECT_HOST` (the VIP, `http://<vip>:8081`) and
   `VK_SERVER_OP_CONNECT_TOKEN_FILE`. That ambient value is the binding; no
   second VIP variable is needed.
2. Add one per-host option, default `null`, for the node-local listener URL.
   It comes from the host's own configuration (the Connect module's listen
   address and port), not a literal.
3. When non-null, set `VK_OP_CONNECT_LOCAL_HOST` in the service environment.
   When null, set nothing. The coordinator and listener-less hosts stay null.
4. Add a Nix `assertions` entry: local set requires the VIP option set and
   different from it.
5. No token in the unit environment or the Nix store. The token stays in the
   existing credential file.
6. Verify with a host whose listener is stopped (fallback to the VIP) and with
   the coordinator (no local attempt). Record the result in the wiki (step 4 of
   `implementation-plan.md`).

### H. Documentation

- `docs/settings/organization-settings.mdx` (step 3, lines 160-197): describe
  the optional local listener, local-first order, per-endpoint 10 s/60 s
  suppression, the case with no local address, the binding rule, and the new
  two-endpoint error row.
- `docs/settings/projects-repositories.mdx` (lines 221-229, server credential
  table): add `VK_OP_CONNECT_LOCAL_HOST`, noting it is host configuration and
  not a secret, and that it applies only to credentials whose host is the
  ambient `OP_CONNECT_HOST`.

## Test plan (constitution II)

All in `environment_secrets.rs` tests, using `fake_op`/`fake_routed_op`
(lines 867-937). The fake gains a per-host branch and logs each call with its
host, so order and counts are assertable.

| Acceptance criterion | Test |
|---|---|
| Local works, VIP not contacted | Call log shows one `local`, no `vip`. |
| Local fails, VIP works | Log is exactly `local`, `vip`. |
| Any local failure retried once (not-found and token-rejected stderr too) | Table of exit codes and stderr; each yields the VIP answer. |
| Invalid value terminal | Too large, NUL, non-UTF-8 from local: `InvalidValue`; no `vip` or `sa` call. |
| Both fail, no service account | `ConnectFailed`; the message names the variable and both causes; captured error, `tracing` output and `Debug` contain no token, reference, value or local address. |
| No local address | Calls, results and errors equal the existing tests. |
| Silent local, silent VIP | Paused clock. Local times out, later lookup skips local and reaches VIP; after 60 s local is retried. Mirror for a silent VIP. |
| Service account and invalid-value unchanged | Existing tests run unmodified. |
| Binding | Org host differs from the ambient `OP_CONNECT_HOST`: no `local` call, the token never reaches the local host. Equal after normalization (case, default port, trailing slash): local called. |
| Config | `from_env`: both unset, only local set (no ambient VIP), userinfo, query, bad scheme, `0.0.0.0`, local equals VIP. |
| Operator token | `server_credentials` plus binding: local attempted for the operator token, whose host is the ambient `OP_CONNECT_HOST`. |
| Child isolation | Extend `reader_does_not_put_token_in_argv...` (line 815): the local-endpoint child has no `VK_OP_CONNECT_LOCAL_HOST` and no service-account token. |
| No worker resolver | A test greps the source tree for `environment_secrets::` use outside the allow-listed files, so a new caller fails the suite (FR-15). |

Then `pnpm run format`, `cargo test -p services environment_secrets`,
`pnpm run backend:check`, `pnpm run lint` (after
`pnpm install --frozen-lockfile` in this fresh worktree).

## Data Model
See `./data-model.md`.

## Contracts
See `./contracts/host-configuration.md` and `./contracts/resolution-behavior.md`.

## Research Notes
See `./research.md`.

## Constitution Check

Checked against `.specify/memory/constitution.md` (principles I-LXI, plus the
`Review for vk/9cf3-multiple-hosts-f` section at the end).

- **XLV** (credentials follow the target): holds. Same settings-owned token for
  every endpoint; a fallback changes the endpoint, never the identity. The
  binding in A extends this: a token is sent only where its host is declared.
- **LV** (failures name input and cause, never output): holds. New messages name
  `VK_OP_CONNECT_LOCAL_HOST` and `OP_CONNECT_HOST` with fixed categories.
- **XXIII** (coordinator-resolved snapshots): holds. No resolver on workers.
  Guarded by a test.
- **XXIV** (one settings authority): the new variables are deployment
  environment, not agent MCP configuration. They do not touch native agent
  tables.
- **XXI** (one convention): GitHub owner tokens and Env Vars keep one resolver.
  No second fallback rule at any call site.
- **XLIII** (deadlines): each attempt has its own 10 s deadline; the total
  stays inside 30 s.
- **III, VI** (small, reuse): extends the existing breaker, `read_command` and
  test fakes. No new crate, no new process, no network client.
- **II** (test the contract): see the test plan.
- **XIX** (observability is read-only): no metric or health probe decides
  routing. The decision is a lookup outcome, not a liveness read.

**Resolved deviation 1.** The constitution's earlier transport-only fallback
line conflicted with the spec (FR-5). The constitution's review section for
this feature now states the spec's rule: retry on any non-terminal failure,
because `op read` hides the real cause. It also records the ambient-VIP binding.

**Open deviation 2.** The review asks for a "Connect unreachable" cause. This
plan reports per-endpoint naming instead (E), because a new cause would change
today's single-endpoint messages and break FR-14. If wanted, it can be added
for the two-endpoint message only.

## Risks & Dependencies

- **Homelab not verified.** The VIP URL, the `:8081` port, the option names and
  the per-host listener address come from the request, not from the homelab
  repo. The request wording "existing VIP.:8081" was read as "the VIP URL on
  port 8081". Confirm before step G.
- **Ambient VIP dependency.** Local-first works only where the server process
  has `OP_CONNECT_HOST`. A missing one with the local variable set is a loud
  config error by design. An org token for a different host silently skips the
  local attempt and uses its own host exactly as today. That is the safe
  direction.
- **Retry on every failure.** A rejected token at the local listener is retried
  at the VIP, so a bad token produces two failed requests in the audit trail.
  The error then says both failed.
- **Timeouts.** A dead local that hangs costs 10 s on the first launch of each
  60 s window. Same bound as the VIP today.
- **Dependencies.** The `op` binary (`effective_binary_for(CliToolId::Op)`)
  and its Connect support are unchanged. Renovate-owned pins are untouched.

## Open Questions

1. Confirm in `homelab`: the VIP option name, the listener address option, and
   that `http://<vip>:8081` is the deployed endpoint.
2. Restrict `VK_OP_CONNECT_LOCAL_HOST` to loopback? The spec says nothing is
   derived from a fixed loopback address, and a containerised listener may
   have a private address. The plan allows any validated address, since the
   ambient-VIP binding in A already protects org tokens. Operator to decide.
3. Resolved: the constitution's fallback line now matches FR-5 (see Resolved
   deviation 1).
