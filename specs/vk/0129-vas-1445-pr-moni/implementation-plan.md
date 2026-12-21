# Implementation plan
1. crates/git/src/cli.rs: cache `ensure_available`; invalidate on ENOENT spawn; unit test.
2. crates/services/src/services/pr_discovery.rs: add `ConfigSnapshot`; thread it through
   `tracking_or_default_remote`, `github_push_remote`, `explicit_push_repo`; add `Fingerprint`,
   `git_common_dir`, `ResolutionCache`; tests.
3. crates/services/src/services/pr_monitor.rs: hold `ResolutionCache`; use in `resolve_all` and
   `historical`; call `end_pass`.
4. `cargo test -p services pr_`, `cargo test -p git`, `pnpm run format`, clippy.
