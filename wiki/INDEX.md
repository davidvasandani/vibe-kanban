# Project Knowledge Base

Distilled, reusable knowledge about this codebase, written by and for task
agents (and humans). Each page covers one topic and lists the task ids that
contributed to it.

## Conventions

- One topic per page, kebab-case filename, `# Title` heading.
- Every page ends with a `## Contributed by` section listing task ids
  (e.g. `vk/de6e-improve-column-s`) so knowledge can be traced to its task.
- Update an existing page rather than creating a near-duplicate; add your
  task id when you do.
- Keep this index in sync: one line per page.
- Record only knowledge that is reusable beyond the task that produced it —
  architecture decisions, non-obvious gotchas, rejected alternatives and why.
  Plain code structure belongs in `CLAUDE.md`/`AGENTS.md`, not here.

## Pages
- [release-gated-done.md](release-gated-done.md) — Issues reach Done when a live release contains their PRs: own-release.json identity + settle period, GitHub-compare ancestry bound to the verified sha, release holds that respect `skip_issue_sync`, Cancelled preservation, issue-lock discipline (NO KEY UPDATE, single read, lock-then-delete) and the full-schema remote test helper (`vk/931f-mark-an-issue-do`).
- [Assistant date localization](assistant-date-localization.md) covers timestamp provenance and read-only Markdown conversion (`vk/d1ed-convert-utc-to-b`).

- [mcp-gateway-reauth.md](mcp-gateway-reauth.md) — Stable agent capabilities, upstream OAuth renewal, bounded auth probes, proactive expiry handling, browser callback lifetime and scoped refusals (`vk/9784-auto-auth-renew`).

- [capacity-backoff.md](capacity-backoff.md) — Automatic retry with exponential backoff after a provider capacity error: why the turn is recorded Completed, evidence from the trailing error entry, waiting for the live log store to settle, a system-owned wake-up insert (own budget, no unarchive, unique per failed turn), attempt chaining through the delivery row, and supersession checked under session admission (`vk/e273-automatic-expone`).
- [preview-lease-trusted-sources.md](preview-lease-trusted-sources.md) — Opening a public preview lease from a trusted network without the capability: `CF-Connecting-IP` believed only from a loopback tunnel peer, connect info on the preview listener, shared authorization tail, bounded CIDRs, `direct_url`, and the forgery and reverse-proxy caveats (`vk/c5fe-preview-leases-l`).
- [chng-category-and-hashmal.md](chng-category-and-hashmal.md) — CHNG rail item, Settings → CHNG token storage bound to its URL, Hashmal's read-only MCP lookup, and continuing another host's session by seeding the prompt (`vk/2766-chng-category`).

- [issue-workspace-lifecycle.md](issue-workspace-lifecycle.md) — Durable archive intent, explicit-unarchive acknowledgement, protected-workspace retries, preserving Done during activity, and externally opened PR discovery (`VAS-892`, `VAS-910`, `65aa`).

- [conversation-entry-aggregation.md](conversation-entry-aggregation.md) — How chat entries collapse into thinking/diff/tool groups, same-name MCP tool runs, never grouping pending approvals, and why to extend `AGGREGATED_GROUP` rather than add a group type (`vk/d068-collapse-matchin`).

- [durable-session-wakeups.md](durable-session-wakeups.md) — Timed and condition-based continuation, atomic scheduling after archive, paired origin forwarding, restart admission, cancellation and receipt safety, plus terminal-first chat discovery and failed-fetch recovery (`vk/5ae4-pollers-add-a-ti`, `VAS-910`, `vk/227e-scheduled-wake-u`).

- [tracked-background-subtasks.md](tracked-background-subtasks.md) — Durable child workspaces, exact parent continuation, launch-failure boundaries, replay identity and delegation limits (`vk/5de6-background-jobs`).

- [browser-verification-handoff.md](browser-verification-handoff.md) — Hosted verification limits, origin-only local handoff, session continuity, sanitized diagnostics and provider test-key coverage (`vk/aa2f-fix-cloudflare-v`).

- [1password-reference-resolution.md](1password-reference-resolution.md) — How `op://` org Env Vars and owner tokens are resolved and under which token, how failures are classified (rate-limited, token rejected, not found, unknown) and why stderr is never shown, the echoed-name and pipe-deadlock gotchas, and a no-secret debugging recipe that includes the shared 1,000-request/24 h service-account quota (`vk/76ab-debug-1password`); why the coordinator's own `op://` org-token lookups had no credential (env-unset guard) and the file-based `VK_SERVER_OP_*_FILE` fix (`vk/7561-investigate-vibe`). Local replica selection, worker bootstrap, VIP recovery and gateway credential pairs (`vk/9cf3-multiple-hosts-f`).

- [aws-sso-agent-state.md](aws-sso-agent-state.md) — Shared AWS state, scoped homes, profile selection, host-versus-agent availability evidence, and bounded authentication probes. Lazy admission prevents same-batch queue expiry; executable discovery is shared per refresh. Final deployed check: 31/31 authenticated, plus successful agent CLI and Node SDK default-provider authentication.

- [unattended-reauth.md](unattended-reauth.md) — Re-authenticating AWS SSO,
  the Entra CLIs, acli and sgsc backends with no human
  (`vk/ba8f-auth-auth`). Covers server-defined canonical targets, detached
  runs with cheap registry polling, and the shared-account refusal latch
  with its check/attempt/latch lock. Explains why refusals must be
  normalised from every error path, why credentials go only to Entra
  origins, and why probes need auth-error evidence rather than exit codes.
  Also covers the browser session and profile-lock hazards and the
  stale-response rules for the Settings card.

- [mcp-pr-tools-and-connection-notices.md](mcp-pr-tools-and-connection-notices.md) — Why a Claude "failed to connect" notice can name a shadowing project `.mcp.json` duplicate rather than the working VK server (same-name replacement, ancestor loading, `disabledMcpjsonServers`); reading CI without the Checks permission (per-source coverage, truncation, superseded runs, pass-by-allowlist, two-witness merge gate); safe SHA-guarded merge, fork-aware encoded branch deletion, remote-aware PR resolution and endpoint-routed `gh api` credentials (`vk/53bc-agents-fall-back`); untracked side PRs, the `blocked`-only admin gate with a deployment allowlist, `vk_reported`/`error_kind` and a ladder limited to what refresh/restart can fix (`vk/7561-investigate-vibe`).

- [embedded-mcp-oauth-server.md](embedded-mcp-oauth-server.md) — VK as the
  OAuth 2.1 server for OAuth-only MCP clients (ChatGPT connectors): opt-in
  issuer, verify endpoint for reverse-proxy `forward_auth`, opaque hashed
  tokens, explicit `now`. Treat a lost concurrent code exchange as a replay,
  enforce caps inside the INSERT, and keep `form-action` out of the consent
  CSP (`vk/50df-chatgpt-custom-m`).

- [mcp-oauth-connection-identity.md](mcp-oauth-connection-identity.md) — Preserve owner-bound gateway identity across identifier changes and both OAuth completion paths.

- [issue-comment-delivery.md](issue-comment-delivery.md) — Routing issue
  comments to linked agent sessions through one UI/MCP path with explicit
  note/reply intent and a single target. Covers why a turn boundary must be
  recorded by `finalize_task` (never guessed from elapsed time), why an
  execution row is not launch evidence (`pgid` / accepted worker job / agent
  session id; unconfirmed worker launches are uncertain), resolve-before-
  insert, pre-launch snapshots, loop guards, and conversation-row placement
  (`vk/e252-deliver-issue-co`). Includes turn-bound replies, competing
  wakeups and mixed-version rollout (`VAS-1435`, `vk/ead6-set-up-qm-as-one`).

- [issue-workspace-advisory.md](issue-workspace-advisory.md) — Exact issue matching, sibling-scoped evidence, dismissible creation warnings, collapsed active counts and host-safe navigation.

- [preview-app-url-persistence.md](preview-app-url-persistence.md) — Embedded
  preview origins and in-app routes are separate authorities: persist only the
  transport-clean path/query/hash, restore it at iframe lifecycle boundaries,
  scope navigation by workspace, and serialize complete scratch writes against
  acknowledged versions so live navigation never reloads or loops.
- [executor-model-catalogs.md](executor-model-catalogs.md) — Executor
  discovery is the authoritative source for model pickers. Verify current IDs
  and reasoning boundaries against provider sources, keep Default implicit,
  test exact ordered catalogs, and keep catalog refreshes separate from managed
  CLI upgrades. Codex's target is the current selector: the backend gates
  `model/list` and model acceptance by CLI `client_version`, so read the latest
  CLI's list and smoke-test new IDs on the deployed CLI before shipping. New
  efforts (6.3 Astra's `persistent`) need a `ReasoningEffort` variant, a rank
  and the model's default. `turn/start`'s collaboration mode replaces thread
  settings, so it must repeat the resolved effort; until `vk/d069` every turn
  ran at the model default. Claude upgrades must align the npm launcher, catalog and
  context mapping. Advertise versioned IDs only, and resolve legacy aliases
  through `model_aliases` read from the pinned binary. A CLI bump can move
  several aliases at once (2.1.322: `fable`/`sonnet`/`haiku` → Fable 5.2,
  Sonnet 5.5, Haiku 5.5). Diff the whole table, advertise every alias target,
  and derive effort and 1M support from the binary's capability records.
  Catalog rebuilds must carry over models the binary still lists (Opus 4.8
  was dropped and restored). A `claude-opus-4-8` 404 after
  `model_refusal_fallback` is the CLI's own refusal retry, not the picker.
- [model-picker-preferences.md](model-picker-preferences.md) — Per-agent
  picker preferences on `ExecutorProfile` (serde, merge, reserved keys).
  Hiding keeps the selection visible. Invalidate `['user-system']` so stale
  chat copies cannot overwrite a save. Settings discovery follows the settings
  host, and touch pickers must not autofocus inputs.
- [agent-picker-visibility.md](agent-picker-visibility.md) — Disabling
  agents is a per-host `ExecutorProfile.disabled` display flag, not access
  control. One resolver (`disabledAgents.ts`) keeps the current value visible,
  never strands a picker, skips disabled agents only in implicit fallbacks,
  and guards the default/last agent against unsaved state. Includes the
  picker inventory and the `settings.agents.availability` i18n key trap
  (`vk/2e22-disable-agent`).
- [host-env-sensitive-tests.md](host-env-sensitive-tests.md) — The Slack
  `shared_mcp_config` tests and the worker GitHub-routing test fail only on
  the agent host because of real `VIBE_KANBAN_SLACK_MCP_URL` and
  `GIT_CONFIG_*`/`VK_GITHUB_PAT_*` variables. Re-run with them unset before
  blaming a diff. Also covers foreground-only test runs in VK turns
  (`vk/2e22-disable-agent`).
- [browser-title-selection.md](browser-title-selection.md) — Browser-tab titles
  select one meaningful label from an ordered fallback chain, trim metadata
  whitespace, use product branding only as the empty-state fallback, and remain
  separate from visible breadcrumb identity.
- [browser-session-control-arbiter.md](browser-session-control-arbiter.md) —
  Touch/wheel scrolling, fractional deltas, bounded queues and gesture lifecycle (`vk/5c0e-browser-scrolling`);
  Mobile keyboard gesture focus, composition, plain-text clipboard fallbacks
  and control-scoped async results (`vk/5c0e-vk-browser`), plus
  Workspace browser sessions with shared human/agent control: the
  three-lock concurrency shape (control mutex / command gate / Arc'd driver
  handle), lease+generation arbitration with invalidate-never-replay,
  in-flight idempotency reservation (typed cached errors, owner-drop
  cleanup), the serde_json `preserve_order` × internally-tagged-f64 gotcha,
  typed errors through the single-message ApiError channel, event-driven
  lease cleanup with TTL backstop, and the CDP driver seam
  (`BROWSER_UNAVAILABLE` degradation, fire-and-forget screencast acks).
- [bundled-file-seed-manifests.md](bundled-file-seed-manifests.md) —
  Incrementally delivering new user-editable bundled defaults without
  resurrecting deletions or overwriting edits: seen-filename manifests, explicit
  legacy baselines, commit-last reconciliation, cross-platform atomic replace,
  and failure/concurrency tests.
- [managed-cli-tool-catalog.md](managed-cli-tool-catalog.md) — How to extend
  the app-managed CLI catalog: stable wire ids, complete catalog registration,
  immutable artifact URLs and SHA-256 pins, per-platform archive executable
  paths, generated TypeScript types, generic route/UI behavior, focused
  validation, and host-first PATH propagation across local and clustered
  workspace process boundaries.
- [claude-missing-transcript-fallback.md](claude-missing-transcript-fallback.md) — When Claude's private transcript is gone, a follow-up starts a visible fresh session instead of failing forever with `No conversation found`. Covers the fail-open probe across all `projects/*` folders (vendor scope verified on 2.1.281, re-verified on 2.1.322), resolving from the execution env, the stderr notice channel (IX) and why history is never seeded (`vk/9f5d-no-conversation`).
- [agent-process-lifecycle.md](agent-process-lifecycle.md) — How a coding-agent
  turn ends at the process level: the one-turn-one-`ExecutionProcess` identity
  chain, the implicit app-server marker (`exit_signal: Some` vs `None`, distinct
  from `is_persistent()`), why process liveness is turn evidence only for
  natural-exit executors, the exit monitor's **two** kill points (exit-signal
  `killpg` + tail `start_kill`/`kill_on_drop`), the 250ms OS-exit-watcher
  poll-loop gotcha, why teardown skips `Completed` executions (warm-process
  trap), the pgid re-adoption substrate, the keep-warm enablement order, **and
  the Phase-2 warm registry** — the async `base_url` surfacing over a oneshot,
  park-before-finalization + insert-before-remove, `Arc::try_unwrap` ownership
  (and why the idle sweep must not clone child handles), generation-conditional
  reap, the env gate, the Codex/ACP Phase-3 decisions, and why cleanup-skip early
  finalization must dispatch queued follow-ups before setting its finalized
  guard. Session admission/finalization, worker live-child exclusion, Claude
  native peer isolation and stable VK identity (`vk/0890-investigate-a-fo`).
  Abandoned starts: a `Running` row with no worker job, child or `pgid`, how
  to recognise it, the start guard, the in-memory launch boundary that makes
  stop and launch exclusive, and why durable evidence alone cannot
  (`vk/e524-debug-stuck-sess`). Worker launch cancellation, local spawn
  uncertainty, conditional Stop and the workspace restart queue when no exit
  monitor exists (`vk/6169-stop-and-workspa`).
- [vk-pollers.md](vk-pollers.md) — Replacing each agent CLI's in-turn background
  poller with a VK-owned one: why a poller is deliberately a background helper
  (migration-free `Option<PollerSpec>`, one shared concurrency budget), why
  denying tool *names* is insufficient when the vendor's real path runs through a
  **parameter** (`Bash(run_in_background)` plus an undeniable `Read` on the
  output file), the verify-the-executing-artifact rule (the Claude npm package is
  a stub whose `sdk-tools.d.ts` lists schema titles rather than wire tool names;
  Codex config keys fail open and so are pinned by test), Grok's evidenced
  no-op, Claude's resettable post-result hook quiescence window and fail-loud
  response delivery, the `exit N`-in-a-subshell trap that would silently
  swallow tick failures, and the drawer summary that rides a stream the layout
  already had; workspace-wide Polling classification through the existing bulk
  summary, approval/run precedence, and why dropped history still counts as live;
  required stopping rules, portable process-group deadlines, and scratch cleanup
  before forced termination (`vk/bd71-require-all-poll`); and why a control must
  bound the *effect* rather than a name — the tool-name and `run_in_background`
  denials both held while a plain foreground `until … sleep` loop hung a turn for
  an hour, plus the `BASH_*_TIMEOUT_MS` clamp that makes lowering the maximum
  alone silently inert, and why a deny predicate on `Bash` is mostly
  false-positive engineering (`vk/603d-prevent-stuck-jo`).
- [codex-credential-refresh.md](codex-credential-refresh.md) — Why concurrent
  `codex app-server` processes sharing one ChatGPT `auth.json` hit "refresh token
  already used" (rotating single-use refresh tokens + Codex's guarded reload but
  **no cross-process lock**), and the serialized up-front refresh that fixes it:
  a JWT-expiry gate mirroring Codex's 5-min window, a per-path in-process async
  mutex + `fd-lock`/`flock` on the shared `auth.json` inode (non-blocking
  `try_write` poll), `get_account(refresh_token=true)` to drive Codex's guarded
  refresh once, the shared-inode + lock-order invariants, fail-safe fallbacks,
  and the rejected alternatives (external-auth bridge, blind retry). Plus
  copy-holders whose refresh token is blank by design: Codex's in-turn 401
  recovery is the fatal path, the deployment's `CODEX_REFRESH_TOKEN_URL_OVERRIDE`
  endpoint serves the owner's current token, and VK skips doomed pre-turn
  refreshes and renders refresh failures as `SetupRequired`. Raw stderr refresh
  failures use timestamp-aware record framing, string-aware JSON completion,
  post-accumulation ANSI stripping, sanitized interim output, and adjacency- and
  reason-bounded compaction so unrelated diagnostics remain visible
  (`vk/82c6-vk-error-when-us`, `vk/6c79-codex-auth-error`,
  `vk/0773-debug-token-erro`).
- [slack-shortcut-ai-summarization.md](slack-shortcut-ai-summarization.md) —
  Optional AI thread summarization for the Slack "Create issue from message"
  shortcut: the ack-fast/enrich-later shape (all slow work in the post-ack
  spawned task, `views.open` returns the view id, single `views.update` swap),
  the mid-edit race + "✨ Summarizing…" hint mitigation, the outbound LLM call
  (raw reqwest, Jira-style HTTP-status errors not Slack's `ok` envelope,
  `output_config.format` for `{title,description}`, `maxLength` unsupported →
  prompt+post-truncate), degrade-to-mechanical on every failure, write-only
  encrypted key + no-key/transcript-in-logs hygiene, the all-three effective
  gate, and the non-retroactive `*:history` scopes needing a re-install.
- [external-connector-sync.md](external-connector-sync.md) — Connecting the
  remote server to an outside system (shipped for Jira): why connectors live
  in `crates/remote` (not the local SQLite model), the stored-credential
  destination-pinning rule (atomic with the write, or TOCTOU reopens it),
  lease-token pass claiming, echo-free per-field 3-way merge with
  same-transaction snapshots + post-write re-read, config-cascade link
  deletion, and Jira API / prepare-db / single-user-E2E gotchas.
- [electric-sync-fallback.md](electric-sync-fallback.md) — Client Electric
  hybrid sync + REST fallback: Electric-first-then-fallback architecture, the
  error/recovery callback chain to the navbar banner, why the readiness timeout
  must fall back silently ("falling back is recovery, not an error"), and the
  stable-callback / caching / testing gotchas.
- [new-issue-pipeline-defaults.md](new-issue-pipeline-defaults.md) — Which pipelines new issues start with (UI and MCP `create_issue`). Defaults are stored per machine in `Config.new_issue_pipelines`, because pipeline ids are per-machine files; cloud columns and TOML flags were rejected. One pure resolver serves both paths (project, then org, then machine). A present-but-empty override means none, MCP `[]` is honoured, and missing ids are skipped. Covers the async-seeding gotchas: wait on `null`, disable the controls, block Create, host-scoped query keys. Also covers the whole-object settings saves and the collapsed-by-default card (`vk/16dc-default-pipeline`).
- [task-pipeline-block.md](task-pipeline-block.md) — Per-task pipelines as
  a generated `## Pipeline` block in the issue description: the
  compose/parse round-trip contract, why under-recognizing the selection is
  destructive on recompose (duplicate names scored by block stages, greedy
  heading segmentation), the strict-regex rule for the destructive legacy
  strip path, uncontrolled seeding + remount-by-key, incremental tick
  adjustment on toggle (never a selection-watching reseed effect), and the
  edit-mode "Update Issue" apply rules (cancel debounce, latest-description
  ref, pending-attachments guard).
- [create-mode-repo-branch-defaulting.md](create-mode-repo-branch-defaulting.md)
  — How the create-issue screen ("Which repositories…") picks a repo's target
  branch: the single `addRepoWithBranchSelection` seam (vs the separate
  "Change branch" modal path), the `resolveDefaultBranch` fallback order
  (configured default → `origin/main` → `origin/master` → current → first),
  and the gotchas — remote-prefixed branch names (`origin/main`, not `main`),
  `get_all_branches` sorting current-first (so `branches[0]` ≠ mainline),
  NULL-at-registration `default_target_branch`, and the dormant importer-less
  `useRepoBranchSelection`/`RepoBranchSelector` stack with divergent defaults —
  plus the contract this places on every *backend* consumer of `target_branch`:
  resolve local-then-remote, never normalise the prefix away.
- [kanban-issue-panel-sections.md](kanban-issue-panel-sections.md) — The
  issue detail/create panel (`KanbanIssuePanel.tsx`): section order is owned
  by the `packages/ui` component (containers only supply render props), the
  edit-mode section guard, the one-separator border convention (flip
  `border-t`/`border-b` when moving a section across the title/description
  block), the rendered-DOM order-test recipe incl. the
  `NODE_ENV=production` act() gotcha, and how an external-connector link
  (Jira badge) is surfaced identically on the card and the panel header (one
  `JiraBadge` + `jiraLink` data prop + `getJiraLinkForIssue` lookup).
- [workspace-sidebar-filtering.md](workspace-sidebar-filtering.md) — The one pure `filterSidebarWorkspaces` pipeline for the active and archived lists. Joining local workspaces to remote issue status through `local_workspace_id`. Need-gated per-project shape subscriptions, fail-open hiding and the `__no_issue__` sentinel. Global name-keyed hide lists. The typed Rust scratch silently drops frontend-only preference fields. web-core is now covered by repo lint (`vk/848f-lint-packages-we`), and the i18n duplicate check fails spuriously without `diff`.
- [kanban-board-filtering.md](kanban-board-filtering.md) — The single Also covers per-user remembered filters, explicit personal/site defaults, browser-versus-server storage and transient-search inheritance (`vk/e831-remember-filter`).
  `filterKanbanIssues` pipeline and its stage order, why view defaults (Team
  view hides sub-issues) must yield to an explicit search while deliberate
  filters still apply, and pairing absence assertions with positive cases
  (`vk/eaef-missing-issues`).
- [kanban-items-state-and-activity-grouping.md](kanban-items-state-and-activity-grouping.md)
  — The `items` array ↔ drag-and-drop index/sort_order contract, the
  `isSyncingRef` rebuild-swallowing gotcha, the In progress Active/Waiting
  split, preference-gated vs semantic workspace signals, name-based
  "In progress" identification.
- [mobile-issue-list-rows.md](mobile-issue-list-rows.md) — Why list rows
  overlapped on phones (`shrink-0` clusters in a `justify-between` row), the
  two-line mobile row behind `isMobile`, keeping the avatar outside the
  clipped badge box, and rendering real `ui` components at 390px via SSR,
  real Tailwind and Nix Chromium (`vk/2b39-fix-mobile-ui`).
- [mobile-kanban-scrolling.md](mobile-kanban-scrolling.md) — Mobile kanban
  board scroll/snap architecture: nested single-axis scrollers, the
  `overflow-y` → `overflow-x` promotion gotcha, gesture routing, history of
  fixes.
- [self-hosted-deployment.md](self-hosted-deployment.md) — Versioned-release
  deploy contract (`VK_RELEASES_DIR`), why services must not run from the
  source checkout, deploy-loop invariants (reconciler over edge triggers,
  health-gated rollback, paging), one-source artifact identity (`sha` plus an
  optional build/publish timestamp surfaced through `/api/info`), health
  endpoints, rejected alternatives.
- [project-context-map.md](project-context-map.md) — Giving a spawned issue its
  scope in a monorepo: a machine-readable `project-context.json` mapping service
  → source path → governing IaC (JSON+jq not YAML, empty-list = no IaC, single
  source of truth via a docs pointer), and the CI path-existence check plus the
  false-pass gotchas reviewers exploit (empty-path skip, pipe-subshell exit
  code, additionalProperties parity at every level).
- [appbar-rail-and-org-tiles.md](appbar-rail-and-org-tiles.md) — The left
  AppBar rail: its slots/sections, the reusable icon-tile recipe (40×40,
  initials, inline-`hsl` active state, right tooltip), and the in-rail org
  switcher (`AppBarOrgTile`) — client-derived org color (no `color` field),
  persisted expand state (`useOrgRailStore`), and two component gotchas
  (optional-controlled state needs an internal fallback; don't render a
  no-op `<button>` — use a non-interactive tile).
- [workspace-navbar-breadcrumbs.md](workspace-navbar-breadcrumbs.md) — How
  workspace breadcrumbs preserve linked issue identity across asynchronous
  shape states: relationship truth vs loaded rows, cross-shape cursor races,
  authoritative issue-detail fallback, `simple_id` vs UUID, the
  none/loading/resolved/unavailable state model, and the pure-builder testing
  seam.
- [workspace-carousel-view.md](workspace-carousel-view.md) — Rendering N
  live workspace chats at once (the carousel view): the prop-driven chat
  stack (`ExecutionProcessesProvider` + `WorkspacesMainContainer`, no
  per-instance `WorkspaceProvider` — markSeen-on-mount / global diff-store /
  websocket hazards), the chat-editor-autofocus gotcha (focus is not a user
  signal; key markSeen and order-freeze off pointer/keydown), the
  starvation-safe debounced re-sort, needs-feedback tiering incl.
  `interrupted`, and per-column error boundaries.
- [workspace-context-bar-responsive-visibility.md](workspace-context-bar-responsive-visibility.md)
  — Why the floating workspace context bar is desktop-only, how responsive
  layout state and physical-device detection combine as a visibility truth
  table, and where to keep the policy without changing desktop drag/snap
  behavior or the presentational UI component.
- [flexible-collapsible-panel-stacks.md](flexible-collapsible-panel-stacks.md)
  — How bounded vertical panel stacks let expanded collapsibles share remaining
  height: expansion-owned flex participation, the complete `min-h-0` chain,
  content-scroll ownership, the outer short-window header-scroll fallback, and
  desktop-only fixed chrome in a drawer component also reused on mobile; plus
  discoverable mobile access, stable persisted tab identifiers, truthful button
  semantics, and route-owned availability during async workspace loading.
- [left-drawer-space-fit.md](left-drawer-space-fit.md) — The workspaces drawer shows while it fits: a measured `ResizeObserver` fit rule over the rendered panels, a derived `selectIsLeftSidebarShown` shared by the layout, the hover reopen tag and the toggle action, and a transient show-anyway override. It never writes layout decisions into the persisted `is_left_sidebar_visible`; the old `isWideScreen()` collapse did, and it outlived resizes and reloads (`vk/dc99-show-left-drawer`).
- [settings-drawer.md](settings-drawer.md) — Settings as a docked non-modal
  right drawer: keep the nice-modal API, app shells reserve the width, a sheet
  fallback below 1240px, the workspace right sidebar hides, toggle and close
  routing through the unsaved-changes guard, requestId-stamped deep links, and
  the z-index and Escape rules (`vk/4643-move-settings-to`).
- [workspace-creation-reliability.md](workspace-creation-reliability.md) —
  Repository-ID admin queue identity, bounded pre-operation lease contention
  waits, cancellation and fencing limits, original-code regression proof, and
  distinguishing rejected placement transitions from SQL failures; durable creation
  phase evidence, terminal-state precedence, host-scoped progress polling, and
  truthful unknown/legacy presentation (`vk/855b-show-the-steps-w`). Includes branch collision recovery, retained refs, and orphan cleanup (`vk/8733-debug-workspace`).
- [global-search.md](global-search.md) — Search across remote metadata and host
  conversations: authorization, issue-ID identity/routing, relay targeting,
  deadline isolation, Unicode matching, historical session navigation and
  organization redirect coordination.
- [awaited-stream-settlement.md](awaited-stream-settlement.md) — An awaited
  log read must settle exactly once: a close is never completion, only
  settled-history reads get a deadline, and a failed turn degrades the chat
  instead of blocking it. Includes a debugging recipe for a chat spinner that
  never clears (direct coordinator access, phone-width iframe reproduction,
  NFS I/O-wait signature) (`vk/5f70-not-loading-chat`). Each WebSocket is a
  new handshake through Cloudflare, and Safari connects them one at a time,
  so history goes over HTTP with a `complete` flag. Identical streams share
  one socket, settled turns are fetched once per scope, and hidden mobile
  panels wait for the chat (`vk/45a2-make-workspace-c`).
- [auto-error-remediation.md](auto-error-remediation.md) — Manual Force Refresh investigations, workspace deduplication, restart recovery and self-spawned
  agent work: trigger at `finalize_task` and hand off over a broadcast
  channel. Subscribe before boot resumes agents. Reserve guard slots before
  I/O. The durable `Auto-fix: ` recursion guard. Fail closed on missing
  pipelines. Deployed pipelines differ from bundled ones, so a merge stage is
  guaranteed explicitly. `updateDraft`'s lodash merge cannot shrink arrays.
  Active similar issues are reused through a one-snapshot, fail-closed lookup
  with every id form normalized to one placeholder (`vk/7e4f-auto-error-remed`).
  Credit/usage errors are excluded before reservation and remote side effects;
  classify full error evidence and preserve Claude failed-result diagnostics
  (`vk/723d-don-t-run-auto-f`). Claude's `5-hour` window limit is matched by an
  explicit qualifier list, never "any word" (`vk/e0b5-auto-fix-persist`).
- [source-checkout-mirror.md](source-checkout-mirror.md) — The clustered
  workspace's courtesy branch copy in `/srv/src/<repo>`. Single-flight per
  branch, never on the request path, git-free when in sync. Every git child is
  bounded; process groups are killed while still pinned and fenced until they
  exit (never signalled after reaping). Visible, backed-off failures with a
  retry gate. Worktree-registration evidence rules: re-linked is retirable,
  missing needs deletion or device evidence, never `git worktree prune`,
  snapshot the index and move the entry aside. Readers of the copy (branch
  status, direct merge) must not trust it. Includes the pinned merge sequence
  (`vk/2b38-vas-1140-seriali`).
- [coordinator-nfs-load.md](coordinator-nfs-load.md) — Diagnosing coordinator
  load from NFS waits (io PSI and `procs_blocked` miss it, so count D-state
  threads). Root cause was per-client summaries git sweeps. Bulk worktree scans
  go through a shared single-flight, tiered-TTL, generation-invalidated cache
  whose leader task owns the lock and permit past cancellation
  (`vk/78a5-analyze-and-redu`). The summaries response is also bounded by a
  request-wide 3 s budget, using `get_within` with a last-known fallback, so
  cheap metadata never waits on git (`vk/b923-workspaces-loadi`). Superseded
  for the request path: `/summaries` now only reads the cache and queues refreshes on a
  2-worker prioritized queue driven by events (process start/exit, VK git ops) and a
  stat fingerprint, with a pure `decide()` policy and a 6 h safety TTL
  (`vk/86c6-vas-1352-event-d`).
- [worker-execution-hardening.md](worker-execution-hardening.md) — Why each worker execution gets its own `jobs/exec-<id>` cgroup (and `jobs` becomes a parent with a `shared` leaf, because of the no-internal-process rule), PSI `full avg60` admission refusal that ranks a worker last rather than excluding it, and the startup-stall reaper (`Failed` is truthful once SIGKILL is pending; a pending spawn is reported, never dropped or published). Also the cancellation-straggler `killpg`, quiesce re-arm, the coordinator Indeterminate-event finalize, and the advisory `io.weight` on `none` schedulers (`vk/f268-harden-cluster-w`). Pressure-refusal diagnosis, sticky placement, recovery evidence and worker identity in dispatch errors (`vk/bdd8-debug-vk-load`).
- [refused-execution-recovery.md](refused-execution-recovery.md) — A refused dispatch (worker 503: pressure or drain) becomes a typed `WorkerUnavailable { Refusing }` answered as 503 with `error_data` and a message. `handleApiResponse` now keeps `error_data` on non-2xx. The chat banner suggests eligible, non-refusing servers (move and resend on click) or polls with 5 s→60 s backoff for 10 minutes, auto-resending only to the recovered same server. Also the async guards it needs: session switch, deadline after await, dismissal mid-resend, superseding sends, the transient `running` row, and the draft deletion on a successful follow-up (`vk/bde2-graceful-degrada`).
- [worker-journal-agent-stream-boundary.md](worker-journal-agent-stream-boundary.md)
  — Worker `Structured` metadata (cancellation phases, worker/stream errors)
  must never be projected into agent stdout, where vendor parsers render it as
  "Unrecognized JSON message". Coordinator classifier routing and the rule for
  new kinds (`vk/5276-debug-unrecogniz`).
- [github-owner-token-routing.md](github-owner-token-routing.md) — PATs or App
  installations per GitHub owner, chosen per `gh` invocation and per Git URL.
  App minting, per-row refresh locks, staged health and revocable command-time
  refresh capabilities are covered under VAS-966 (`vk/f6e2-support-github-a`)
  (`vk/0f52-manage-gh-token`). Covers: machine secrets kept out of `Config` in
  a host-key-encrypted table; environment names that survive Codex's
  KEY/SECRET/TOKEN filter (hex owner encoding, `GIT_CONFIG_PARAMETERS` instead
  of `GIT_CONFIG_KEY_n`, a manifest name disjoint from per-owner names);
  owner-scoped Git credential contexts; a prepended `gh` shim that survives
  profile PATH merging; and the gh argument-parsing traps (value flags consumed
  first, short letters reused per subcommand, `--`, `GH_REPO`, `gh-resolved`,
  API placeholders). Also covers server-side git/PR operations
  (`vk/8b57-use-settings-git`): a per-request owner-keyed credential set,
  a TTL'd and invalidated `op://` cache, fail-closed unavailable owners,
  attributed 401/403s, and the push skip. It lists every git config path that
  routes around a credential helper (URL forms,
  `insteadOf`/`pushInsteadOf` longest-first-match, `extraHeader`, rewritten
  `remote -v`/libgit2 URLs, `gh pr checkout`'s own git, Enterprise), with
  network-free verification recipes. Also the token health endpoint, its
  ntfy alert, and the routed-token recipe for scripts
  (`vk/7561-investigate-vibe`).
- [coordinator-restart-handoff.md](coordinator-restart-handoff.md) — Why a VK
  deploy no longer stops worker-owned tasks (parents, sub-tasks, pollers).
  Shutdown hands them off with no cancel and no WIP commit. Boot re-attaches
  each tracker from the acknowledged cursor, with a seeded MsgStore and a
  count-based writer skip. Reconcile defers a `Running` row to that tracker
  so finalization still runs. A replay gap on a live job is reported, not
  treated as an ending. Unanswered approvals are replayed. The handoff
  cursor is persisted only after the log writer has drained. Six Codex
  rounds of cursor and log-writer traps (`vk/80c1-tasks-should-sur`).
  Coordinator-host work can use think2's colocated worker. Existing `Local`
  workspaces cannot be moved to a worker (`vk/ec43-run-a-vibe-kanba`).
  A worker journal behind the cursor (undrained worker restart) is resolved
  from matching inventory evidence (`Interrupted` → Resume) or classified
  `Indeterminate`, never polled forever (`vk/9c15-stopped-job-look`).
- [read-only-markdown-links.md](read-only-markdown-links.md) — Bare-URL
  autolinking and the clickability policy in read-only markdown. Mutation
  listeners are exact-class. Read-only editors still export via `onChange`
  (issue descriptions, sending composers), and split formatted text is not
  byte-identical on export. So display-only changes use tagged, microtask-
  queued updates, export is skipped while a read-only tree holds auto links,
  and links are unwrapped on becoming editable (`vk/e4ef-urls-always-clic`).
- [markdown-tables.md](markdown-tables.md) — How `TABLE_TRANSFORMER`
  imports and exports GFM tables. Lexical 0.36 strips the matched line
  before `replace`, so decide from `match`, and restore the text when
  declining on import. Covers empty cells, backslash-parity splitting,
  header and divider rules, and the export normalisation that keeps tables
  round-tripping (`vk/37ef-fix-tables`). Also covers horizontal overflow and
  read-only focus retention during streaming (`vk/7b9b-table-readabilit`).
- [frontend-linting.md](frontend-linting.md) — One shared ESLint rule set (`eslint.frontend.cjs`) for local-web, web-core and remote-web. Plugins resolve from the consuming package, and a tsconfig that covers tests prevents parse errors. Directive comments are banned outright, and layer boundaries forbid same-feature aliased imports. Covers the `ignoreRestSiblings` trap and patterns for fixing `exhaustive-deps` without changing when hooks fire (`vk/848f-lint-packages-we`).
- [session-chat-history-search.md](session-chat-history-search.md) — Reading
  any part of a session's chat log through the MCP (`search_session_messages`,
  `GET /api/sessions/{id}/history`): every coding-agent turn, time, keyword,
  role and turn filters, and paging. Covers why time filtering is effectively
  per event for new live logs, with explicit turn fallback for legacy logs, keyword matching on
  untruncated text, metadata pruning before any log read, sequential loading
  under a budget, and why an unreadable turn must not count as a searched
  empty one. Also how it differs from global search (`vk/5b8a-vk-mcp-chat-logs`,
  `vk/77a2-session-step-tim`).

- **Overdue wakeups / standalone startup** (`vk/d5c5-scheduled-wakeup`): [Durable session wake-ups](durable-session-wakeups.md#standalone-startup-must-use-the-shared-initializer) — production must use shared initialization; zero-attempt pending records can indicate absent dispatcher wiring.

- [readme-product-guide.md](readme-product-guide.md) — Product documentation evidence boundaries: source builds versus collaboration services, matching MCP binaries, Compose data lifetime, optional capabilities and deployment ownership (`vk/f960-update-readme`).

- [session-composer-prompts.md](session-composer-prompts.md) — Idle prompt actions and linked issue identity, Queue versus Interrupt & send, process finalization, session switches and conditional draft cleanup (`vk/bab2-button-prompts`, `vk/ee9d-support-queue-or`).
- [sqlite-transaction-hygiene.md](sqlite-transaction-hygiene.md) — Leaked SQLite transactions stop all coordinator writes: the `InvalidSavePointStatement` / `database is locked` signature, sqlx 0.8 post-BEGIN cancellation window, pool release/acquire guard, `db::begin_immediate`, and testing cancellation windows deterministically (`vk/3381-coordinator-sqli`).
- [pr-monitor-rate-limit.md](pr-monitor-rate-limit.md) — GitHub App delivery hints, hourly safety checks, activity tiers, batch budgets and retries, PR sync versions, base edits and issue holds (`vk/f5f3-vas-1351-pr-moni`, `vk/af5a-detect-pr-state`, VAS-1353).
- [memory-aware-placement.md](memory-aware-placement.md) — Heavy workspaces by declared repo resource class: 70% memory-budget fit, headroom score, never-refuse fallback with recorded reasons, DB heavy counts incl. claimed affinity moves under `PLACEMENT_LOCK`, unknown-not-zero total memory, worker labels from `VK_WORKER_LABEL_*`, version-skew and sqlx-prepare gotchas (`vk/d9bd-vas-1460-memory`).
