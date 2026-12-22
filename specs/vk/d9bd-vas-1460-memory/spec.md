# Feature Specification: Memory-aware placement for heavy workspaces

**Feature dir**: `specs/vk/d9bd-vas-1460-memory/`

**Created**: 2026-12-22

**Status**: Draft

**Input**: User description: "Memory-aware cluster placement for heavy
workspaces (VAS-1460): per-repo resource class, workers report total memory
and labels, scheduler eligibility/score uses memory headroom, never refuses,
records placement reason, UI shows class and reason."

## User Scenarios & Testing *(mandatory)*

### User Story 1: Heavy workspaces do not pile onto small workers (Priority: P1)

An operator marks a repository as heavy, for example a large Rust repository
that needs about 10 GiB at peak. When workspaces for it are created, the
cluster places them on a worker that has enough memory for one more heavy
workspace. It prefers large-memory workers even when a small one is idle.

**Why this priority:** This is the incident. Two heavy builds on one 15 GiB
node exhaust memory and can hard-reset it.

**Independent Test:** Use a 63 GiB busier worker and a 15 GiB idle worker, and
create two heavy workspaces one after the other. Neither lands on the 15 GiB
node if that would put two heavy workspaces there.

**Acceptance Scenarios:**

1. **Given** think1 (63 GiB, busier) and think5 (15 GiB, idle), **When** a
   heavy workspace is created, **Then** it goes to think1.
2. **Given** think5 already has an active heavy workspace, **When** another
   heavy workspace is created, **Then** it does not go to think5.
3. **Given** only normal workspaces, **When** they are created, **Then**
   placement balances by load and running-execution count exactly as before.

---

### User Story 2: Placement never fails because of memory (Priority: P1)

When no worker has room for another heavy workspace, creation still
succeeds. The workspace goes to the worker with the most memory headroom, and
the placement says so.

**Why this priority:** Placement is sticky, and failing creation is worse
than running on a constrained node.

**Independent Test:** Use workers that are all too small for the declared
peak. Creation succeeds on the largest one, with an explanatory reason.

**Acceptance Scenarios:**

1. **Given** no worker fits the heavy budget, **When** a heavy workspace is
   created, **Then** it is placed on the worker with the most headroom, and
   the reason says no worker had heavy headroom.
2. **Given** a worker does not report its total memory (an older worker),
   **When** heavy placement is evaluated, **Then** that worker is treated as
   unknown: the admission check is skipped, and it is not treated as having
   zero memory.
3. **Given** the user picked a specific worker, **When** the workspace is
   placed, **Then** the manual choice wins regardless of memory.

---

### User Story 3: Operators declare a repository's resource class (Priority: P2)

An operator sets a repository's class to normal (the default) or heavy, with
an optional expected peak memory. They can do this from repository settings
in the UI, through the MCP tools, or through the REST API.

**Why this priority:** The scheduler cannot know a workspace's needs before
the build starts. Declared demand is what it needs.

**Independent Test:**

1. Mark a repository heavy with a peak of 12 GiB.
2. Reload settings and fetch the repo through MCP.
3. Check that both show heavy and 12 GiB.

**Acceptance Scenarios:**

1. **Given** a repo, **When** it is marked heavy without a peak, **Then** the
   default peak of 10 GiB applies.
2. **Given** a workspace with several repos, **When** it is placed, **Then**
   its class is the maximum over its repos, and its peak is the largest heavy
   peak.

---

### User Story 4: A surprising placement explains itself (Priority: P2)

A user looking at a workspace's server affinity sees its resource class and
why it was placed where it is.

**Independent Test:** Open a heavy workspace's affinity panel. It shows
"Heavy (10 GiB)" and the placement reason text.

**Acceptance Scenarios:**

1. **Given** an automatically placed heavy workspace, **When** the placement
   info is viewed, **Then** the class, the peak, and the reason are shown
   verbatim.

---

### User Story 5: Worker labels reach the coordinator (Priority: P3)

Labels configured on a worker through its environment, such as
`VK_WORKER_LABEL_COMPUTE=think-cluster`, appear in the worker list.

**Acceptance Scenarios:**

1. **Given** a worker started with `VK_WORKER_LABEL_COMPUTE=think-cluster`,
   **When** it registers, **Then** `/api/worker-nodes` shows
   `labels.compute = "think-cluster"`.

### Edge Cases

- A worker reports total memory but no available memory: headroom is computed
  from the budget alone.
- A heavy workspace was placed more than 2 hours ago and has had no
  execution activity since: it no longer counts against its worker.
- An archived workspace never counts.
- Two workspaces are created at the same instant: the second one sees the
  first one's reservation.
- Automatic re-placement through affinity: the workspace being moved does not
  count against itself.
- A worker refusing admission is still ranked last, as today.
- A peak of zero or a negative peak is rejected.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001:** Workers MUST report their total physical memory with each
  registration and heartbeat. Coordinators MUST accept reports that lack
  it, and treat the value as unknown.
- **FR-002:** Workers MUST forward labels from `VK_WORKER_LABEL_<KEY>`
  environment variables. The key is lowercased.
- **FR-003:** Each repository MUST have a resource class, `normal` (the
  default) or `heavy`, and an optional expected peak memory. The class MUST
  be editable from the UI, MCP, and REST.
- **FR-004:** At creation, the system MUST derive the workspace's demand
  (the maximum over its repos). It MUST persist that demand with the
  workspace's placement.
- **FR-005:** For heavy demand, a worker fits only when
  (active heavy workspaces there + 1) × peak ≤ 70% of its total memory.
  - "Active" means placed or with execution activity within the last 2 hours.
  - Workers with unknown total memory always fit.
- **FR-006:** For heavy demand, ranking MUST include a memory term:
  - headroom after placement, from the budget and available memory;
  - memory pressure.
  This term MUST be able to prefer a busier large-memory worker over an idle
  small one.
- **FR-007:** Placement MUST NOT fail because of memory. If nothing fits, the
  system places the workspace on the worker with the most headroom, then the
  largest total memory, and records the reason.
- **FR-008:** Normal demand MUST be ranked exactly as before.
- **FR-009:** A manual worker choice MUST override memory rules.
- **FR-010:** Every automatic placement MUST record a human-readable reason
  that names the worker and the deciding resource argument.
- **FR-011:** The workspace placement view MUST show the resource class, the
  peak, and the placement reason.
- **FR-012:** Concurrent placements on one coordinator MUST be serialized
  across the count, select, and reserve steps.

### Key Entities

- **Repository resource class:** `normal` or `heavy`, plus an optional
  expected peak in bytes. It belongs to the repository.
- **Placement constraints:** the workspace's demand captured at placement.
  It has a class and a peak.
- **Resource snapshot:** the worker's reported state. It gains total memory.
- **Worker labels:** free-form key/value pairs from the worker's environment.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001:** In the acceptance tests, two consecutive heavy workspaces with
  a 63 GiB worker and a 15 GiB worker never put two heavy workspaces on the
  15 GiB worker.
- **SC-002:** Every existing scheduler test for normal placement passes
  unchanged.
- **SC-003:** Every automatically placed workspace has a non-empty placement
  reason.
- **SC-004:** After deploy, two vibe-kanban workspaces started back to back
  are not co-located on a 15 GiB worker.

## Assumptions

- The default heavy peak is 10 GiB, the heavy budget is 70% of total memory,
  and the activity window is 2 hours. These are constants and do not need
  operator configuration in this version.
- Memory weight in the score defaults to 1 point per GiB of headroom. It can
  be overridden by env, as the existing weights are.
- After deploy, an operator marks the vibe-kanban repo heavy. That is data,
  not code.
- Workers pick up total-memory and label reporting when they are next
  redeployed. Until then they are "unknown".

## Clarifications

### Session 2026-12-22

No `[NEEDS CLARIFICATION]` markers were raised. These ambiguities were
resolved from the issue text and the constitution:

1. **Does the memory term affect normal workspaces?**
   - **Answer:** No. The issue requires that normal workspaces "still balance
     by load and execution count as today" (FR-008). The memory term and
     heavy admission apply only to heavy demand.
2. **What counts as "activity in the last ~2h"?**
   - **Answer:** The workspace was placed within the window, has a running
     execution, or has an execution that started or completed within the
     window.
   - Only workspaces that meet all of these count:
     - not archived;
     - still assigned to the worker;
     - in the `reserved`, `provisioning`, or `ready` state.
3. **How do we break ties when nothing fits?**
   - **Answer:** By the largest headroom after placement (most room, or least
     overcommitted), then the largest known total memory, then the normal
     score, then the worker id.
4. **Should vibe-kanban be marked heavy by a migration?**
   - **Answer:** No. Matching on a repository name couples the schema to one
     deployment. The operator sets it through MCP, REST, or the UI after
     deploy, and that step is part of rollout.
5. **Do automatic affinity re-placements use the memory rules?**
   - **Answer:** Yes. They use the stored constraints, falling back to the
     repos, and the counts exclude the moving workspace. Manual affinity
     still overrides.
6. **Where is the class shown?**
   - **Answer:** In the workspace's server-affinity panel, next to the
     current server, together with the placement reason. The worker list
     does not change.

Open questions: none.
