# Feature Specification: PR monitor stays within the GitHub rate limit

**Feature dir**: `specs/vk/f5f3-vas-1351-pr-moni/`

**Created**: 2026-12-14

**Status**: Draft

**Input**: VAS-1351 — the PR monitor polls every open PR serially every 60s and exhausts the user's GitHub API rate limit.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Active work is still noticed within a minute or two (Priority: P1)

A developer merges a PR from a workspace they are working in. Vibe Kanban records the merge, holds/archives the workspace and updates the linked issue as it does today.

**Why this priority**: Promptness for active work is the one thing that must not regress while usage is cut.

**Independent Test**: With an active workspace and a PR that flips to merged, the merge is recorded on the next 60s pass.

**Acceptance Scenarios**:

1. **Given** a workspace with a running or recent (<= 48h) execution and an open PR, **When** the PR is merged on GitHub, **Then** the merge (time and commit) is recorded within about two minutes.
2. **Given** several active PRs, **When** the monitor checks them, **Then** they are looked up together, not one request each.

---

### User Story 2 - The user's GitHub allowance is never exhausted (Priority: P1)

The operator's GitHub budget is shared by the monitor, user-facing PR actions and agents' `gh` use. The monitor must leave headroom.

**Why this priority**: Throttling currently causes user-facing errors (7 in 4h) and ~1,100 log errors.

**Independent Test**: Feed the monitor a response reporting low remaining budget, and a "rate limit exceeded" error; observe it stop.

**Acceptance Scenarios**:

1. **Given** remaining budget below 20% of the limit, **When** a pass would start, **Then** the monitor makes no GitHub calls until the reset time.
2. **Given** a "rate limit exceeded" error mid-pass, **When** it is received, **Then** the rest of the pass is abandoned and nothing is retried until the limit resets.
3. **Given** normal operation with 125 open PRs, **Then** GitHub API usage from monitoring is at least 90% lower than today's ~7,500 calls/hour.

---

### User Story 3 - Quiet PRs are checked less often (Priority: P2)

PRs of idle or archived workspaces rarely change, so they are checked rarely, but are never forgotten.

**Why this priority**: Most open PRs (71 of 125) are over 14 days old; 13 belong to archived workspaces.

**Independent Test**: Tier selection returns different due times by activity.

**Acceptance Scenarios**:

1. **Given** a workspace idle for more than 14 days, **Then** its PR is checked about hourly.
2. **Given** an archived workspace, **Then** its PR is checked at most a few times a day (not never: a PR may still be merged by a human and drive issue status).
3. **Given** a workspace active in the last 48h, **Then** its PR is checked every minute.

---

### User Story 4 - A rejected token is reported once, not every pass (Priority: P2)

When an owner's token is rejected or lacks access (e.g. `davidvasandani/teemay`), the monitor stops asking until something changes.

**Why this priority**: 182 errors/4h from one repo that can never succeed.

**Independent Test**: Record a permanent auth failure, then confirm later passes skip that owner until the token is updated or the backoff expires.

**Acceptance Scenarios**:

1. **Given** an owner whose token is rejected, **When** the failure first occurs, **Then** it is logged once and later passes skip that owner's PRs silently.
2. **Given** that owner's org token is updated in Settings, **Then** the next pass checks it again.
3. **Given** no change, **When** the long backoff elapses, **Then** it is tried again.

---

### User Story 5 - External-PR discovery obeys the same limits (Priority: P3)

Discovery of PRs opened outside the app spends the same allowance and follows the same tiering, budget floor and negative cache.

**Acceptance Scenarios**:

1. **Given** the budget is under its floor or a rate limit was hit, **Then** discovery makes no GitHub calls.
2. **Given** an idle workspace, **Then** it is looked up less often than an active one; a workspace with a held merge is still retried every tick (budget permitting).

### Edge Cases

- First pass after restart: all PRs are due once; they are still batched and budget-checked.
- A PR deleted or in an inaccessible repository: reported for that PR only; other PRs in the same batch are still processed.
- A batch mixes owners with different tokens: each owner is looked up with its own credential.
- Non-GitHub (Azure DevOps) PRs keep today's per-PR behaviour.
- Rate-limit reset time unknown: back off a fixed default.
- A PR whose status check fails transiently stays `open` and is retried next due time.
- Budget information unavailable (first call): proceed, then learn from the response.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The monitor MUST decide how often to check each open PR from its workspace's activity: running or active within 48h every minute; moderately quiet less often; idle (>14 days, matching the workspace summary's idle rule) about hourly; archived a few times a day at most.
- **FR-002**: PRs due in a pass MUST be looked up in batches (one request per credential/owner for up to ~50 PRs), with each result mapped back to the right PR URL.
- **FR-003**: Merged and closed outcomes MUST produce exactly the same recorded merge time, merge commit and status as today.
- **FR-004**: The monitor MUST read remaining budget from each response and make no calls while remaining is below a floor (20%) until the reset time.
- **FR-005**: On a rate-limit-exceeded response, the monitor MUST stop the whole pass and not retry until reset; it MUST NOT retry such errors per PR.
- **FR-006**: Permanent auth failures (rejected token, no access) MUST be cached per owner/repo, skipped until the owner's token changes or a long backoff expires, and logged once.
- **FR-007**: Discovery MUST apply the same tiering, budget guard, rate-limit stop and negative cache.
- **FR-008**: The monitor MUST log, per pass, how many PRs were due, skipped and requested, and the remaining budget, so reductions can be confirmed from the journal.
- **FR-009**: The archived-PR cadence decision MUST be documented.
- **FR-010**: Behaviour for non-GitHub providers MUST be unchanged.

### Key Entities

- **Poll tier**: Active, Recent, Idle, Archived, with a check interval each.
- **Rate budget**: last observed remaining/limit/reset per credential, and a backoff-until time.
- **Auth negative-cache entry**: owner/repo, credential fingerprint, time recorded, expiry.

## Success Criteria *(mandatory)*

- **SC-001**: GitHub calls from PR monitoring drop at least 90% versus ~7,500/hour at 125 open PRs.
- **SC-002**: Rate-limit lines in the `vibe-kanban-dev` journal stay at about zero over several hours.
- **SC-003**: `gh` spawns from the coordinator drop at least 90%.
- **SC-004**: A merge on an active workspace is detected within about 1–2 minutes.
- **SC-005**: The rejected-token repo produces one log line, not one per pass.
- **SC-006**: Unit tests cover tier selection, batching/mapping, rate-limit floor and backoff, and the auth negative cache.

## Assumptions

- Concrete intervals, floor and expiry values are fixed in `clarifications.md`.
- The user-facing PR routes are unchanged; they benefit from the headroom.
- Webhooks are a separate follow-up and out of scope.
- Hosting/deployment config (homelab repo) is not touched.
