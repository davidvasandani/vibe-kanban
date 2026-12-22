# VAS-1445 — PR monitor git process churn: technical spec

## Problem
Each discovery tick `resolve_all()` + `historical()` call `pr_discovery::resolve_target()` for every
eligible/historical repo. Each call spawns ~7-10 git processes (`remote -v`, `config --get-regexp`,
7 single-key `config --get*`, `show-ref`), and every `GitCli` call first spawns `git --version`.
Measured ~2,900 spawns/min on the coordinator with the UI closed.

## Design
1. `GitCli::ensure_available` probes `git --version` once per process (Mutex<bool>, success cached;
   cleared if a later spawn fails with `NotFound`, so a removed/relocated git is re-probed).
2. `ConfigSnapshot` in `pr_discovery.rs`: one `git config --list -z`, parsed to a map; replaces
   `git_config`/`config_values` calls (`branch.B.remote`, `.pushRemote`, `remote.pushDefault`,
   `remote.X.pushurl`, `remote.X.url`). Cold path drops from ~7 config spawns/branch to 1.
3. `ResolutionCache` keyed `(repo_path, target_branch, workspace_branch)` storing `Resolution` +
   `Fingerprint`. Fingerprint (stats only, no process): size+mtime of `<common-dir>/config`,
   `config.worktree`, `packed-refs`, user-level git configs (`~/.gitconfig`, XDG), plus existence of
   loose `refs/heads/<target>` and `refs/remotes/<target>`. Mismatch => re-resolve. `Indeterminate`
   is never cached (may be transient). Unknown common dir => not cached.
   Entries not used in a full pass (`resolve_all` + `historical`) are dropped (`end_pass`), which covers
   workspace creation/deletion.
4. `PrMonitorService` owns one cache; `resolve_all` and `historical` use it.
5. "Resolve only what's due" is satisfied by the cache: ownership checks need every repo's
   resolution, and a cache hit costs a few `stat`s, so no separate due-filter is added.

## Tests
- second resolve with unchanged config computes nothing (counter), no new git work;
- editing `branch.feat.pushRemote` re-resolves and changes result;
- target ref appearing/disappearing re-resolves; end_pass evicts unused;
- `ConfigSnapshot` parse semantics (last value wins, multi-values, empty);
- `ensure_available` probes once.
- existing pr_discovery / pr_monitor tests unchanged and green.

## Acceptance
Idle 5-minute trace < 100 coordinator spawns; PR attach behaviour unchanged.
