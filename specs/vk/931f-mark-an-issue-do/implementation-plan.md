# Implementation plan — vk/931f-mark-an-issue-do

1. **Migration** `crates/remote/migrations/20261213000000_release_gated_done.sql`:
   create `release_tracked_repositories` and `pull_request_releases`. Backfill a
   release row for every merged PR at `merged_at` (or `updated_at`), sha `backfill`.
2. **DB module** `crates/remote/src/db/releases.rs`:
   - `ReleaseRepository::upsert_tracked(conn, repo, sha)`, `mark_live(conn, repo)`,
     `clear_tracked(conn)`, `list_tracked(conn) -> Vec<String>`
   - `list_unreleased_merged(conn, repo) -> Vec<PendingPr{id,url,number,merge_commit_sha}>`
     (PR URL host/owner/repo filtered in Rust, because the URL is the only repo key)
   - `mark_released(conn, pr_id, sha) -> bool`, `released_ids(conn, &[Uuid]) -> HashSet<Uuid>`
   - `issue_ids_for_pr(conn, pr_id)` from `pull_request_issues`.
3. **Pure helpers** `crates/remote/src/release_tracking/identity.rs`:
   - `github_repo_from_url(url) -> Option<String>` (lowercase `owner/repo`, from
     either a PR URL or a `run_url`).
   - `ReleaseIdentity::resolve(env, manifest_json)`, giving precedence to env
     overrides, then manifest `repository`, then `run_url`. The sha must be 40 hex.
   - Unit tests.
4. **Gate** in `IssueRepository::sync_status_from_workflow_signal`: after the
   all-merged check, load the tracked repos. If any PR's repo is tracked and has
   no release row → `return Ok(())`. Add a doc comment.
5. **Reconciler** `crates/remote/src/release_tracking/mod.rs`:
   `spawn_release_tracking_task(pool, http_client)`. It resolves the identity
   from env + own manifest, uses settle and poll intervals from env, runs a
   GitHub compare check (optional token), and inserts release rows. Each issue
   that is now fully released gets `sync_status_from_pull_request(.., Merged)`
   in its own transaction (Electric picks up the changes through replication;
   no client txid is waiting).
6. Wire into `app.rs` beside `spawn_jira_sync_task`. Register `pub mod` in
   `lib.rs` and `db/mod.rs`.
7. **Release metadata**: `scripts/release/package.sh` adds
   `repository: env.GITHUB_REPOSITORY`. Check the workflow passes it (GITHUB_*
   is always set in Actions).
8. **SQLx offline**: run `pnpm run remote:prepare-db` if a Postgres instance is
   available. Otherwise use runtime `sqlx::query` / `query_as` (no macros) for
   the new queries, so no offline cache is needed.
9. **Tests**: unit tests for identity/URL parsing and the compare status mapping.
   DB gate tests follow the existing `lifecycle_tests` pattern if Postgres is
   available in the environment (check `DATABASE_URL`).
10. **Docs**: `docs/` issue-management page note, plus env var docs in
    `crates/remote/AGENTS.md`. Run format, `cargo check` remote, clippy, tests.
