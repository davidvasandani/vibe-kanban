# Research: isolated Sweetgreen Codex credentials

## Decision 1: do not equate the profile environment map with login

`crates/executors/src/env.rs::ExecutionEnv::with_profile` merges the selected
profile's environment over the runtime environment, but the deployed Codex
0.171.0 reports `Not logged in` for a clean home containing only
`OPENAI_API_KEY`. Its login help states that `codex login --with-api-key` reads
the API key from standard input. Its example pipes `printenv OPENAI_API_KEY`
into that input. The login command then persists login state. Environment
precedence is therefore not authentication precedence.

## Decision 2: do not use `CODEX_HOME` as a profile selector

Cluster preparation (`crates/worker/src/execution.rs`) explicitly replaces any
profile-supplied `CODEX_HOME` with an execution-owned path and links canonical
authentication into it. Local execution passes the merged profile environment
to Codex, so a local profile can redirect `CODEX_HOME`; that is not portable to
the cluster deployment in scope and bypasses Vibe Kanban's scoped-home
continuation/configuration contract. The homelab service owns the canonical
persistent Codex home. A general recipe based on `CODEX_HOME` would therefore
be misleading and can conflict with continuation, MCP, and credential state.

## Decision 3: separate API-key and OAuth workflows

An API key can be supplied to the login command through a process environment
value. An interactive Codex login also persists vendor-managed authentication
state under the Codex home. They are not interchangeable, and neither is
isolated by the current named profile. This task gives an explicit stop
condition instead of inventing an unimplemented isolation guarantee.

## Alternatives rejected

- **Run `codex login` after selecting Sweetgreen:** profile selection does not
  create an independently owned persistent login home, so this can affect the
  canonical personal login.
- **Put a second home in profile `CODEX_HOME`:** execution owns that variable;
  overriding it is not a stable or supported user contract.
- **Change the deployment:** outside this task's Vibe Kanban-only service
  boundary; the product needs execution-scoped profile auth instead.
