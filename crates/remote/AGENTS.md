# Remote Crate — Agent Guidelines

The `remote` crate is the hosted Vibe Kanban Cloud server: an Axum HTTP API, a React SPA frontend, and real-time sync via ElectricSQL.

> See also: [root AGENTS.md](../../AGENTS.md) for repo-wide conventions.

## Architecture

```
remote-server (Axum, port 8081)
  ├── /v1/*         REST API (CRUD + auth + webhooks)
  ├── /shape/*      ElectricSQL proxy (auth-gated shape subscriptions)
  └── /srv/static   React SPA (built by Vite, served as fallback)

PostgreSQL (port 5432)
  └── wal_level=logical, electric_sync role with REPLICATION

ElectricSQL (port 3000, internal)
  └── Subscribes to Postgres via logical replication, streams shapes over HTTP
```

## Build & Run

```bash
# (from the repo root)
pnpm run remote:dev

# Run desktop client against local server
export VK_SHARED_API_BASE=http://localhost:3000
pnpm run dev
```

To teardown and clean the remote stack (including wiping the database):

```
(from the repo root)
pnpm run remote:dev:clean
```

Multi-stage Docker build: Node (frontend) → Rust (server) → Debian slim runtime.

The billing crate (`vk-billing` feature) is a private dependency stripped at build time when `FEATURES` is empty. Do not add imports from the `billing` crate without gating them behind `#[cfg(feature = "vk-billing")]`.

## Key Modules

| Module | Purpose |
|--------|---------|
| `app.rs` | Server bootstrap: pool → migrations → electric role → JWT → OAuth → services → listen |
| `config.rs` | `RemoteServerConfig` parsed from env vars. Empty strings treated as unset. |
| `state.rs` | `AppState` shared across all routes (pool, JWT, OAuth, billing, R2, etc.) |
| `shapes.rs` | 16 const `ShapeDefinition<T>` instances for ElectricSQL sync |
| `shape_definition.rs` | `ShapeDefinition` struct, `ShapeExport` trait, `define_shape!` macro |
| `mutation_definition.rs` | `MutationBuilder` for type-safe CRUD routes + TS type generation |
| `response.rs` | `MutationResponse<T>` — wraps data + Postgres `txid` |
| `routes/electric_proxy.rs` | Auth-gated proxy forwarding shape requests to ElectricSQL |
| `routes/mod.rs` | Router tree, SPA fallback from `/srv/static` |
| `db/mod.rs` | Pool creation, migrations, `ensure_electric_role_password()` |
| `auth/` | JWT, OAuth providers (GitHub/Google), session middleware |
| `release_tracking/` | Release-gated Done (fork addition): reads the binary's own `release.json`, waits a settle period, verifies merged PRs are ancestors of the release commit via GitHub compare, then completes their issues. See "Release-gated Done" below |
| `jira/` | Bidirectional Jira sync (fork addition): REST client, status mapping, per-field 3-way merge, background reconciler; per-project config via `routes/jira_sync.rs`, links streamed via `PROJECT_JIRA_LINKS_SHAPE` |

## ElectricSQL Integration

Vibe Kanban uses [ElectricSQL](https://electric-sql.com) as a read-path sync engine: Postgres → ElectricSQL → clients over HTTP shapes. Writes go through the REST API.

### How It Works

1. **Shapes** are single-table subscriptions with optional `WHERE`/`columns` filters, defined as constants in `shapes.rs`.
2. The **electric proxy** (`routes/electric_proxy.rs`) checks org/project membership, then forwards shape requests to the internal ElectricSQL service.
3. **Mutations** (create/update/delete) go through REST endpoints and return `MutationResponse<T>` containing the Postgres transaction ID (`txid`).
4. The frontend uses `txid` to know when Electric has caught up — once the mutation appears in the Electric stream, optimistic state is dropped.

### The txid Handshake

Every mutation handler must return the Postgres transaction ID:

```rust
// In a route handler
let result = db::issues::create_issue(&pool, &payload).await?;
// MutationResponse includes txid from pg_current_xact_id()
Ok(Json(MutationResponse { data: result.data, txid: result.txid }))
```

The frontend awaits this txid on the Electric stream before dropping optimistic state. Omitting the txid causes UI flicker.

### Adding a New Synced Table

1. **Create a migration** that creates the table and calls `ALTER TABLE ... REPLICA IDENTITY FULL` + `CALL electric.electrify('table_name')` (see `20260114000000_electric_sync_tables.sql` for examples).
2. **Define a shape** in `shapes.rs` using the `define_shape!` macro. Shapes are parameterised by scope (organization, project, issue).
3. **Add a proxy route** if the shape needs a new scope pattern in `electric_proxy.rs`.
4. **Return txid** from all mutation routes for that table.

### Security

- **ElectricSQL is internal only** — never expose it directly to clients. All shape requests go through the auth-gated proxy in `electric_proxy.rs`.
- Shape definitions (table, WHERE, columns) are server-controlled constants. The client cannot request arbitrary tables.

## Mutation Pattern

All CRUD routes follow a consistent pattern using `MutationBuilder`:

```rust
MutationBuilder::<Entity, CreatePayload, UpdatePayload>::new("entities")
    .list(list_handler)
    .get(get_handler)
    .create(create_handler)
    .update(update_handler)
    .delete(delete_handler)
    .build()
```

This generates both the Axum router and TypeScript type metadata (via `HasJsonPayload<T>` trait). When adding a new entity, follow this pattern so types are auto-generated by `pnpm run generate-types`.

## Authentication & Authorisation

- **JWT** (`auth/jwt.rs`): Signed with `VIBEKANBAN_REMOTE_JWT_SECRET`. All protected routes use `require_session` middleware.
- **OAuth** (`auth/provider.rs`): GitHub and Google. At least one must be configured. Empty env vars are treated as disabled.
- **Membership**: All resource routes check organisation/project membership before DB access. Use `RequestContext` from the middleware to get user info.

## Frontend (`packages/remote-web/`)

- React 18 + React Router 7 + Vite + Tailwind
- Built during Docker image creation, served from `/srv/static`
- Uses `VITE_APP_BASE_URL` and `VITE_API_BASE_URL` (baked in at build time)
- OAuth uses PKCE flow (`pkce.ts`)
- ElectricSQL shapes consumed via the proxy at `/shape/*`

## Release-gated Done

`IssueRepository::sync_status_from_workflow_signal(WorkMerged)` moves an issue
to Done only when every linked PR is merged **and** every PR in a
release-tracked repository has a `pull_request_releases` row. Gating is on
while `release_tracked_repositories` has a row, which the
`release_tracking` task writes at startup from this binary's own
`build-<id>/release.json` (`repository` key, else owner/repo of `run_url`;
`sha`). Startup awaits that registration before serving requests, so no
merge is judged against a stale table. With no identity the table is
cleared, so `cargo run`, `local-build.sh` releases and other deployments keep
merge-means-Done. The merge rule locks the issue row first (`FOR UPDATE`) so a
concurrent merge and release record cannot both miss completion.

When the merge rule finds every PR merged but some tracked PR unreleased, it
writes an `issue_release_holds` row. The release task completes **only held
issues**: a merge the local PR monitor withheld (`skip_issue_sync`) never
created a hold, and a `skip_issue_sync` update clears existing holds for that
PR's issues, so release tracking never bypasses the monitor's decision.
Release-gated completion never overrides Cancelled, whichever event (release
or the last merge) satisfies the gate.

Containment is checked for the PR's stored `merge_commit_sha`, which the PR
monitor reports from GitHub; it is not re-resolved through the pulls API
unless missing (quota). A release row is written only if that stored sha is
still the one verified.

Scope: this gates the **issue** status (and the remote archive that Done
triggers). The local PR monitor's own archive-on-merge (VAS-892 PR-merge
intent) is a separate rule and still archives a workspace when its PR merges.

Accepted races (deliberately not locked further): PR unlinking takes no
issue lock, because every lock order conflicts with either the PR-update path
or issue deletion and a deadlock 500s a user request. An unlink committing
while a release re-check is mid-decision can therefore still see the issue go
Done. Unlinking a PR that blocked completion does not re-run the merge rule
(as before this change); the next PR event or a manual move completes it.

Known limitation (pre-existing, not introduced here): `skip_issue_sync` is
not persisted per PR. A later non-skipped update for a *different* linked PR
re-runs the merge rule; before release gating that completed the issue at
once, now it creates a hold that the next live release completes.

After `VK_RELEASE_SETTLE_SECS` (default 600, longer than the homelab health
gate, so a rolled-back release never marks anything) the task polls every
`VK_RELEASE_POLL_SECS` (default 300). For each merged, unreleased PR of the
repository (matched with the same URL parser as the gate) it runs GitHub
`compare/{merge}...{release}` (`ahead`/`identical` = contained), inserts the
release row and re-runs the merge rule for the PR's held issues in one
transaction, then sweeps every held issue (covers a PR linked concurrently
with its release being recorded). The migration backfills every
already-merged PR as released. Startup registration retries briefly and then
fails startup rather than serving with stale tracking state.

Env: `VK_RELEASE_TRACKING` (`off` disables), `VK_RELEASE_MANIFEST`,
`VK_RELEASE_REPOSITORY`, `VK_RELEASE_SHA`, `VK_RELEASE_SETTLE_SECS`,
`VK_RELEASE_POLL_SECS`, `VK_RELEASE_GITHUB_TOKEN` (optional; the fork is
public), `VK_RELEASE_GITHUB_API_BASE`.

DB tests in `db/releases.rs` apply the real migrations themselves
(`migrations = false` + `apply_schema`), because the Electric migration's
cluster-wide role and database grant collide across `#[sqlx::test]`
databases.

## Database

- **Migrations**: SQLx-managed in `migrations/`, run at startup. Add new migrations with timestamp prefix.
- **Offline mode**: Use `pnpm run remote:prepare-db` to generate SQLx offline data for CI builds.
- **Pool**: 10 max connections.

## Testing

```bash
cargo test --manifest-path crates/remote/Cargo.toml
```

SQLx compile-time checks require either a running Postgres or offline query data (`.sqlx/` directory). Run `pnpm run remote:prepare-db` to do this.

## Shared Types (`api-types` crate)

Types shared between the remote server and the local desktop application belong in the `api-types` crate (`crates/api-types/`), not in the remote crate itself. Both `remote` and `server` depend on `api-types`.

The crate contains:

- **Row types** — API representations of database entities (`Issue`, `Project`, `User`, `Workspace`, etc.)
- **Request types** — create/update payloads (`CreateIssueRequest`, `UpdateProjectRequest`, etc.)
- **Shared enums** — `IssuePriority`, `MemberRole`, `PullRequestStatus`, `NotificationType`, etc.

All types derive `TS` from `ts-rs` so they can be exported to TypeScript automatically. When adding a new entity that will be used by both backends, define its types in `api-types`.

## Type Generation (`generate_types.rs`)

The binary at `src/bin/generate_types.rs` generates `shared/remote-types.ts` — the single TypeScript file consumed by the remote frontend. Run it with:

```bash
pnpm run remote:generate-types        # write shared/remote-types.ts
pnpm run remote:generate-types --check # CI mode — exits non-zero if file is stale
```

The generated file contains:

1. **TypeScript interfaces** for every row and request type from `api-types` (each type's `::decl()` call in the `type_decls` vec).
2. **`ShapeDefinition<T>` constants** — one per ElectricSQL shape, sourced from `shapes::all_shapes()`.
3. **`MutationDefinition<TRow, TCreate, TUpdate>` constants** — one per CRUD entity, sourced from `routes::all_mutation_definitions()`.
4. **Type helpers** (`MutationRowType`, `MutationCreateType`, `MutationUpdateType`) for extracting types from a mutation definition.

When adding a new type to `api-types` that the remote frontend needs, add its `::decl()` call to the `type_decls` vec in `generate_types.rs` and re-run the generator.

> The local desktop app has a separate generator (`crates/server/src/bin/generate_types.rs`) that outputs `shared/types.ts`.

## Common Pitfalls

- **Empty string vs unset**: Docker Compose `${VAR:-}` produces `""`, which `std::env::var()` returns as `Ok("")`. Always check `!v.is_empty()` for optional config.
- **ElectricSQL startup order**: Remote server must start first to create the `electric_sync` role. ElectricSQL will fail to connect if it starts before the server runs migrations.
- **Billing feature gate**: All billing code must be behind `#[cfg(feature = "vk-billing")]`. The `billing` crate is stripped from Cargo.toml during self-hosted Docker builds.
- **Frontend URL vars are build-time**: `VITE_*` variables are baked into the JS bundle. Changing them requires a rebuild.
- **SPA fallback path**: The frontend is served from `/srv/static` (hardcoded). This path only exists inside the Docker container.
