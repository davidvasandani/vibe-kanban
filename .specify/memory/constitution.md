<!--
SpecKit project constitution (vibe-kanban).
The Specify / Plan / Analyze stages read this file and check work against it.
-->

# Project Constitution — vibe-kanban

## Core Principles

### I. Clarity over cleverness
Code and specs are written to be read. Prefer the obvious solution; match the
comment density, naming, and idiom of the surrounding code. Justify any
non-obvious choice in the spec or plan.

### II. Test the contract
Every feature defines how we will know it works (acceptance criteria) before it
is implemented. Rust logic gets `#[cfg(test)]` unit tests; UI/section changes
get a rendered-DOM component test where one already exists for that surface. No
feature is "done" without a checkable validation.

### III. Small, reversible steps
Ship the smallest change that delivers value. Prefer reusing an existing
component and an existing data source over adding new plumbing. When behaviour
already exists for one case, generalise it rather than duplicating it. Avoid
speculative generality.

### IV. Shared-component boundaries are law
The frontend has two shared tiers: `packages/ui` (`@vibe/ui`) owns primitive
presentational components (Button, Dialog, Badge, etc.) and their own internal
layout; `packages/web-core` owns shared feature containers and data-fetching
logic used by both local-web and remote-web. Containers in `web-core` supply
data to `packages/ui` primitives; they do not reimplement presentation.
A change to either shared package affects both `local-web` and `remote-web` —
treat both frontends as the blast radius. Styling guidance lives in
`packages/local-web/AGENTS.md`.

### V. Remote mutations are transactional and txid-covered
On the `crates/remote` server the read path is ElectricSQL shapes; the write
path is REST handlers. Every mutation runs its DB work inside one Postgres
transaction and returns the `txid` the client waits on before dropping optimistic
state. Any side effect triggered by a mutation (e.g. archiving workspaces when an
issue's status changes) MUST run on the same transaction connection as the
triggering write, so it commits atomically and is covered by that one `txid`.
Per-project `project_statuses` are user-customisable and carry no terminal flag;
existing code identifies terminal statuses ("Done", "Cancelled") by
case-insensitive name — follow that established convention rather than inventing a
new category concept.

### VI. Don't rebuild what shipped
Extend existing machinery instead of forking it. Before adding a code path,
search for one that already does the job (git history, the knowledge base, the
crate's `AGENTS.md`) and build on it.

### VII. Workspace breadcrumbs preserve issue identity
Any workspace breadcrumb that represents or links through an issue MUST display
the issue ID. The ID is the stable cross-view reference for task identity, so it
must remain visible even when the workspace title, issue title, or responsive
layout is shortened.

### VIII. Managed tools are pinned, verified, and user-owned
Managed CLI catalog entries are a supply-chain boundary. Each tool must have a
stable wire identifier, deterministic install location, pinned version, official
source link, platform-specific artifact mapping, exact SHA-256 verification, and
clear unsupported-host behavior. Installs and updates must use the existing
staged atomic workflow so failed downloads, checksum mismatches, or extraction
errors never leave partial executables on an agent's PATH. Tool credentials and
configuration remain user/host managed unless a spec explicitly and safely
defines otherwise.

### IX. External agent protocols are defensive contracts
Coding-agent integrations use the vendor's documented noninteractive protocol,
preserve stable serialized executor identifiers, and parse structured output
without assuming the event schema is closed. Unknown events must degrade safely;
session identity, cancellation, failures, and credential redaction must remain
correct. Extend the shared executor, log-normalization, profile, and MCP
abstractions before introducing agent-specific parallel machinery.

The agent's output stream carries only what the agent wrote. Vibe Kanban's own
control and transport metadata — worker lifecycle phases, stream or dispatch
errors — travels in its own typed channel and is consumed by the code that owns
it. It is never re-injected as agent stdout, where the vendor parser would
misclassify it as an unknown agent event. Metadata that a user needs to see is
rendered as a Vibe Kanban diagnostic naming what happened; bookkeeping that
carries no user-facing fact is not rendered at all.

Normalized-log compaction must preserve protocol lifecycle identity and patch
ordering. Repeated events may share a visible entry only when semantic equality,
adjacency, and completion state are proven; failures stay visible, stale event
updates cannot overwrite newer occurrences, and compact indicators remain
bounded under arbitrarily long streams.

Controls we impose on a vendor CLI are held to the same standard as data we
receive from it. A deny rule, permission matcher, or configuration key that
disables a vendor capability MUST be built from an identifier verified against
the **pinned artifact that actually executes** — not vendor documentation, not a
shipped type-definition or schema file, and not recollection. Type declarations
and schema titles are not wire identifiers. The verification source and the
version it was read from are recorded next to the rule, because a dependency bump
can rename the identifier and silently reopen the gap.

A control must fail loud, not inert. Where the vendor silently ignores unknown
keys or unmatched names, the spelling is pinned by a test, and the control is
treated as unproven until a live run shows it took effect. Where the enforcement
point is a parameter rather than a tool name, the rule is placed at the parameter
— a tool-granular rule that leaves the real path open is a control that looks
complete and is not. A denial that removes a capability names the supported
replacement, so the agent redirects instead of stalling.

A control removes an *effect*, not a name. Where a capability is denied because
it can hang a turn, the property being enforced is **boundedness**, and the
agent will reach for the next mechanism that produces the same effect — a denied
watch tool becomes a foreground `until`/`while` loop, which no tool-name or
parameter rule matches. Enumerate the reachable paths to the effect and bound or
deny each one; a rule that removes the ergonomic path and leaves an equivalent
unbounded path open has displaced the incident, not fixed it, and the next
occurrence looks unrelated to the control that shipped.

Waiting inside a turn is therefore bounded by construction. A wait that cannot
state its own deadline is denied and redirected to the VK-owned mechanism that
carries one, whose stop rules are mandatory rather than advisory. Bounds are
enforced where VK can still observe them — inside the command VK compiles, or at
the admission point VK controls — never left to the vendor's own timeout, which
VK neither sets nor can prove fired.

Where no identifier can be verified, shipping no rule is the correct outcome. The
absence is recorded as a decision with its evidence, so a later reader does not
mistake it for an oversight and does not "fix" it with a guess.

### X. Dialogs hold provisional state; containers hold confirmed state
Settings dialogs and edit modals own a private snapshot of the data they mutate.
On open, the dialog is seeded from the current saved state (or blank for "add").
The dialog may freely mutate its own local copy. Only an explicit submit action
writes the complete, validated result back to the persistent draft or store.
Close and cancel must discard all modal-local changes without touching the outer
state. Inline mutations of shared draft state from inside an open form are
disallowed. This applies to MCP server definitions, agent assignments, and any
other compound form that edits a named object inside a larger collection.

### XI. Diagnostics are evidence, not decoration
Tool, executor, integration, and MCP diagnostics are user-facing evidence for
debugging. UIs that surface diagnostics MUST preserve the exact backend-provided
text for display, copy, and issue/task seeding, including line breaks and long
unbroken content, while treating that text as inert and untrusted. Diagnostic
actions may add surrounding context, but they must not truncate, reinterpret,
auto-remediate, or silently discard the original diagnostic.

### XII. Asynchronous handoffs have one authoritative owner
State handed from a request to an asynchronous lifecycle consumer (queued work,
follow-up execution, cleanup, or similar) MUST have an explicit claim boundary.
The producer and consumer must coordinate against authoritative backend state so
a stale client observation cannot strand work, and concurrent paths cannot both
perform it. Avoid holding coordination locks across awaited external or process
operations; claim under synchronization, then perform the work after releasing
it. Regression tests cover both orderings at the handoff boundary.

### XIII. Vendor config files are edited, never owned
When a feature manages entries in a config file that belongs to an external
tool in the user's home directory (e.g. AWS SSO profiles in `~/.aws/config`),
Vibe Kanban is a guest editor, not the file's owner. Writes touch only the
managed sections and preserve everything else byte-for-byte (unknown sections,
keys, comments, ordering); writes are atomic (temp file + rename) with
restrictive permissions on create; a file the editor cannot parse is never
rewritten. Only non-secret configuration is written — credentials and tokens
are acquired by launching the vendor CLI's own login flow in a signed,
machine-scoped PTY (the established managed-CLI login boundary) and live only
in the vendor's storage. Every field is validated server-side before any
write; the browser never supplies command strings or raw file content, and
command exit is never equated with verified authentication.

### XIV. Repository verification is worktree-safe
Repository-mandated verification commands must behave predictably in a fresh
development worktree. Required tool dependencies are either bootstrapped through
the repository's locked dependency graph or checked before any multi-stage
verification begins, with an actionable setup command on failure. Verification
must never silently skip a language or package after reporting overall success.

### XV. Destructive operations fail safe and are loud
Any code path that can delete, reset, or overwrite a user's working tree treats
uncommitted work as irreplaceable. Such a path MUST: establish that the target
holds no unsaved work before acting; **retain** rather than destroy when that
cannot be determined (an error is never evidence of emptiness); and log the
target, the reason it was selected, and the action taken at `info!` or above
*before* acting — a destructive step logged only at `debug!` is invisible in
production and does not satisfy this. Where destruction is genuinely required,
move the data aside (e.g. a `.recovered-<epoch>` sibling) or snapshot it to a
commit rather than deleting it outright.

Work-preservation must not be conditional on an unrelated step succeeding.
Preservation and teardown are independent concerns: a failure to stop a process,
to reach a repository, or to clean up metadata must never skip the preservation
of that unit's uncommitted work. Fail-safe direction must be consistent across
sibling cleanup paths; two routines that decide the same question must not
disagree about which way to err.

### XVI. Bundled third-party entries install what they advertise
Anything the product suggests launching on a user's machine — preconfigured MCP
catalog entries included — names an **immutable, version-addressed artifact**
(a released version, tag, or digest; never `@latest`, a branch, or a mutable
tag), and that artifact must come from the same repository the catalog metadata
links to. Source URL and executable source are one claim, not two.

Integrity must be enforced before any code from an artifact outside the trusted
delivery mechanism executes. A digest that is checked only later by scheduled
CI is a detection control, not install-time verification. If prevention cannot
be shipped because it depends on unavailable external ownership or credentials,
the exception must be explicit: document the residual threat, controls,
notification path, and concrete condition that reopens the decision. Dependency
updates move the source pin, integrity record, tests, and documentation in the
same reviewed change and fail closed rather than substituting another build.

When a bundled entry points to an operator-hosted shared service instead of
launching locally, the deployment remains responsible for that same immutable
source and integrity contract. The catalog contains only the network endpoint
and non-secret headers; upstream credentials stay at the supervised service and
must never be copied into an agent's native configuration.

### XVII. Live capability state is confirmed and atomic
Configuration on disk is not evidence that a running external agent adopted a
change. Any feature that reports a live tool, connector, or protocol capability
as refreshed MUST receive confirmation from the process that owns that live
capability set. Unsupported in-process reload paths are reported truthfully
rather than simulated with an independent probe. A product operation may instead
offer an explicitly named agent restart: it must preserve the logical session,
use the normal continuation path, and report success only after a fresh process
has started from the new configuration. It must never label a restart as a live
refresh.

Capability replacement is generation-based: readers observe one complete old or
new inventory, never a partially rebuilt set. Refresh coordinates with in-flight
calls, preserves last known-good capability state on partial failure, and
identifies failures by stable configured identifier. Configuration comparisons,
logs, diagnostics, and API results never expose environment values, tokens,
authorization material, authenticated URLs, or secret-bearing command arguments.

Discovery is bounded per server and generation. Repeated transient connection
events do not extend the deadline indefinitely; every configured server reaches
either a usable state or a named terminal failure. Transport connectivity and
the live executor registry are separate facts: user-facing status treats the
registry as authoritative, reports registered tool counts including zero, and
never presents a settings probe or transport handshake as proof that tools are
callable in the active session.

If a restart is requested while a turn is running, the product must obtain an
explicit user confirmation before queueing the handoff. The current turn is not
interrupted unless the dialog says so. Exactly one lifecycle consumer owns the
queued continuation.

### XVIII. Distributed execution is affinity-bound and evidence-backed
Workspace process ownership MUST be explicit, persisted, and stable. A
coordinator may dispatch work only to the worker assigned to that workspace,
and the worker must authorize the execution ID and canonical workspace path
against that assignment. Retries are idempotent and cannot create a second
process for one execution.

Remote liveness and terminal state require worker evidence. A timeout,
disconnect, missing handle, or expired lease is not proof that a process
completed or was killed; expose interruption or indeterminacy and preserve the
workspace until reconciliation establishes safety. Ordered event streams carry
monotonic cursors and make replay gaps visible. A producer whose latest
sequence is behind the consumer's cursor has lost the stream the cursor came
from: that regression is a discontinuity like a gap, and MUST be resolved from
matching terminal evidence or classified indeterminate, never polled as "no new
events". Shared Git worktree
administration remains single-owner and serialized even when ordinary commands
run on several nodes.

### XIX. Observability is a read-only surface
Metrics, telemetry, and diagnostic sampling exist to be *looked at*. They are
never evidence.

No observability path may write scheduling, liveness, lease, eligibility, or
lifecycle state, and no lifecycle decision may read from one. A node that fails
to report metrics is not offline; a node that reports them is not healthy. The
existing evidence channel remains the only authority on both questions.

Absence is typed, never fabricated. Unreachable, unsupported, not-implemented,
and stale are distinct statuses carrying their reason, and each renders as
itself. A zero that means "no reading" is prohibited — a failed read is not a
measurement, and a UI that shows `0%` for a dead host is a defect.

Live streams are bounded and self-correcting. Retention is a fixed-size window
whose memory does not grow with uptime, and no emitted payload may grow with
elapsed time. A patch stream is an optimisation over a periodic full snapshot,
never a replacement for one: a dropped message, a replay gap, or a change in the
member set forces a resnapshot rather than interpolation. Every streamed
collection is keyed by stable identity — never by array position — so that
membership changing mid-stream cannot make a `replace` land on the wrong row.

### XX. User-visible time preserves event provenance
User-visible timestamps come from the authoritative record of when an event
occurred, never from when a client rendered, received, replayed, or grouped it.
When a derived UI row represents a persisted parent event, it inherits that
parent's timestamp. Missing or malformed time remains visibly absent rather than
being replaced with the current clock. Formatting may follow the user's locale,
but storage values, ordering, stable row identity, and replay semantics remain
unchanged. Compact time labels expose an accessible full date and time whenever
the abbreviated display is ambiguous.

Sampling tasks terminate. A background sampler holds only a weak reference to
its owner, re-checks each tick that a consumer still exists, exits when none
does, and never holds a lock across an await.

An explicit operator action may turn displayed evidence into a durable
remediation issue, but sampling itself remains side-effect free. The action
MUST preserve the concrete observation and timestamp, use an explicit project
context, and resolve-or-create transactionally against a stable incident
identity so retries and concurrent clicks cannot create duplicate open issues.
Closing the prior issue may permit a later observation to create a new one.
Alerts derived from metrics are presentation state only: they never become
scheduler, lease, liveness, or lifecycle authority.

Host introspection is secret-hostile by default. Process environments are never
read. Anything derived from a process command line is redacted at the point of
collection — before it is stored, transmitted, or logged — so that an
unredacted value never exists outside the sampler. Redaction errs toward
removing too much: an over-redacted command is cosmetic, an under-redacted one
is a disclosure.

### XX. Cross-node paths are node-identical and structurally verified
Any absolute path written into shared storage that another node must later
resolve MUST resolve to the same object on every node, and that property MUST be
asserted by the code that records it — never left to an operator convention, a
documentation note, or a naming coincidence.

Three rules follow. **Verify structure, not spelling:** assert that a resolved
target lies within the shared root, never that its text lacks a known-bad prefix.
**A same-named local directory is not the target:** existence proves nothing, and
a resolver that accepts a local path merely because it exists is a defect, not a
fallback — the shared-mount rule applied to every recorded path. **Both ends of a
two-sided pointer are repaired and re-probed together;** a zero exit from a repair
command is not verification, and an object a path claims to reference is proven
present, never assumed.

Enforcement is level-triggered. A check that runs only where the path is first
written is an edge trigger and will stall silently; the same assertion runs at
startup, at placement, and before use, enumerating every violation in one pass
with an actionable remedy rather than aborting on the first. A one-off migration
with no recurring check is a comment, not a control.

Where a shared namespace is consolidated, its blast radius is re-derived rather
than inherited: an operation that was safe while it touched one node's metadata
is not automatically safe once every node's metadata lives in one place.
Writes into such a namespace are **additive by default**: an operation that
deletes or prunes entries there needs an argument for why every other holder of
the namespace, on every node, is unaffected.

### XXI. One convention per concept, and failures say what failed
A value that already has a resolution rule in this codebase is resolved by that
rule everywhere it is consumed. Re-deriving the rule at a new call site — a
second string format, a narrower lookup, an extra normalisation — is a defect
even when it passes its own tests, because the two definitions will disagree on
exactly the inputs the original rule exists to handle. Find the existing
resolver, call it, or match its outcome exactly and say so in a comment naming
it.

Consumers must accept the full domain the producer emits. Where a producer is
user-facing (a picker, an API request body, a config field), the domain includes
its *default* value, and the default is the case most likely to reach
production — a consumer that handles every case except the default is broken for
almost every user.

A failure that a maintainer could act on must reach the operator with the fact
that identifies it. Collapsing a specific, diagnosable failure into a generic
message ("an internal error occurred") is a defect in its own right: it converts
a one-line diagnosis into an investigation, and it does so precisely when the
system is already failing. Server errors keep their status but carry a message
naming what failed and which entity it failed for. Widening an error channel is
scoped to the failure being surfaced — a blanket unwrapping of every internal
error is not the remedy, and messages remain free of secrets, tokens, and
environment values.

### XXII. Affinity migration is a single owned lifecycle transition
An executing process is never transferred between nodes. Changing affinity
while work is active means terminating the old execution with the established
stop/cancellation protocol, committing the new placement, and creating at most
one new continuation execution. The coordinator owns that full transition; a
browser or worker may request it but must not assemble it from independent
stop, placement, and follow-up mutations.

The transition is serialized per workspace and revalidates both liveness and
target eligibility at execution time. A missing worker response is not evidence
that stop succeeded, and affinity cannot change until terminal evidence meets
the existing lifecycle contract. Duplicate requests, retries, and lost HTTP
responses cannot create duplicate continuations.

Outcomes name the last durable boundary reached. If stop fails, placement is
unchanged. If placement succeeds but continuation creation fails, the workspace
remains stopped on the new affinity and the operator is told exactly that; the
system must not roll back into a node that may still own process state or claim
the migration completed. Product-owned continuation prompts are versioned in
source and preserve the user's prior session context rather than fabricating a
new task.

### XXIII. Remote execution receives authoritative configuration snapshots
Configuration that affects a remotely owned execution is resolved by the
coordinator and carried through the authenticated dispatch boundary. A worker
must not reconstruct settings from deployment defaults, query an unauthenticated
side channel, or silently continue with stale local state when the coordinator
supplied a snapshot.

Secret-bearing snapshots are minimal, bounded, included in idempotency checks,
and never logged or returned in diagnostics. Workers validate that a snapshot
belongs to the dispatched executor, apply it atomically through the existing
native-config adapter, and preserve unrelated vendor settings. Optional protocol
fields provide rolling compatibility; presence with invalid content fails closed
before the child process starts.

### XXIV. MCP definitions have one settings authority
Vibe Kanban settings own every MCP definition. Deployment configuration may
install immutable executables, expose network routes, and supply service
environment, but it must not add, remove, or rewrite native agent MCP tables at
service startup. Remote workers consume settings-owned definitions through the
authenticated execution snapshot rather than reconstructing them locally.

### XXV. Executor continuation artifacts move by manifest, never by home copy
An executor home mixes immutable continuation artifacts with mutable databases,
credentials, configuration, caches, and logs. Cross-node continuation transfer
MUST select only artifacts required for the named continuation, bind them to an
operation manifest, and verify identity, size, digest, regular-file type,
permissions, ownership, and structural containment before stopping the source
or changing affinity. Copying the complete executor home is prohibited.

Transfer completion is durable positive evidence, never path existence. Retries
reuse identical verified content and reject conflicts rather than overwriting.
Missing, corrupt, oversized, unauthorized, indeterminate, or partial lineage
leaves source execution and placement unchanged. Readers, writers, and cleaners
never follow symlinks, accept caller absolute paths, or log contents; all byte,
count, depth, and time dimensions are bounded. Partials are operation-scoped,
and verified artifacts have age-based retention that protects every active or
recoverable reference.

### XXVI. Collapsed controls retain decisive context
Expandable workspace controls MAY hide detail, but their collapsed affordance
MUST retain the concise state needed to decide whether to open them. That state
comes from an existing summary/cache source when one exists; a closed section
must not stay mounted or issue a private request solely to label its header.
Header metadata and disclosure actions share a constrained row, so dynamic text
must have an explicit shrink/truncation boundary and remain distinguishable from
the control label at the narrowest supported sidebar width.

### XXVII. Legacy identifiers migrate explicitly and atomically
When a persisted external identifier no longer satisfies the protocol contract,
reads may diagnose and propose the shared canonical form but must not mutate
storage. Migration occurs at an explicit write boundary, preserves the original
human label and complete definition, rejects collisions and cross-profile
ambiguity before the first write, and either commits every affected native key
plus metadata or leaves the legacy state recoverable and clearly reported.

### XXVIII. Accepted lifecycle work outlives its request
Once an API acknowledges lifecycle work that creates or mutates durable product
state, completion MUST NOT depend on the originating HTTP connection, browser
route, or component remaining alive. The coordinator persists an authoritative
operation identity and observable state before acknowledgement, and exactly one
background consumer claims the work. Retries replay or continue that identity;
they never create a duplicate execution or repeat a committed phase.

Pending, successful, failed, and indeterminate outcomes are durable and visible
through ordinary product reads. Process restart reconciles every accepted
non-terminal operation from positive evidence: it resumes an idempotent phase or
records a truthful actionable outcome, never infers success from absence and
never leaves an unbounded pending state. Slow external or filesystem operations
run outside request cancellation, and no coordination lock is held across them.

A durable non-terminal state written before its owner exists (an execution row
inserted as `running` ahead of dispatch) is covered too. If the creating
request is abandoned before an owner takes the work, that state MUST be made
terminal by the code that wrote it, not left for the next restart. An explicit
user stop of a state with no launch evidence (no process group, no worker job)
MUST record a terminal outcome. It must not fail silently or report success
while the state stays `running`. A state that does have launch evidence keeps
its existing recovery path, so preserved work is never skipped.

### XXIX. Settings-owned MCP materialization is executor-neutral and isolated
Every MCP-capable remote execution receives the selected profile's complete,
latest settings-owned MCP map, regardless of executor. The worker materializes
that map into an execution-scoped native configuration and redirects only that
execution to it; it must not mutate repository configuration or a worker-global
vendor configuration. Required vendor authentication and continuation assets are
preserved without copying secret material into logs or diagnostics.

Executor-specific live reload remains an explicit capability. An executor that
cannot confirm in-process adoption receives new settings at its next process
boundary rather than pretending a probe or file write refreshed the running
session. Credential-bearing snapshots stay within the authenticated dispatch
channel, remain bounded and idempotency-covered, and are removed with the
execution-scoped configuration.

### XXX. Execution UI is derived from authoritative, rehydratable state
An execution is shown as active only while the latest authoritative process
snapshot says it is non-terminal. WebSocket patches are an optimization, not
the source of truth: every initial connection and reconnect MUST replace or
reconcile local execution state from a full backend snapshot before subsequent
patches are applied. A missed completion event, interrupted request, client
reconnect, or service restart must therefore converge to the backend's latest
terminal state without requiring a manual refresh.

Backend shutdown and recovery paths finalize or truthfully classify every
execution whose process can no longer be proven active. Completed, failed,
killed, interrupted, and indeterminate terminal outcomes all clear running UI;
only positively active executions remain cancellable. Regression coverage MUST
exercise a missed terminal event followed by snapshot rehydration and preserve
the active-execution Stop behavior.

### XXXI. Historical views are materialized once and shared
CPU-intensive reconstruction of immutable execution history MUST be keyed by
the durable source identity and single-flight within a service process.
Concurrent readers of one cache miss join the same computation; they do not
independently parse or normalize the same source. A valid completed
materialization bypasses both coordination and capacity queues.

Only an atomically complete artifact is reusable evidence. Partial output,
reader cancellation, worker failure, or an in-memory in-flight marker never
becomes a completed history view, and failure clears coordination so a later
reader can retry. Input, output, concurrency, and retained coordination state
are bounded. Expensive synchronous work does not monopolize the async request
runtime, and structured diagnostics distinguish cache hits, leaders, joined
waiters, queueing, completion, cancellation, failure, and truncation.

Historical reads do not implicitly migrate workspace affinity. Using another
node requires an explicit authenticated, affinity-safe reconstruction contract;
idle-node telemetry alone is never scheduling authority.

### XXXIV. Partial projections degrade deterministically
When a UI projection joins an authoritative record with asynchronously loaded
summary or enrichment data, the base record MUST remain immediately usable.
Ordering and grouping use a persisted base-record fallback until enrichment is
available; missing or malformed enrichment never outranks known values merely
because it is absent. Arrival of richer data may refine the projection, but ties
and incomplete records remain deterministic through stable identity-based
fallbacks. Regression coverage exercises both the base-only and enriched states.

### XXXV. Entity projections require matching identity
Aggregate or parent-level summaries MUST NOT be projected onto a child entity
unless the data carries an identity that matches that child. In multi-entity
views, a fact established for one repository, workspace, issue, worker, or
execution remains scoped to that entity; convenience fallbacks may not broadcast
it to siblings. While identity-scoped enrichment is loading or absent, render
the fact as unknown rather than borrowing a plausible aggregate. Regression
coverage includes mixed sibling state and the base-only loading state.

### XXXVI. Dynamic viewports have one scroll authority
Live, virtualized, or incrementally paged views MUST assign scroll correction to
one explicit policy at a time: follow the live tail, preserve a reader-selected
anchor, or execute a named navigation command. Layout measurement and estimated
size changes are evidence for that policy, not competing scroll owners. A
render-boundary transition must be monotonic for the lifetime of a live update;
rows cannot oscillate between layout strategies as derived loading markers
appear and disappear. Regression coverage exercises continuous updates both at
the live tail and after the reader scrolls away.

### XXXVII. Committing controls stay inside the host's height
When a surface is rendered into a host that supplies a definite, clipped height,
the controls that configure and commit the action MUST remain inside that height
at every supported viewport size. The flexible content yields; the controls do
not. Declare the whole contract rather than one half of it: the shell owns
overflow so none escapes unreachably, the heading, header and control rows are
`shrink-0`, every intermediate flex item on the path carries a zero minimum, and
exactly one element is the working scroll owner. Owning overflow means scrolling
it, not discarding it, wherever discarding would put a committing control beyond
reach; the terminal shrink target keeps a usable floor for the same reason.
Height that the host already makes definite MUST NOT be duplicated with viewport
units or JavaScript measurement, and asynchronous state — errors, spinners,
loading rows — may not change the height budget the controls depend on.
Sticky/fixed repositioning and page-level scrolling are not substitutes for the
contract. Height behaviour that only one consumer needs is opt-in at the shared
component so siblings keep intrinsic sizing. Because JSDOM computes no layout,
regression coverage asserts the structural relationship — growth, zero minimum,
overflow ownership, and that the controls are not inside the scrolling region —
not pixel geometry.

### XXXVIII. Explicit lookups are not hidden by view defaults
A view-level visibility default (hiding sub-issues, collapsed groups, a
personal/team scope) curates the unfiltered view. It MUST NOT silently remove
records from the answer to an explicit lookup the user typed, such as a search
query or a simple ID. Filters the user chose deliberately (priority, assignee,
tags, blocked) still apply. A record revealed this way keeps the marker that
explains why the default hides it, and the lookup never mutates the saved
preference. Regression coverage asserts that the hidden-by-default record is
absent without the lookup and present with it.

### XXXIX. Request-scoped reads terminate independently of liveness
A read that must return a value to a waiting caller — an HTTP handler, an MCP
tool, any request-scoped projection — MUST derive from a source that terminates
on its own. A live tail is not such a source: a stream that ends only when the
observed subject ends makes response latency equal to the remaining lifetime of
that subject, which is unbounded for anything still running.

Where one pipeline serves both a live subscriber and a one-shot reader, the
shared stage is the normalization, not the termination condition. The one-shot
reader takes a snapshot of what has settled so far; the subscriber keeps
following. Reusing the subscriber's stream for the snapshot — and recovering
termination from a sentinel, a dropped sender, or a timeout — is the defect this
principle forbids, not an acceptable shortcut. A sentinel that a downstream
filter can discard is not a termination guarantee at all.

Returning the partial-but-settled state of a running subject is correct, not
premature; it is distinguished from a completed read by the subject's own
authoritative status field, which the response already carries. Retained history
may be capped, and a capped answer is still preferable to no answer. Regression
coverage exercises the still-running case under an assertable deadline, so a
reintroduced unbounded wait fails as a timeout rather than hanging the suite.

### XL. Every awaited client stream settles
Where client code awaits a stream to complete — a promise that resolves on a
terminal sentinel such as `finished` — every way that stream can end MUST
settle the wait exactly once: the sentinel resolves it, and a transport close
without the sentinel, a transport error, or a silence longer than a stated idle
deadline rejects it. A close frame is never evidence of completion; the server
may close cleanly after an internal failure, and proxies and mobile operating
systems drop sockets without warning. The idle deadline applies only to reads of
settled history — a live tail of a running subject may be legitimately silent
and is instead recovered by reconnection.

A loading state gated on such a wait therefore always ends. A settled failure
degrades the view (the item is skipped, counted, and left retryable) rather than
holding the whole surface behind a spinner. Regression coverage drives each
terminal path — sentinel, close without sentinel, error, idle deadline — and
asserts a single settlement.

### XLI. Self-spawned agent work is opt-in, marked, and bounded
Any path that files an issue or starts a workspace without a human in the loop
(for example, remediating a failed agent turn) ships disabled behind an explicit
config flag and reads that flag at the moment it acts. The work it spawns
carries a durable mark (a name prefix and a description marker), and anything
so marked never triggers further self-spawned work. Each source is acted on at
most once per dedupe window, and all launches share a global per-hour cap. Only
genuine failures trigger it; user stops, restarts and indeterminate exits never
do. The finalization hot path only emits an event; network I/O happens in a
background consumer. A failed launch is logged and not retried, and every guard
fails closed to not spawning. Before filing, it reuses an active item already
tracking the same failure evidence (a normalized fingerprint or near-identical
text; no evidence never matches) by recording the occurrence there, and a
lookup that cannot answer spawns nothing. Project selection obeys the diagnostic-issue
constraint below: configured, or the source workspace's own project, else skip.

### XLII. Auxiliary surfaces do not block primary work
A configuration or inspection surface that users keep open while they work
(Settings, for example) is non-modal. It docks beside the app shell, and the
shell gives up space to it, so it never overlays or dims the chat. It opens and
closes from the same control, which shows its open state. Every close path goes
through the same unsaved-changes guard. Keyboard dismissal applies only while
focus is inside the surface. It stacks below modal dialogs and popovers, so
anything it opens still appears on top. Deep links that arrive while it is
already open retarget it rather than being dropped. Existing imperative entry
points keep their signatures.

### XLIII. Bulk enrichment answers within a budget; polled requests carry deadlines
An endpoint that enriches many records in one response (per-workspace diff
stats, for example) MUST answer within a stated request-wide budget. It MUST
NOT wait for the slowest item. Cheap fields never wait on expensive ones. An
item whose fresh value misses the budget reports its last known value, or none
if it has never been computed. It never reports a fabricated default. The
expensive work that was already requested still finishes and is published for
the next read. Missing the budget does not start any extra work.

Every client request that is polled or refetched MUST carry its own deadline
and forward the query library's cancellation signal. A request that never
settles would otherwise capture every later poll that is deduplicated onto it.
A timeout rejects, so the last successful snapshot is kept. It never resolves
to an empty result. Returning to a hidden page refreshes the data. Regression
coverage drives a request that never settles past its deadline, then shows
recovery on the next poll. It also drives a slow item past the server budget
and shows the last-known fallback and later publication.

### XLIV. A WebSocket is a handshake; finite reads go over HTTP
Every WebSocket opens a new TCP and TLS connection through the edge proxy, and
iOS Safari connects them one at a time. A socket is therefore a queued cost of
0.5 s to 10 s on a phone, even when the server answers in milliseconds.
- A finite or settled read (a completed turn's log, a snapshot that will not
  change) MUST use a plain request through `makeLocalApiRequest`, which keeps
  host scoping and the relay transport. It MUST NOT use a socket that is opened
  only to wait for `finished`. XL applies to that request: it settles once,
  has an `AbortController` deadline, and treats a timeout or abort as failure.
- A snapshot response states whether it is settled. A partial answer (live
  store still present, subject still running) is never cached or shown as
  final. The caller falls back to the live path.
- Sockets are reserved for live data. Consumers of the same stream identity
  (endpoint plus host scope) MUST share one socket, which lingers briefly
  after its last consumer so that mount and unmount churn does not reconnect.
  Equivalent URLs are canonicalized so they share. Filtering that one
  consumer needs (soft-deleted rows, for example) happens on the client over
  the shared superset.
- A primary view MUST NOT queue behind sockets for panels that are not
  visible. Hidden mobile panels mount or subscribe on first show, or after the
  primary view settles.
- Each settled item is fetched at most once per scope. Speculative responses
  are kept for the next page, not discarded and refetched.
Regression coverage counts sockets (one per identity for N consumers) and
requests (one per settled item per scope).

### XLV. Credentials follow the target resource, never ambient identity
When Vibe Kanban itself (not an agent) calls an external service on a user's
behalf, it MUST choose the credential from the settings authority that owns
it, keyed by the resource the call targets (for GitHub, the owner of the target
repository). It is resolved per request, so a settings edit applies to the next
call. Ambient process credentials (environment tokens, CLI logins, host
credential helpers) are used only when the settings authority has no entry for
that target, and that fallback is logged. A configured entry that cannot be
read fails closed. It never falls through to another identity. Credentials
reach only the one child process or request that needs them, through
command-scoped mechanisms. They are never written to global config or the
server environment, and never logged. Every authentication or permission
failure names the target and the credential source that was used, so the
operator knows which credential to fix.

### XLVI. A lost continuation is a visible fresh start, never a stuck session
An executor's vendor-private continuation artifact (a Claude transcript, a
Codex rollout) can disappear: vendor retention cleanup, a host move without a
transfer, or manual deletion. VK's session record outlives it.
- Before resuming, an executor that can cheaply prove the artifact is absent
  (an existence check in the directory the child will actually read,
  resolved from the execution env, not the server's own env) MUST start a
  fresh vendor session in the same workspace. Repeating a resume that is
  certain to fail strands the workspace on every follow-up.
- The proof fails open. An unreadable or unresolvable location, or an id
  that is not one safe path segment, resumes as before, so a broken probe
  never discards a valid conversation.
- The fresh start is never silent. The agent's prompt says the earlier
  conversation could not be restored and points to the workspace's files
  and git history. The user sees a Vibe Kanban diagnostic on the execution's
  stderr (never agent stdout, per IX) naming the missing session id. A
  `warn!` log records it.
- VK never fabricates vendor-private history from its normalized logs to
  imitate the lost conversation.

### XLVII. Rendered links are detected everywhere and allow-listed by scheme
Read-only markdown is where users act on what agents report, so every URL
shown there MUST be clickable, whether it is written as `[text](url)` or bare.
- Clickability is decided by an explicit allow-list: `http`/`https` open in a
  new tab with `noopener noreferrer`, and named in-app routes open in place.
  Every other scheme (`javascript:`, `data:`, and so on) is rendered inert.
- Bare-URL detection runs only in read-only rendering. It never rewrites what
  the user is composing, and serialising back to markdown MUST reproduce the
  source text.
- Detection skips fenced code blocks and text already inside a link. Inline
  code keeps its code styling and still becomes a link. Trailing sentence
  punctuation and unbalanced closing brackets are not part of the URL.
Regression coverage renders real markdown through the editor, not just the
regex.
### XLVIII. Every shipped frontend package is linted, by the same rules
A package whose source ships in a frontend bundle (`packages/local-web`,
`packages/web-core`, `packages/remote-web`, `packages/ui`) MUST be covered by
`pnpm run lint` and by CI, with zero warnings tolerated. A package that only
gets linted when someone points another package's config at it is not linted.
- Shared rules live in one place and every package consumes them. A package
  supplies only what is its own: its tsconfig and its package-specific
  ignores. Copying a rule set into a second package forks it.
- Type-aware linting resolves each file against a tsconfig that includes it,
  test files too. A parse error caused by tsconfig scoping is a gap in
  coverage, not a lint result.
- Findings are fixed in code. A rule is never disabled package-wide to get
  green. A justified exception is scoped to the named file in the shared
  config and says why, because inline `eslint-disable` comments are banned.
- `react-hooks/exhaustive-deps` findings are judged one by one. Adding a
  missing dependency mechanically can turn a mount-only effect into a
  resubscribe loop. Each fix keeps the hook's current firing behaviour.

### XLIX. A remote MCP client is admitted only by a credential VK issued
A network client that cannot use the deployment's service credentials (for
example a ChatGPT connector, which supports only OAuth) is admitted through
an opt-in OAuth 2.1 authorization server inside VK. VK issues the client's
token and VK verifies it. VK does not reuse a gateway credential or a header
an edge may not have set.
- The feature is inert (every route `404`) until deployment names a public
  issuer. Local installs gain no new surface.
- Registration validates and bounds its input. Unclaimed clients are pruned
  and the total is capped.
- Consent is a human step behind the host's own login. It is bound to a
  one-time server-side token, never cached, and never framed. Redirect
  targets are checked against the registration before anything redirects.
- Codes need PKCE S256 and are single use. Tokens are opaque and
  high-entropy, and only their hashes are stored. They are bound to client,
  resource and expiry. A refresh rotates the token. A replayed code or
  refresh token revokes the grant.
- Grants are listable and revocable through the authenticated API.
  Plaintext tokens and secrets never reach logs, errors or responses beyond
  the one response that issues them.

### L. Hiding a choice never strands a selection or empties a picker
A user preference that hides options from a picker (disabled agents,
disabled models) is a display filter. It is not access control and it never
deletes configuration.
- The filter is applied to the list handed to the menu, never to selection
  resolution. The current value always stays visible, so a trigger never
  names an option its own menu lacks.
- An implicit fallback (last used, default) skips hidden options. An explicit
  choice the user already made is honoured.
- The last visible option cannot be hidden. An option that something else
  depends on (the default agent) cannot be hidden until that dependency
  moves, and the UI says why.
- Per-host agent preferences live on `ExecutorProfile` in `profiles.json`,
  next to the configuration they qualify. They go through the same save,
  override and merge path, and they are never kept as a second copy in the
  user config.

### LI. Creation defaults resolve once, for every creation path
A setting that pre-fills a new entity (pipelines on a new issue) is resolved
by one backend resolver. The UI and every programmatic creation path (MCP,
integrations that opt in) call that resolver, and none of them hard-codes a
default of its own.
- Precedence is most specific first: an explicit choice at creation, then
  project, then organization, then machine. An override that is present but
  empty means "none". It never means "inherit".
- An explicit empty choice at creation (MCP `pipeline_ids: []`, or the
  operator unticking everything) is honoured. Only an *omitted* choice
  defaults.
- Defaults that name something which no longer exists are skipped. They
  never fail the creation. An explicit choice naming something missing is
  still an error.
- If the defaults cannot be resolved, the entity is created without them and
  a warning is logged. The UI never seeds from a guess while resolution is
  pending.
- Defaults live in the same store as the things they name. Pipelines are
  per-machine files, so their defaults and the org/project overrides are
  per-machine config and are not synced to the cloud.

### LII. Session-wide history reads are scoped, pruned, paged and budgeted
A read that spans many turns of one conversation (searching a session's chat
history, for example) reuses the per-turn normalized projection. It never
replays raw logs or keeps a second store. It checks the caller's MCP scope
before reading. Turns that a filter can rule out from execution metadata alone
(a time window that misses the turn) are never loaded. The rest load one at a
time, because a cold turn competes for the shared historical-normalization
capacity. Results are ordered deterministically, paged with a server-enforced
maximum, and report the total count and whether more remain. Filters see the
untruncated text, while the per-message output cap stays in force. A missing
entry timestamp falls back to the turn's start and is never replaced by "now".
The read answers within a stated budget. A budget miss stops loading further
turns and says which turns went unscanned. It never reports a partial result
as complete.

### LIII. Dense rows degrade by priority, never by overlap
A row that packs an identifier, a primary label and secondary metadata into a
narrow viewport has a declared priority order: identifier, state and primary
label (title) first, then age, then secondary metadata (tags, relationships,
assignees). When space runs out, lower-priority content moves to a second line,
truncates, or collapses into a count. It never overlaps higher-priority
content, and it never pushes the row wider than its scroller. Each row cluster
needs an explicit shrink or clip boundary, and the scroller that hosts the rows
clips horizontally (see XXXVI). Mobile layout variants are selected by the
layout signal (`useIsMobile()`) passed down as a prop. The desktop markup stays
untouched unless the spec says otherwise.

### LIV. Desktop chrome yields to measured space, never rewriting intent
Sidebars, drawers and other fixed-width desktop chrome decide whether they fit
from the measured width of the area that hosts them (a `ResizeObserver` on the
layout root), not from a fixed `window.innerWidth` breakpoint read once. The
fit is computed from the panels that are actually rendered, using named width
constants, in a pure tested helper, and it is re-evaluated live on resize and
on every panel change. Hiding chrome for lack of space is a derived,
non-persisted state. It never writes the user's saved visibility preference,
so the chrome comes back by itself once space returns. Everything that reacts
to the chrome being on screen (reopen affordances, action labels and active
states) reads the same derived "shown" value. An explicit user toggle acts on
what is on screen, and may override a lack of space only transiently.

### LV. Secret-provider failures name the input and the cause, never the output
When resolving a secret reference (for example `op read`) fails, the error
names the configuration input that failed (the env var name or the owner) and
a fixed cause category: rate-limited, token rejected, not found or not shared,
or unknown. Each category comes with its own remedy. The category is derived
from the provider's diagnostics inside the process. Those diagnostics are
read under a size bound and dropped. The reference, the token, the value and
the provider's raw text are never returned, logged or persisted. A
quota-limited shared credential is treated as a scarce resource, so its
exhaustion must be recognisable from the error alone.

### LVI. Worker executions are bounded, and a silent start is reaped on worker evidence
Each worker-owned execution runs under its own resource bounds (a
per-execution cgroup with memory limits inside the aggregate jobs budget), so
one runaway build cannot push co-resident agents or the worker's control
plane into reclaim. A worker refuses new admissions while node pressure is
over a configured threshold. The refusal is a distinct, retryable error and
is visible in health and heartbeat. Replays of already-accepted work are
still honoured. An execution that has produced no output for a bounded
window after it started is reaped by the worker that owns it. The worker
kills its process group and cgroup, and records a named diagnostic before
the terminal state. Reaping is decided from worker evidence (no output ever
observed, and the kill sent), never from a coordinator-side timeout (XVIII).
Executions that have produced output are never reaped for being silent. A
process that is still alive keeps counting toward drain safety until it
exits. Every terminal path, including indeterminate ones, runs the same
finalization, so session recovery can never be stranded behind a row that
never finalized.

### LVII. Content routed to an agent is attributed, targeted once, and reported truthfully
A message that originates on another surface (an issue comment, an external
tool, another agent) reaches a coding agent only through one shared delivery
path that every surface (UI and MCP) uses. The sender states the intent
explicitly ("note" versus "reply to agent"). Intent is never inferred from the
message text, and a note never starts work. Delivery targets exactly one
session: an explicit target, or the single established active one. Ambiguity
asks for a choice and is never broadcast. Archived workspaces, terminal issues
and turns the user stopped or that failed are never resumed just because
content arrived. A busy target receives the message at its next turn
boundary and never gets a competing execution.

Delivery is durable and at most once per source item. A unique source
identity, a claim before dispatch, and positive evidence of an
already-started execution make repeated requests, retries and restarts
idempotent (XXVIII). The agent receives the content framed as attributed
user content (author, origin and stable id), never as system instructions.
Agent-originated content cannot target its own session, and it carries a
bounded hop count so that agents cannot resume each other indefinitely.
Delivered text is a snapshot. Editing the source never replays it, and both
surfaces say that the agent saw the original. The outcome the sender sees
names the last durable boundary reached: saved only, queued for a named
session, resumed (with the execution id), needs a target, no eligible
target (with the reason), or failed (with retry). Saving the source is never
reported as delivery.

### LVIII. Rendered markdown keeps the author's structure
Agents report in GFM, so read-only markdown MUST render GFM block structure
as written. For tables that means the header row is a header, the divider
row is never shown as content, and empty cells keep their column. Custom
Lexical transformers parse from the `match` they are given, not from editor
state that the importer may already have rewritten, and their output MUST
re-import to the same structure (XLVII). Regression coverage imports real
markdown through the transformer list and asserts the resulting node tree.

### LIX. Vk's own git operations are hook-isolated and remote-aware
Vibe Kanban's own git plumbing (worktree administration, checkout, merge,
rebase, commit, fetch, push) acts on the user's behalf, never as an
interactive session, and must never depend on a repository's own hook
configuration to succeed. Every such invocation runs with hooks disabled at
the single point commands are issued, regardless of what a workspace's own
tooling (e.g. a package manager postinstall) writes into a shared checkout's
common git directory.

A branch reference absent from the local checkout is not assumed absent
everywhere. Before workspace creation fails on a missing branch, its
existence on the repository's configured remote is checked and, if present,
fetched before the local check is retried. A branch missing from both local
and remote fails with a message naming the branch and repository, per
Principle XXI.

A local branch already present in a shared cluster store is not assumed
fresh forever. A cheap-path guard that skips rework because a target branch
already resolves must not let that branch go stale: before it is served as a
new workspace's base, it is checked against the registered remote and
fast-forwarded when strictly behind, so every workspace branches from the
current tip rather than whatever commit the first provisioning happened to
capture. A base that has diverged from the remote — it holds a commit the
remote does not — fails workspace creation rather than silently branching
from stranded history or discarding the divergent commit, with a message
naming the branch, the repository, and both commits, per Principle XXI.

### LX. Automatic continuation after a transient provider error is evidence-driven, bounded, and yields to newer work
Continuing an existing, human-started session after a transient provider
error (for example, a model at capacity) is not self-spawned work under XLI:
it files nothing and starts no workspace. It may therefore ship enabled, but
only under these rules. The trigger is terminal error evidence in the turn's
own normalized log, an error entry with no agent output after it, never the
exit status alone and never text in user, assistant or tool content; a log
that cannot be read is no evidence. Stops, restarts and indeterminate exits
never trigger it. Retries back off exponentially with jitter up to a
configured ceiling and a configured attempt count per chain, after which the
give-up is logged and nothing further is scheduled. Scheduling is idempotent
per failed turn through a database constraint, is durable across restart, and
uses the shared delivery path (LVII) rather than a workspace process. A
pending retry is delivered only if, under session admission at claim time, the
session's latest turn is still the one that failed; otherwise it is cancelled
with a stored reason. It never unarchives a workspace, never consumes or is
blocked by the agent's own scheduling budget, keeps the session's executor
configuration, and is visible and cancellable by the operator. The setting is
read when the event is handled. Such an error does not also trigger XLI
remediation.

### LXI. Vk's own background git work is single-flight, time-bounded, and backs off
A git subprocess vk starts for its own bookkeeping, not as a user-requested
operation (mirroring a workspace branch into the operator's checkout, for
example), runs **outside** the request that triggered it. It never blocks a
request handler or a runtime worker thread. At most one such process runs per
(destination, ref). A trigger that arrives while one is running is skipped or
folded into a single follow-up run, and never starts a second process. Every
run has a timeout. On expiry the whole process group is killed, so children
such as `git pack-objects` cannot outlive it. A run that would change nothing
(the destination already holds the commit) spawns nothing. Failures are logged
at `warn!` with git's own stderr, bounded, and appear on the affected workspace
through an ordinary product read. Retries back off exponentially up to a cap.
A deterministic refusal (`remote rejected`, a branch checked out elsewhere) is
retried only after the input changes, never in a loop. Removing a stale git
registration that blocks such work follows XV: it is removed only on positive
evidence (worktree directory definitely gone with its parent storage present,
or definitely re-linked elsewhere). It is removed per entry, never by a blanket
`git worktree prune`, and it is logged at `info!`.

### LXII. A pooled SQLite connection never carries a transaction between borrowers
The coordinator database has a single writer, so one connection left inside a
transaction stops every write in the service. A transaction belongs to exactly
one borrower. Coordinator pools MUST check every connection on release and on
acquire, and must close it rather than reuse it while the driver reports a
non-zero transaction depth. The release check first flushes any queued
rollback, so an ordinary dropped transaction is not mistaken for a leak. Each
such close is logged at `error!`. Opening a transaction is a cancellation
boundary: a `BEGIN IMMEDIATE` (or any custom begin statement) runs where a
dropped request future cannot interrupt the begin handshake, because the
driver builds its rollback guard only after that handshake. Production code
never issues raw `BEGIN`/`SAVEPOINT`/`COMMIT`/`ROLLBACK` SQL. Transactions go
through the driver's transaction API, so its depth tracking stays truthful.
Regression tests reproduce the poisoned-connection state and fail without
the guard.

### LXIII. Placement ranks by declared demand, never refuses on soft signals, and explains itself
Automatic worker placement happens before a workspace has used any resources,
so live load alone cannot predict what it will need. Expected demand is
*declared*, for example as a per-repository resource class. It is persisted
on the placement it influenced (`placement_constraints`), so later readers see
the same input the scheduler saw.

1. **Hard rules, soft rules, and manual choice.**
   - Hard eligibility (online, healthy mount, live lease, executor support)
     is the only reason placement can fail.
   - Memory headroom, pressure, and admission refusal are soft. They rank
     workers or decide which ones "fit". When no eligible worker fits,
     placement still succeeds on the best fallback and records why.
   - A manual worker choice overrides every soft rule.
2. **Unknown is not zero.** An older worker that does not report a resource
   field is treated as unknown. That skips the check which depends on the
   field. It does not make the worker look empty or full.
3. **Concurrent placements.** Two placements on the coordinator must see
   each other's reservations. Count the reservations and select a worker
   under one process-wide lock, and hold it only across that DB work, never
   across dispatch.
4. **Every automatic placement records a reason.** The reason must be
   readable by a human: which worker won, and on which resource argument.
   The workspace's placement view shows it.

Inputs come from the worker heartbeat, which is the evidence channel. They
never come from the observability metrics stream (XIX).

## Review: vk/d9bd-vas-1460-memory

Applied `/speckit.constitution` and added LXIII. Memory-aware placement is also
governed by these principles:

- **II:** the scheduler unit tests in the issue's acceptance list are the
  contract.
- **III/VI:**
  - extend `WorkerScheduler`, `placement_constraints`, and the repo
    settings rather than adding a parallel scheduler;
  - worker labels reuse the existing registration field.
- **XVIII/XXII:** placement stays sticky, and only new or automatic
  re-placements are affected.
- **XIX:** the scheduler reads the heartbeat `resource_snapshot`, never
  node-metrics.
- **XXI:** placement reasons name the worker and the resource that decided
  the choice.
- **LXII:** only plain reads plus the existing compare-and-set reserve, with
  no hand-rolled transactions.

## Review: vk/3ffa-upgrade-codex-mo

Applied `/speckit.constitution`: principles II (exact catalog regression
evidence), III/VI (change the existing discovery catalog only), IX (derive
vendor-facing capability identifiers from the pinned artifact that actually
executes), and L (removing a model from discovery must not delete or strand a
stored explicit selection) fully govern this refresh. Public API documentation
can lead the deployed ChatGPT Codex catalog, so app-server `model/list` from the
pinned Codex 0.155.1 binary is the compatibility authority for IDs, visibility,
order, and reasoning levels. No new principle or version change is required.

## Review: vk/b1ec-align-codex-mode

Applied `/speckit.constitution`. This review supersedes the compatibility
authority recorded for `vk/3ffa-upgrade-codex-mo`. The Codex picker target is
now the **current user-facing Codex selector**: the latest Codex CLI's
app-server `model/list` (`includeHidden: true`) supplies membership, hidden
state and reasoning efforts, and the selector the operator sees supplies the
order. Principles II (exact ordered catalog test), III/VI (change only the
existing discovery catalog) and L (retiring an entry never strands a saved
selection) still govern. For principle IX, the ChatGPT backend gates both the
listed catalog and model acceptance by Codex client version. CLI 0.155.1 gets
`model_not_found` / `model_not_in_accessible_catalog` for models that 0.171.0
lists and runs. A picker refresh must therefore state the minimum CLI version
it needs, and must not reach users before the deployed `VIBE_CODEX_COMMAND`
satisfies it. That runtime is configured in the homelab repository, outside
this repository's scope. No new numbered principle or version change is
required.

## Constraints
- Follow the existing architecture and conventions of the repository.
- Do not introduce new top-level dependencies without recording the reason in
  the plan's research notes.
- Generated files (`shared/types.ts`, `shared/remote-types.ts`) are never edited
  by hand; regenerate via the `generate-types` scripts.
- Managed CLI catalog additions must preserve existing wire identifiers,
  host-copy precedence, removal/update behavior, and spawned-agent PATH
  semantics.
- Executor additions must include generated-contract regeneration, exhaustive
  backend/frontend mapping checks, and fixture-based protocol tests.
- Diagnostic issue/task creation must use an explicit current project or
  workspace context; never choose an arbitrary project when context is missing.
- Preconfigured MCP catalog entries stay transport-neutral (`command`, `args`,
  `env` with credential placeholders); per-agent shape is the adapter's job.
- Run `pnpm run format` before completing a task.

## Governance
This constitution supersedes ad-hoc preferences. When a spec or plan conflicts
with it, the constitution wins or the conflict is recorded as an open question.

**Version**: 0.59.0 (adds LXII: a pooled SQLite connection is closed, never reused, while its transaction depth is non-zero, checked on release after flushing queued rollbacks and again on acquire; custom `BEGIN` statements run outside request cancellation; no raw transaction SQL in production; 3381-coordinator-sqli); 0.58.0 (adds LXI: vk-initiated background git work such as the
source-checkout branch mirror is single-flight per destination and ref,
time-bounded with process-group kill, skipped when it would change nothing,
loud and visible on failure, backed off, and gated on input change after a
deterministic refusal; stale registrations are removed per entry on positive
evidence only); 0.57.0 (adds LX: automatic continuation of an existing session
after a transient provider error is triggered by terminal error evidence in
the turn log, backs off exponentially within a per-chain bound, is idempotent
per failed turn, yields to any newer turn under session admission, never
unarchives or spends the agent's scheduling budget, and stays visible and
cancellable); 0.56.2 (refines XXVIII: a non-terminal state written before its
owner exists must be made terminal by its writer when the creating request is
abandoned, and an explicit stop of a state with no launch evidence must record
a terminal outcome instead of failing silently); 0.56.1 (refined LIX: a local branch already resolving in a
shared cluster store must still be checked against the remote and
fast-forwarded when behind before being served as a new workspace's base,
and workspace creation must fail rather than silently branch from a base
that has diverged from the remote; 0.56.0 added LIX, requiring vk's own git
plumbing to run hook-isolated and to fetch a remote-only branch before
failing workspace creation on a local branch-existence miss; 0.55.0 adds LVIII, requiring read-only markdown to render GFM block structure as written, with table headers marked, divider rows never rendered as content, empty cells kept in their column, transformers that parse from their match rather than importer-rewritten editor state, and export that re-imports to the same structure; 0.54.0 added LVII, routing cross-surface content such as issue comments to agents through one shared path with explicit note/reply intent, a single explicit or established target, no auto-start of archived, terminal or stopped work, turn-boundary delivery for busy agents, durable at-most-once delivery with recovery from positive evidence, attributed framing, self-target and hop-count loop guards, snapshot semantics for edits, and outcomes that name the last durable boundary; 0.53.0 added LVI, bounding each worker execution in its own cgroup, refusing admission under node pressure with a distinct visible error, reaping executions that never produced output on worker evidence, and finalizing every terminal path including indeterminate ones; 0.52.0 added LV, making secret-reference resolution failures name the failing input and a fixed cause category, rate-limited, token rejected, not found or not shared, or unknown, classified in-process from bounded provider diagnostics that are never surfaced; 0.51.0 added LIV, making fixed-width desktop chrome decide visibility from the measured host width of the rendered panels instead of a one-shot window breakpoint, keep space-driven hiding derived and unpersisted so it never overwrites the saved preference, share one derived "shown" value with every dependent affordance, and let an explicit toggle override lack of space only transiently; 0.50.0 added LIII, making dense rows on narrow viewports declare a content priority, move lower-priority metadata to a second line, truncate or count it rather than overlap the title or widen the scroller, and keep desktop markup unchanged; 0.49.0 added LII, making session-wide history reads reuse the per-turn projection, check scope, prune turns by metadata before loading, load sequentially, page with totals, filter on untruncated text, fall back to turn start for missing timestamps, and answer within a budget that names unscanned turns; 0.48.0 added LI, making creation defaults resolve once in a backend resolver shared by the UI and MCP, with explicit > project > organization > machine precedence, present-but-empty overrides meaning none, explicit empty choices honoured, missing defaults skipped, and unresolvable defaults degrading to none; 0.47.0 added L, making picker-hiding preferences display filters that keep the current selection visible, skip hidden options only in implicit fallbacks, refuse to hide the last or a depended-on option, and store per-host agent preferences on `ExecutorProfile`; 0.46.0 added XLIX, admitting remote MCP clients that cannot hold deployment credentials only through an opt-in VK-issued OAuth 2.1 grant with PKCE, hashed opaque rotating tokens, SSO-gated non-framable consent, bounded registration and replay revocation; 0.45.0 added XLVIII, requiring every shipped frontend package to be linted by `pnpm run lint` and CI from one shared rule set, with tsconfig coverage for tests, fixes in code instead of package-wide disables, and per-case judgement on hook dependencies; 0.44.0 added XLVII, requiring every rendered URL, bare or written as a markdown link, to be clickable through a scheme allow-list, with read-only detection that skips code blocks and never reaches stored markdown; 0.43.0 added XLVI: before resuming, an executor that can prove its vendor continuation artifact is missing starts a visible fresh session in the same workspace, with a fail-open probe, an agent notice, a stderr diagnostic and no fabricated history; 0.42.1 refines XVIII: a producer journal that regressed below the consumer cursor is a discontinuity resolved from matching terminal evidence or classified indeterminate; 0.42.0 added XLV, selecting server-side credentials per request from the settings authority by target resource, with ambient credentials only as a logged fallback, fail-closed unreadable entries, command-scoped delivery, and source-attributed auth errors; 0.41.0 added XLIV, treating each WebSocket as a queued handshake: finite reads go over HTTP with a settled flag and deadline, sockets are shared per identity with a linger, hidden panels defer their sockets, and settled items load once per scope; 0.40.0 added XLIII, bounding bulk enrichment responses by a
request-wide budget with last-known fallback and requiring deadlines plus
cancellation on polled client requests; 0.39.0 added XLII, making auxiliary surfaces such as Settings
non-modal docked drawers that toggle, guard unsaved changes on every close path,
scope Escape to focus, stack below dialogs, and retarget on deep links;
0.38.1 refines XLI to reuse active items with matching failure
evidence before filing new work; 0.38.0 added XLI, making self-spawned agent work opt-in, marked
against recursion, deduped per source, globally rate-capped, and triggered only
by genuine failures; 0.37.0 extended IX so Vibe Kanban's own worker control and
transport metadata never enters the agent's output stream, where it would be
parsed as an unknown agent event; 0.36.0 added XL, requiring every awaited client stream to
settle exactly once on sentinel, close-without-sentinel, error, or an idle
deadline for settled-history reads, so a loading state gated on it always ends
and a failed item degrades the view instead of blocking it; 0.35.0 added XXXIX, requiring a request-scoped read to derive
from a self-terminating source rather than a live tail, to share normalization
but not the termination condition with a live subscriber, to treat a
filter-discardable sentinel as no guarantee, to return settled partial state for
a running subject alongside its authoritative status, and to cover the
still-running case under an assertable deadline; 0.34.0 added XXXVIII, so view-level visibility defaults never
silently remove records from an explicit user lookup while deliberate filters
still apply; 0.33.0 added XXXVII, requiring configuring/committing controls to
stay inside a host-supplied definite height via a fully declared shrink and
overflow-ownership contract — the shell owning overflow by scrolling rather than
discarding it where discarding would put a control beyond reach, a zero minimum
on every intermediate item, a usable floor on the terminal shrink target, no
viewport-unit duplication of an already definite height, and structural rather
than pixel regression coverage; 0.32.0 extended IX so a control that removes a hang-capable
capability bounds the effect rather than a name: enumerate the reachable paths
to the same effect and bound or deny each, treat an unbounded foreground wait
loop as one of those paths, require a wait to state its own deadline or be
redirected to the VK-owned bounded mechanism, and enforce the bound where VK can
observe it instead of trusting a vendor timeout; 0.31.0 added a single-authority,
monotonic-boundary contract for
dynamic viewport scroll correction; 0.30.0 extended IX so controls imposed on a vendor CLI — deny rules,
permission matchers, capability-disabling config keys — are built from
identifiers verified against the pinned executing artifact rather than docs or
type declarations, record that source and version, pin the spelling by test where
the vendor ignores unknown keys, sit at the parameter when that is the real
enforcement point, name the supported replacement when denying, and record a
verified-absence as an evidenced decision instead of guessing a rule; 0.29.0
required UI/entity projections to preserve identity and
render unknown rather than broadcasting aggregate facts across siblings; 0.28.0
requires immutable historical reconstruction to be
single-flight by durable identity, atomically materialized, bounded,
cancellation-safe, observable, and kept off implicit affinity migration; also
allows explicit metrics-to-remediation issue actions only with preserved
evidence, explicit project context, transactional open-incident deduplication,
and no promotion of alert state into scheduling authority; 0.27.0 required
execution activity UI to derive from authoritative,
rehydratable process snapshots, reconnects to recover missed terminal events,
and shutdown/recovery to classify executions that are no longer provably active;
0.26.0 required executor-neutral, execution-scoped materialization
of settings-owned MCP snapshots while keeping live reload capability-specific;
0.25.0 required accepted lifecycle work to have a persisted,
single-consumer operation identity, request-independent execution, idempotent
restart reconciliation, and durable user-visible outcomes; 0.24.0 required explicit, collision-safe, atomic legacy identifier
migration with label and definition preservation; 0.23.0 required collapsed controls to retain summary-backed,
responsive decision context; 0.22.0 made Vibe Kanban settings the sole
MCP-definition authority and limited deployment ownership to runtime
prerequisites; 0.21.0 added coordinator-authoritative, bounded remote execution
configuration snapshots with atomic worker materialization and secret-safe
failure behavior; 0.20.0 added coordinator-owned, serialized affinity migration with
truthful durable-boundary outcomes and at-most-once continuation; 0.19.0 added
one-convention-per-concept — reuse the existing
resolution rule rather than re-deriving it, accept the producer's default value,
and report failures with the fact that identifies them instead of a generic
internal error; also makes writes into a consolidated shared namespace additive
by default; 0.18.0 added cross-node path portability — node-identical shared
paths, structural rather than textual assertions, no same-named-local fallback,
two-sided pointer repair, level-triggered enforcement, and re-derived blast
radius for consolidated namespaces; 0.17.0 added observability as a read-only
surface; 0.16.0 added affinity-bound, evidence-backed distributed execution)

## Task applicability review — 2026-09-12

`vk/40fb-workspace-creati`: reaffirm II (regression evidence), XV/XVIII/XX
(preserve work and coordinator-owned shared Git administration), XXI (safe,
identifying failures), and XXVIII (request-independent creation with no replay of
partially committed startup). No new principle or version change is required.

`vk/4aeb-app-urls-for-mad`: reaffirm II (test the observable URL persistence
contract), III/VI (extend existing preview settings and navigation machinery),
IV (implement shared behavior in `web-core` for both frontends), and XXI (reuse
the existing proxy/development URL normalization convention). No new principle
or version change is required.

## Task applicability review — 2026-09-16

`vk/8a08-frontend-not-ref`: reaffirm II (test both HTTP/WebSocket race
orderings), III/VI (extend the existing execution-process projection rather
than create a parallel optimistic message store), IV (keep the fix in shared
`web-core`), XII (make the asynchronous creation handoff idempotent), XXX
(retain snapshot authority and rehydration), and XXXV (enforce session identity
when reconciling the returned process). No new principle or version change is
required.

`vk/b1df-searching-by-iss`: reaffirm II (test authorization, matching, display,
and routing), III/VI (extend the existing global-search result envelope and
route builder), IV (keep shared dialog behavior in `web-core`), VII (display
the human-readable `simple_id` while routing by UUID), and XXXV (scope issue
results to their own organization and project identities). No new principle or
version change is required.

`vk/24ed-remote-machine-m`: reaffirm II (observable UI regressions), III/VI
(reuse relay queries and mutations), IV (both frontend runtimes), and XXXIV/XXXV
(paired identity survives absent discovery; unknown connectivity is explicit).
No new principle or version change is required.

`vk/fe2d-warn-when-starti`: reaffirm II (observable regression coverage),
III/VI (reuse creation and synced workspace data), IV (shared UI/container
boundaries), and XXXV (issue and workspace identity for all evidence).
Duplicate-start advice remains dismissible and never a uniqueness constraint.
No new principle or version change is required.

`vk/1d23-vk-worker-output`: reaffirm II (regressions), XVI (evidence-backed
distributed execution), and XXX (authoritative execution state). Resume replay
from durable execution-scoped evidence and retain uncertainty for real gaps.
No new principle or version change is required.

## Task applicability review — 2026-09-17

`vk/e464-issue-and-worksp`: reaffirm II (transition regressions), III/VI
(reuse archive and workspace synchronization paths), V (atomic remote workspace
and issue mutations), XII (queued acceptance), and XXI (project-scoped,
case-insensitive status naming). No new principle or version change is required.

`vk/e89d-debug-atlassian`: reaffirm II (OAuth reconnect regressions), III/VI
(reuse existing gateway persistence), and identity-preserving projections:
renaming a configured MCP identifier must not silently replace its bound OAuth
connection. No principle or version change is required.

## Review: vk/c817-aws-sso-sign-in

Applied `/speckit.constitution`: existing principles II, VI, VIII, and XI cover regression checks, reuse of worker home overlays, explicit credential sharing, and evidence-based availability. Credential files remain vendor-managed and must never enter logs or artifacts. No new principle is required.

## Review: vk/669e-mcp-blocks-progr

Applied `/speckit.constitution`: reaffirm II (regression evidence), VI (reuse existing lifecycle machinery), IX/XI (retain diagnostics without confusing their scope), XVIII/XXX (worker-backed terminal state and explicit indeterminacy), and XXIV (settings own MCP definitions). No new principle is required.

## Review: vk/603d-prevent-stuck-jo

Applied `/speckit.constitution`: this task is the evidence for the 0.32.0
extension of IX. The shipped `Monitor` denial and the `run_in_background`
parameter deny were both correct and both held; the agent reached the same
unbounded-wait effect through a plain foreground `until` loop and hung a turn
for roughly an hour. Reaffirm II (the contract is what the agent receives, so
regressions assert the delivered denial, not an internal predicate's variant),
III/VI (extend the existing `PreToolUse` chokepoint and the existing
`spawn_poller` replacement rather than adding a supervisor), and IX as extended:
the predicate must stay conservative — an unrecognised or ambiguous command
allows — because an over-broad deny breaks every Bash call.

## Review: vk/7b85-new-workspace-co

Applied `/speckit.constitution`: added principle XXXVII. Existing principles
cover part of this task — II (rendered-DOM regression coverage for a UI
surface), III/VI (smallest change, reuse the existing composer rather than new
plumbing), and IV (`packages/ui` owns the chat box's internal layout, so both
frontends are the blast radius) — but none of them stated the layout obligation
the report is about: a create-workspace config row that falls below the fold
inside a host that clips overflow. XXXVI governs which policy corrects scroll
position in a live view; it does not say the committing controls must be inside
the viewport at all. XXXVII fills that gap and gives the knowledge base's
`nested-flex-scroll-containment` and `responsive-flex-toolbars` findings an
enforceable home. Numeral XXXVII was unused before this change, on this branch and on `main`;
the pre-existing duplicate `XX` is untouched. At merge time `main` had also
claimed 0.32.0 for its extension of IX, so this change was restacked as 0.33.0
above it rather than replacing it.

## Review: vk/eaef-missing-issues

Applied `/speckit.constitution` and added principle XXXVIII. SWE-190 could not
be found from the Team board's search. The default "hide sub-issues" view filter
ran before the text search, so the lookup could never match it. II (test the
contract) and III (smallest change) apply as written. No existing principle said
that a view default must yield to an explicit lookup. Numeral XXXVIII was unused
on this branch and on `main`.

## Review: vk/3fb0-debug-why-vk-mes

Applied `/speckit.constitution`: added principle XXXIX. The task is a hang in
`GET /api/execution-processes/{id}/messages`, whose handler drains a normalized
log stream that only terminates when the execution does. Existing principles
touch the neighbourhood without covering it. XXXI governs reconstruction of
*immutable completed* history — single-flight, atomically materialized, bounded
— and explicitly reasons about finished executions; the endpoint hangs precisely
for running ones, which XXXI never addresses. XII requires one authoritative
owner for asynchronous handoffs, but this is a synchronous read, not a
producer/consumer claim. XXX requires execution UI to derive from authoritative
rehydratable snapshots, and XXXIV requires partial projections to degrade
deterministically — both describe what a consumer does with data that has
arrived, not the obligation of the read itself to return. IX's 0.32.0 extension
is the closest in spirit — it treats an unbounded foreground wait as a
hang-capable path to be bounded — but it is scoped to controls imposed on vendor
CLIs, not to this codebase's own request handlers.

XXXIX fills that gap and names the specific mechanism found here: a shared
pipeline whose live-subscriber stream was reused for a one-shot read, where the
`Finished` sentinel was discarded by a downstream filter, leaving termination to
depend on the broadcast sender being dropped at turn end. This principle was drafted as XXXVIII / 0.34.0; before merge `main` claimed
both for "Explicit lookups are not hidden by view defaults" (#322), so it was
restacked as XXXIX / 0.35.0 above it rather than replacing it. Numeral XXXIX was
unused on this branch and on `main` at that point; the pre-existing duplicate
`XX` is untouched.

## Review: vk/5f70-not-loading-chat

Applied `/speckit.constitution`: added principle XL. The chat panel spun forever
on mobile because `streamJsonPatchEntries` only settles on a `finished`
sentinel or a transport `error` event. The server closes cleanly (code 1000)
without `finished` when the log stream errors, and that close was ignored. The
initial history load awaits that promise, so its loading flag never cleared.
XXXIX already requires server reads to terminate; it does not cover the client
side, where a stream that has ended can still leave its waiter pending. XIX's
"live streams are bounded and self-correcting" governs retention and
resnapshotting, not settlement of a one-shot awaited read. XL fills that gap.
Numeral XL was unused on this branch and on `main`.

## Review: vk/5276-debug-unrecogniz

Applied `/speckit.constitution`: extended IX (0.37.0). The chat showed
`Unrecognized JSON message: {"cancellation_phase":"requested"}` because the
coordinator wrote worker `Structured` events that are not `LogMsg` values into
the execution's stdout, where the Claude parser classified them as unknown agent
events. IX already required unknown vendor events to degrade safely. It did not
say that the product's own metadata must stay out of the vendor stream. XI
(diagnostics are evidence) applies to the worker error variants, which must stay
visible as diagnostics rather than being dropped.

## Review: vk/4643-move-settings-to

Applied `/speckit.constitution`: added principle XLII (0.39.0). Settings was a
centered modal with a full-screen overlay that blocked the chat. No existing
principle covered whether an auxiliary surface may be modal. XXXVI and XXXVII
govern scroll and height inside a host, not whether a surface may cover its
neighbours. Numeral XLII was unused on this branch.

## Review: vk/4dac-filter-workspace

Applied `/speckit.constitution`: no amendment (version stays 0.39.0). The task
adds a user-set sidebar filter that hides workspaces by their linked issue's
status. The existing principles cover it:
- XXXIV: a workspace whose issue or status hasn't loaded stays visible. Hiding
  requires positive evidence.
- XXXV: status comes only from the workspace's own `issue_id`, joined via
  `local_workspace_id`.
- XXXVIII: this is a deliberate filter, so it still applies during search.
- III: it reuses the existing filter dialog, preference scratch and cached
  Electric shapes.
Status names rather than ids key the global preference, following the existing
`list_view_status_filter_name` convention. That is an established repository
pattern, not a new principle.

## Review: vk/b923-workspaces-loadi

Applied `/speckit.constitution`: added principle XLIII (0.40.0). On mobile the
Workspaces sidebar showed names but no metadata. The summaries endpoint waited
for diff stats on every workspace, which took up to 16.6 s over NFS. The client
fetch had no deadline, and React Query deduplicated each later poll onto a
request that never settled. XL covers awaited *streams* only, and XXXIX covers
reads that follow a live subject. Neither bounds a bulk request/response
enrichment endpoint, and neither requires deadlines on polled queries. XXXIV
(partial projections) still governs how the rows render while enrichment is
missing. Numeral XLIII was unused on this branch and on `main`.

## Review: vk/45a2-make-workspace-c

Applied `/speckit.constitution`: added principle XLIV (0.41.0). Phone chat
loads took 40 s to 2 min while every stream finished in under 120 ms on the
server. A workspace page opened about 29 WebSockets, including 10 history
sockets (each completed turn twice) and three copies of the session process
stream. Behind Cloudflare, each socket is a new handshake, and Safari connects
them one at a time. XL makes each awaited stream settle but says nothing about
how many there are or which transport a settled read should use. XLIII bounds
request/response enrichment, not sockets. XLIV fills that gap. Numeral XLIV was
unused on this branch and on `main`. The homelab constitution named by the
command template was not changed, because this project only manages the Vibe
Kanban repository.

## Review: vk/8b57-use-settings-git

Applied `/speckit.constitution`: added principle XLV (0.42.0). The VK
server's own `git push` and `gh` calls used the server process's ambient GitHub
credential, while agents used the per-owner org token from Settings. The
result was a 403 on `create_pr` for a repository the configured token could
write to. Some neighbouring principles touch this but none cover it:
- XXI requires errors to say *what* failed, but not which credential source
  was used.
- XXIV/XXIX make Settings the authority for MCP definitions only.
- XVII/XXIII cover redaction and snapshots for agent execution, not the
  server's own outbound calls.
Numeral XLV was unused on this branch and on `main` (which took XLIV for vk/45a2).

## Review: vk/9c15-stopped-job-look

Applied `/speckit.constitution`: refined XVIII (0.42.1, patch). A worker
restarted without a drain recovered its job as `interrupted`, but its
recovered journal restarted at the stale persisted `last_sequence + 1`, below
the coordinator's cursor. The tracker read each empty batch as "nothing new"
and the row stayed `Running` until a manual Stop. XVIII (replay gaps visible)
and XXX (recovery classifies every execution) already forbid the outcome. Only
the regression case was unnamed, so a clarifying sentence was enough and no
new principle was added. The homelab constitution named by the command
template was not changed, because this project only manages the Vibe Kanban
repository.

## Review: vk/9f5d-no-conversation

Applied `/speckit.constitution`: added principle XLVI (0.43.0). Workspace
`vk/d97a-build-daily-repo` failed every follow-up with `No conversation found
with session ID`, because Claude's default 30-day cleanup deleted its
transcript before homelab raised retention. XXV covers moving continuation
artifacts between nodes, and IX covers which stream VK may write to. Neither
says what an executor does once the artifact is gone. Codex already starts a
replacement thread, while Claude kept repeating a resume that could only
fail. XLVI makes the fallback a rule, keeps it fail-open and visible, and
keeps the `vk/6026-no-conversation` boundary against fabricating history.
Numeral XLVI was unused on this branch and on `main`. The homelab
constitution named by the command template was not changed, because this
project only manages the Vibe Kanban repository.

## Review: vk/e4ef-urls-always-clic

Applied `/speckit.constitution` and added principle XLVII (0.44.0). Agent
replies showed bare PR URLs as plain text, because the read-only Lexical
renderer only linked `[text](url)`, and `http://` links were disabled. No
principle covered link rendering. XLVII puts the scheme allow-list, read-only
detection and the round-trip into one rule. Main took XLV and XLVI while this
branch was open (vk/8b57, vk/9f5d), so the rule was renumbered on merge. The
homelab constitution named by the command template was not changed, because
this project only manages the Vibe Kanban repository.

## Review: vk/50df-chatgpt-custom-m

Applied `/speckit.constitution` and added principle XLIX (0.46.0). ChatGPT
custom connectors can authenticate only with OAuth, and no principle covered
VK acting as an authorization server. The homelab constitution got the
matching edge principle (148), because this task also changes the
`vibe.vasandani.dev` edge and Caddy routes, with the user's approval.

## Review: vk/2e22-disable-agent

Applied `/speckit.constitution` and added principle L (0.47.0). The user
wants unused agents gone from every agent picker. Built-in executors cannot
be deleted, and no principle said how hiding a choice should interact with
the current selection or with defaults. `disabled_models` already followed
these rules informally (wiki `model-picker-preferences`). L makes them
binding for agents and for any later picker preference. The homelab
constitution named by the command template was not changed, because this
project only manages the Vibe Kanban repository.

## Review: vk/16dc-default-pipeline

Applied `/speckit.constitution` and added principle LI (0.48.0). The New
Issue UI hard-coded the `basic` pipeline, and MCP `create_issue` attached
none, so the two paths disagreed and neither could be configured. LI makes
one resolver and its precedence binding for this and later creation
defaults. Collapsing the Pipeline card is governed by XXVI: the collapsed
header names the selected pipelines from the list the card already loads.
The card stays mounted because it owns the selection, not to label its
header. The homelab constitution named by the command template was not
changed, because this project only manages the Vibe Kanban repository.

## Review: vk/5b8a-vk-mcp-chat-logs

Applied `/speckit.constitution` and added principle LII (0.49.0). The user
wants any part of a session's chat log to be retrievable through the VK MCP,
filtered by date/time or keyword, and the existing readers only see the latest
turn. XXXI, XXXIX and XLIII already cover single-turn materialization,
termination and bulk budgets. No principle said how a read across many turns
must bound its cost or report a partial scan. The homelab constitution named
by the command template was not changed, because this project only manages
the Vibe Kanban repository.

## Review: vk/2b39-fix-mobile-ui

Applied `/speckit.constitution` and added principle LIII (0.50.0). On a phone,
the project list view let tag and relationship badges paint over the issue id
and clipped the age column. Titles shrank to an ellipsis because the metadata
cluster could not shrink. XXVI covers constrained header rows and XXXVI covers
scroll authority, but no principle said what a dense row gives up first. The
homelab constitution named by the command template was not changed, because
this project only manages the Vibe Kanban repository.

## Review: vk/dc99-show-left-drawer

Applied `/speckit.constitution` and added principle LIV (0.51.0). The left
workspaces drawer hid whenever a right panel opened on any window up to 2048px
wide. The width was read once, and the result was written into the persisted
`is_left_sidebar_visible` preference, so the drawer stayed hidden even after
the window grew. XLII and the Settings drawer page already do space math for
one surface, but no principle said that layout-driven hiding must be derived
from measured space and must not overwrite user intent. The homelab
constitution named by the command template was not changed, because this
project only manages the Vibe Kanban repository.

## Review: vk/76ab-debug-1password

Applied `/speckit.constitution` and added principle LV (0.52.0). An
execution start failed with "1Password lookup failed; check the reference,
service-account token, and vault permissions", which named neither the
variable nor the cause. The reference and token both read fine afterwards,
and the service account's shared 24-hour quota was the likely culprit. That
could not be confirmed, because `op`'s stderr was discarded. XLV covers
attributing *which credential* was used, but no principle said that resolver
failures must carry a classified cause. The homelab constitution named by the
command template was not changed, because this project only manages the
Vibe Kanban repository.

## Review: vk/f268-harden-cluster-w

Applied `/speckit.constitution` and added principle LVI (0.53.0). On think3, a
runaway `go build` inside the shared `jobs` cgroup drove the node, which has
no swap, into page-cache thrash. The next agent stuck in D-state before it
wrote any output, and its session could only be recovered with root access.
XVIII already requires worker evidence for terminal state, and XLI bounds
self-spawned work. No principle bounded a single execution's resources, said
that a thrashing node should stop admitting work, or said that an execution
which never started is reaped by its owner. The homelab constitution named
by the command template was not changed, because this project only manages
the Vibe Kanban repository. The worker unit's cgroup delegation in homelab
is deployment configuration for this service.

## Review: vk/77a2-session-step-tim

Applied `/speckit.constitution`: existing II, III, IX and XI govern this fix.
Event timestamps must remain evidence: process start and historical replay time
are not step occurrence time. Preserve source timestamps and stable entry
identity; test both live updates and historical reads. No new principle needed.

## Review: vk/e831-remember-filter

Applied `/speckit.constitution`: existing II (test the contract), III (reuse existing persistence), IV (both shared frontend consumers), and LI (one default resolver with explicit override precedence) govern this change. Remembered user choices must not become implicit site-wide defaults. No new principle or version amendment required.

## Review: vk/0773-debug-token-erro

Applied `/speckit.constitution`: existing II, III, VI and IX govern this fix.
Codex stderr normalization must reuse the existing refresh-failure classifier,
positively identify the vendor error, preserve unrelated output, and compact
only adjacent semantically equal failures. The screenshot's multiline logger
record is a required regression fixture. No new principle or version amendment
is required.

## Review: vk/5c0e-browser-scrolling

Applied `/speckit.constitution`: II, III, IV and VI govern this change. Extend the existing guarded action protocol with typed scrolling, preserve session/control-generation boundaries and verify both frontend consumers. No new principle needed.

## Review: vk/e252-deliver-issue-co

Applied `/speckit.constitution`. This task adds LVII (version 0.54.0).
XII and XXVIII already require a single owner and durable accepted work.
No principle said that content from another surface needs explicit intent,
a single target, attribution and a truthful delivery outcome before it can
resume an agent. Without one, a saved issue comment was reasonably taken
for a delivered one. V (read-only remote additions), XX (comment timestamps
on derived rows) and XXI (reuse `is_active_status_name`, `issue_url` and the
follow-up path) also govern this change. The homelab constitution named by
the command template was not changed, because this project manages only the
Vibe Kanban repository.

## Review: vk/37ef-fix-tables

Applied `/speckit.constitution`. This task adds LVIII (version 0.55.0).
XLVII covered links only; nothing said that rendered markdown must keep the
author's block structure, and the table transformer had silently stopped
detecting divider rows after a Lexical upgrade. II (test the contract) and
IV (`packages/ui` change affects both frontends) also govern this change.
The homelab constitution named by the command template was not changed,
because this project manages only the Vibe Kanban repository.

## Review: vk/5de6-background-jobs

Applied `/speckit.constitution`. II, III, IX, XII, XLI and LVII govern
tracked background subtasks: durable ownership before launch, bounded fanout
and depth, actionable replacement for unsupported CLI background work, and
exact parent targeting without implicit consent to revive stopped work.
Completion is an observed turn outcome, not proof of task success. Preserve
command poller behavior and reuse the existing durable delivery dispatcher.

## Review: vk/d068-collapse-matchin

Applied `/speckit.constitution`; no new principle is needed (version stays
0.55.0). III (generalise existing behaviour rather than duplicate it) governs
collapsing repeated same-name tool calls: extend the existing
`aggregateConsecutiveEntries` / `ChatAggregatedToolEntries` path instead of
adding a parallel grouping. II requires unit tests for the grouping rules;
IV applies because `web-core` changes reach both frontends. The homelab
constitution named by the command template was not changed, because this
project manages only the Vibe Kanban repository.

## Review: vk/e8d6-wake-ups-an-auto

Applied `/speckit.constitution`. II, V, VI, XI and XII govern this change:
reuse automatic archive admission and durable delivery; persist explicit user
intent and provenance; serialize scheduling and archive decisions; preserve
remote transaction boundaries. No new principle is required.

## Review: vk/f960-update-readme

Applied `/speckit.constitution`. I, II, III, VI and XIV govern this documentation
change: write plain, source-backed claims, define checkable acceptance criteria,
reuse focused guides, keep runtime behavior unchanged, and perform verification
from the fresh worktree. Application capabilities must be distinguished from
optional deployment configuration. No new principle or version change is needed.

## Review: vk/f6e2-support-github-a

Applied `/speckit.constitution`. Existing secret isolation, owner attribution,
fail-closed credential routing, and test-the-contract principles govern this
feature. Installation credentials must refresh at command time for long-running
agents, keep private keys out of agent environments, and preserve PAT behavior.
No new merge bypass authority is introduced. Use Vibe Kanban's constitution
and task feature directory; the workspace command's homelab prefix is a shared
pipeline default, not a request to change another project's governance.

## Review: vk/bab2-button-prompts

Applied `/speckit.constitution`. Existing principles II, III, IV and VI govern
this change: test visible actions and payloads, reuse the send pipeline, keep
issue resolution in web-core and presentation in ui. No new principle needed.

## Review: vk/0890-investigate-a-fo

Applied `/speckit.constitution`. II, VI, IX, XII and LVII require tested
session ownership, reuse of existing admission/queue machinery, truthful
process lifetime, and explicitly targeted communication. A starting coding
turn owns its session before asynchronous launch completes. Neither a terminal
DB status nor an empty queue alone proves its process has been reaped. Peer
names must not confer authority to message an unrelated workspace. No new
principle is required.

## Review: vk/2766-chng-category

Applied `/speckit.constitution`. Existing principles govern this feature:
XLV (the CHNG Jira and Hashmal credentials come from their own Settings
entry, are sent only to their stored URL, fail closed, and failures name the
service and credential source), LV (`op://` failures are classified, never
echoed), XL/XLIII (client reads carry deadlines), XLVI (continuing a Hashmal
session is a visibly fresh VK session seeded with an attributed transcript
excerpt, never fabricated vendor history), LVII (transcript text is framed
as attributed reference content, not instructions) and IV (rail presentation
in `@vibe/ui`, data and dialogs in web-core). No new principle needed. Use
Vibe Kanban's constitution and task feature directory; the workspace
command's homelab prefix is a shared pipeline default.

## Review: vk/e524-debug-stuck-sess

Applied `/speckit.constitution`: refined XXVIII (0.56.2). A UI follow-up
inserted a `running` execution row and its request was abandoned before
dispatch, so the row had no worker job, no process and no log. Stop then
failed without changing it, and the workspace stop route hid that failure
and answered 200. XXVIII already required accepted work to outlive its
request, but did not say who terminalises a state whose owner never
appeared, or what an explicit stop owes the user in that case. Also
governing: II (tests assert the stop outcome and the abandoned-start
outcome), III/VI (a drop guard and one new branch in the existing stop
path, not a sweeper or a new job framework), XI (a failed stop is logged at
`warn`), XV (a launched row keeps its boot-time work preservation), XVIII
and LVI (a row with a worker job is never terminalised from the
coordinator; the age bound applies only to a start that was never
dispatched and only on an explicit stop). Use Vibe Kanban's constitution
and task feature directory; the workspace command's homelab prefix is a
shared pipeline default.

## Review: vk/723d-don-t-run-auto-f

Applied `/speckit.constitution`. II, III, VI, IX and XLI govern this fix:
classify explicit credit/usage failure evidence in the existing consumer before
reserving capacity or performing remediation side effects; preserve diagnostic
text and ordinary failure behavior. No new principle is required.

## Review: vk/e273-automatic-expone

Applied `/speckit.constitution`: added LX (0.57.0). A Codex turn that ends
with "Selected model is at capacity" is recorded Completed and the session
waits for a human. XLI governs work that files issues or starts workspaces
and stays opt-in; no principle said when VK may continue a session a human
already started, what counts as evidence, or how such a retry yields to
newer work. Also governing: LVII (the retry is delivered through the shared
dispatcher at a recorded turn boundary, with launch evidence and the
uncertain-launch rule unchanged), XXVIII (the schedule is durable and
survives restart), XII (the supersession check runs under session
admission), XLI (a capacity failure is excluded from remediation), II (tests
cover detection, the schedule, chaining, idempotence and supersession) and
III/VI (one pure module, one consumer and two columns on the existing
wake-up table, not a new scheduler). Use Vibe Kanban's constitution and task
feature directory; the workspace command's homelab prefix is a shared
pipeline default.

## Review: vk/9784-auto-auth-renew

Applied `/speckit.constitution`. II, III, VI, IX and XII require tested OAuth
contracts, reuse of the gateway and reauth machinery, secret redaction,
independent authentication verification and serialized credential replacement.
Preserve owner/machine bindings and stable agent capabilities. Network failures
are not proof of expired credentials; human-required refusals remain distinct
from retryable failures. No new principle is needed. Task artifacts use
specs/vk/9784-auto-auth-renew; older task paths in command templates are stale.

## Review: vk/227e-scheduled-wake-u

Applied `/speckit.constitution`. Existing II, III, IV and XLIV govern this
repair: test externally started turns, reuse execution discovery and bounded
history reads, preserve both frontend consumers and scope stream lifetimes.
No new principle is needed. Stale task paths in command templates resolve to
this task's feature directory.

## Review: vk/a221-restore-opus-4-8

Applied `/speckit.constitution`. II, VI, IX and L govern restoring Opus 4.8 in
the Claude Code picker. The ordered catalog test is the contract. Capabilities
and the 1M context window come from the pinned 2.1.322 binary's catalog record,
not from the model name. The CLI pin and alias map stay untouched. A newly
advertised model must remain subject to the `disabled_models` display filter.
No new principle is needed. This command's template names
`homelab/.specify/memory/constitution.md`; that repo is outside this task, so
the Vibe Kanban constitution was reviewed instead. Task artifacts use
specs/vk/a221-restore-opus-4-8.

## Review: vk/d27d-automatically-re

II, VI, XII, XVIII, XXVIII and LX govern durable session recovery. VK must
preserve the original session and operation under one execution owner. Reuse
worker handoff and startup reconciliation. Require positive evidence before
retrying refused work or resuming an interrupted step, and surface uncertain
side effects for operator review. Bound retries, preserve their history across
restarts, and give stop and pause precedence over recovery. Event replay is
read-only with respect to execution. LX continues to govern transient provider
errors in agent turns. These existing principles cover the task.

## Review: vk/2b38-vas-1140-seriali

Applied `/speckit.constitution` and added LXI (0.58.0). The incident was 44
concurrent, untimed `git push` processes into `/srv/src/homelab`, each
started inline by a request, so no existing principle bounded vk's own
bookkeeping subprocesses. XV governs removing stale worktree registrations:
retain on indeterminate, use a mount guard, act per entry, and log at `info!`.
XXI governs naming the failure. XLIII and the coordinator-nfs-load
single-flight pattern govern keeping the work off the request path. LIX's hook
isolation still applies to the push.

## Review for vk/7b9b-table-readabilit

Principles II, III and IV govern this fix. Verify rendered table sizing in a
narrow pane and reuse the shared editor so both frontends benefit. The existing
principles cover this task.

## Review for vk/9cf3-multiple-hosts-f

Applied `/speckit.constitution` for local-first 1Password Connect reads: try
the Connect endpoint on the resolving host first, then the configured virtual
IP. No principle or version change is required; every existing principle is
preserved.

- XLV: both attempts use the same settings-owned token for the same target. An
  unreadable entry fails closed. Falling back to the VIP is an endpoint
  change, never an identity change. Tokens stay command-scoped and unlogged.
- LV: a failure names the env var or owner, the configuration input of each
  endpoint attempted (`VK_OP_CONNECT_LOCAL_HOST`, `OP_CONNECT_HOST`) and a fixed
  cause category for each, so a dead local endpoint, a dead VIP and both dead
  are distinguishable. Addresses, references, tokens and raw provider text are
  never named. `op read` reports several causes as one generic failure, so a
  cause category is a best-effort label, not a routing signal.
- XXIII: the coordinator resolves at launch and carries the result in the
  dispatch snapshot. Workers do not re-resolve with their own endpoint choice.
- XLIII: each attempt has its own deadline (the per-host timeout breakers in
  the project wiki), so the pair fits inside the caller's budget.
- XXI: GitHub owner tokens keep using the one shared resolver. Do not add a
  second fallback rule at that call site.
- II: tests cover local success, local failure with VIP recovery, and failure
  of both endpoints, and assert that no credential reaches logs or errors.
  Single-endpoint installs behave as before.

Bind the local endpoint to the VIP it replicates. The server process already
carries the operator-configured VIP as ambient `OP_CONNECT_HOST`. The local
attempt runs only when the credential's normalized host equals that ambient
value, so an organization token issued for another Connect server is never sent
to the operator's listener. The local address (`VK_OP_CONNECT_LOCAL_HOST`) comes
from the process environment only, never from organization input. Setting it
without an ambient VIP is a configuration error, not a silent fallback.

Retry on the VIP after any non-terminal local failure. `op read` collapses
connect errors, timeouts, rejected tokens and not-found items into one opaque
failure, so its output cannot tell a dead listener from a stale replica. A
local replica can lack an item or hold an outdated token while the VIP is
correct, so the VIP is authoritative. Only an invalid value (too large, NUL,
non-UTF-8) is terminal and skips the VIP and the service account. A bad token
costs a second rejected request at the VIP; the error then names both
endpoints. This replaces the earlier transport-only fallback rule.

### Task applicability review for 65aa

External PR discovery follows principles II, III, VI, XII and XLV. Test lifecycle outcomes, reuse the existing monitor, enforce unique ownership, and select credentials from the target repository.

## Review: vk/d069-astra-6-3

No principle changes. The GPT-6.3 Astra catalog refresh is governed by II (the
exact ordered catalog test is the contract), III/VI (extend the existing
discovery catalog and `ReasoningEffort` enum, no new plumbing), IX (efforts are
copied from the vendor's `model/list`, and unknown efforts in agent output
still decode through the protocol's `Custom` variant), L (no advertised model
is removed), and XXI. Under XXI, a picker that offers `persistent` needs a
consumer (`apply_overrides`) that accepts it. Otherwise the selection is
dropped silently. The deployed-CLI ship gate from the `vk/b1ec` review still
applies: Codex 0.171.0 rejects the model, so merging waits on an
operator-approved homelab Codex upgrade.

### XVII. Request paths never wait on worktree git work
Coordinator worktrees live on NFS, where every `lstat` is a round trip, so git work
scales with open clients unless it is shared and bounded. A request handler MUST NOT
await git/NFS-bound computation: it reads cached state, reports it as stale when
unsure, and enqueues the refresh. Refreshes are driven by events that write to a
worktree (process start/exit, VK git operations, target-ref moves) and by a cheap
stat fingerprint, never by a bare timer; they are single-flight per workspace, bounded
in concurrency process-wide, and invalidation always beats an in-flight result.
Direct safety checks (e.g. archive cleanliness) keep calling git directly.

A worker may supply counts with terminal evidence. Accept them only for the
current workspace generation. Missing counts must leave the bounded refresh
path available and must never change the recorded execution outcome.

## Review for vk/ee9d-support-queue-or

Applied `/speckit.constitution`. II, III, IV, XII and XVIII cover this
feature. Test both delivery choices in the shared composer. Keep the
interruption scoped to the selected execution and require confirmed
settlement before submitting a replacement turn. Existing principles suffice.

## Review for vk/6169-stop-and-workspa

II, VI, XII, XV and XXVIII govern interrupted launches. An undispatched
worker turn can end under the existing conditional write. A local spawn may
precede its process group record, so preserve that uncertainty. Restart must
have exactly one consumer even when the turn has no exit monitor. Existing
principles cover this change.

## VAS-1458 applicability review

Apply II, VI, XXXIV, XXXV and the request-path git rule to live summaries.
An enrichment may update only its own workspace in the current host and
list. The workspace remains usable without enrichment. A later snapshot
must repair a missed push, and an older snapshot must not undo a newer one.
