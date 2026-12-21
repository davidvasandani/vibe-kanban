# Feature Specification: Event-driven, demand-driven workspace diff stats

**Feature dir**: `specs/vk/86c6-vas-1352-event-d/`

**Created**: 2026-12-21

**Status**: Draft

**Input**: VAS-1352 — workspace summaries re-run `git status` over NFS on a timer; make diff stats event-driven and demand-driven.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Sidebar loads fast and never waits on git (Priority: P1)

A user with the UI open sees workspace rows (status, PR, unseen turns) immediately, with diff counts shown from the last known values.

**Why this priority**: today `/summaries` p50 is 4–6s; every open tab keeps the coordinator saturated.

**Independent Test**: call the summaries handler with a compute that never finishes; it returns promptly with stats marked stale.

**Acceptance Scenarios**:
1. **Given** cached stats exist, **When** summaries are requested, **Then** they return from cache with no git work awaited.
2. **Given** no stats exist yet, **When** summaries are requested, **Then** the row returns without counts, flagged stale, and a refresh is enqueued.

### User Story 2 - Counts update soon after a change (Priority: P1)

When an agent turn ends (or VK commits/rebases/merges/resets/switches branch/archives), the sidebar counts update within ~5s while the workspace is visible; an outside edit that changes the worktree fingerprint is picked up within ~2 min.

**Independent Test**: mark a workspace dirty; next summaries poll returns stale and a refresh publishes new stats.

**Acceptance Scenarios**:
1. **Given** a visible workspace, **When** an execution process exits, **Then** stats are marked dirty and recomputed promptly.
2. **Given** the target branch ref moved, **When** it is detected, **Then** every workspace with that target is marked dirty.
3. **Given** a visible running workspace, **When** it keeps running, **Then** it recomputes at most once per 30s and only if the fingerprint changed.

### User Story 3 - Idle workspaces cost almost nothing (Priority: P1)

With a tab open and nothing changing, coordinator `git status` spawns over 10 minutes drop below 5% of today's (~670).

**Independent Test**: unchanged fingerprint → no recompute; non-visible clean workspaces are fingerprint-checked hourly and fully recomputed at most every 6h.

### User Story 4 - Bounded, prioritized refresh (Priority: P2)

All refreshes go through one queue: visible+running, visible+dirty, dirty, safety-TTL; max 2 concurrent; lower priorities defer under IO pressure.

## Requirements *(mandatory)*

- **FR-001**: Per-workspace state records stats, computed time, dirty flag, fingerprint, last-viewed time.
- **FR-002**: Dirty is set on execution process start/exit (any run reason), VK git operations, archive/restore, target-ref move; invalidation wins races with in-flight computes.
- **FR-003**: Opening a workspace diff stream writes its stats into the cache.
- **FR-004**: Fingerprint = mtime+size of worktree gitdir `index` and `HEAD`, branch ref (loose or packed-refs), worktree root dir.
- **FR-005**: Recompute policy: dirty+visible (viewed ≤2 min) now; running+visible ≤30s and only on fingerprint change; dirty non-visible background lowest priority; visible fingerprint check ~2 min, others hourly; safety TTL 6h for non-archived workspaces active ≤14 days; none for older.
- **FR-006**: `/summaries` never awaits git; returns cached stats plus a `stats_stale` flag and enqueues refreshes.
- **FR-007**: One refresh queue, single-flight per workspace, ≤2 concurrent; work below visible+dirty deferred while IO PSI some avg10 > 20%.
- **FR-008**: Web UI poll becomes a 60s fallback, and a short poll while stats are stale (stand-in for websocket push).
- **FR-009**: `get_worktree_status` direct callers (archive cleanliness, executor env checks) are unchanged.
- **FR-010**: Known limitation documented: in-place edits to tracked files outside VK that touch neither index nor root dir are picked up at safety TTL or on open.

### Out of scope for this change
- **FR-011 (deferred)**: worker computes stats after a turn and ships them with the completion event — requires a worker protocol change.
- **FR-012 (deferred)**: websocket push of summaries.
- **FR-013 (deferred)**: `core.untrackedCache` adoption — needs measurement on the shared repos on think2 first.

## Success Criteria
- Coordinator `git status` spawns over 10 min with one visible tab < 5% of ~670 (eBPF trace, post-deploy).
- `/summaries` p50 < 300 ms (Caddy log, post-deploy).
- Sidebar counts update ≤ ~5s after a turn ends and ≤ ~2 min after a fingerprint-changing outside edit.
- Tests: event invalidation (exit, git op, target move); unchanged fingerprint not recomputed; visible running ≤ once/30s; request path never awaits git.

## Open Questions
None remaining. Resolved in `clarifications.md` (short poll in place of websocket push; archived scope counts as visible only when its list is requested).
