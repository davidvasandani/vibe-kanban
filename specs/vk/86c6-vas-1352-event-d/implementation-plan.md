# Implementation plan (VAS-1352)

1. `workspace_fingerprint.rs` (services): `Fingerprint`, `compute(container_ref, repo_names)`, tests w/ temp git repo.
2. `workspace_diff_stats.rs`: slot meta (dirty, fingerprint, last_viewed, last_fp_check), `snapshot`, `store`,
   `touch_viewed`, `mark_dirty(_many)`, pure `decide()` + `Priority`, `DiffStatsRefresher` (priority queue, 2 workers, PSI gate,
   dedupe). Keep legacy `get_or_compute`/`get_within` + tests.
3. Wire refresher compute closure: `compute_diff_stats_outcome` + fingerprint capture before compute.
4. `/summaries`: non-blocking via `snapshot` + `request_refresh`; `stats_stale` field; regenerate TS types.
5. Event hooks: process start, exit (existing 2 sites), git route ops, archive/unarchive, target moved, diff stream write-through.
6. Frontend: `refetchInterval` fn (60s / 2s while stale, bounded).
7. Tests (see technical-spec), `cargo test -p services -p server`, clippy, `pnpm run check`, format.
8. Docs: update wiki/coordinator-nfs-load.md.
