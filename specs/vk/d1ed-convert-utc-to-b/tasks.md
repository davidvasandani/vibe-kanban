# Tasks: Browser-local dates in assistant messages

**Input**: `specs/vk/d1ed-convert-utc-to-b/` (`plan.md`, `spec.md`, `research.md`, `technical-spec.md`, `implementation-plan.md`)

**Prerequisites**: plan.md, spec.md

**Tests**: Included. The plan and spec name specific test files and success criteria (SC-001 to SC-005).

**Path roots**: `vibe-kanban/` is the sibling repo. `homelab/` paths are the spec files in this directory.

## Decisions carried into these tasks

These come from `/speckit.tasks` input and from reading the producers. They change the plan's "stricter form" (plugin mounts only with an anchor).

1. **Use the event timestamp where available.** The anchor is `getDisplayEntryTimestamp(entry)`, which returns the entry's own `content.timestamp` and never the process creation time.
2. **Real producer behaviour (checked in `vibe-kanban`)**:
   - Executors never set a timestamp. `crates/executors/src` has no `timestamp: Some` for a `NormalizedEntry`, only `timestamp: None` (claude, cursor, codex, droid, opencode, acp, plain-text and stderr processors, `logs/utils/patch.rs`).
   - The stamp is added later, by `EntryTimestamps::enrich` in `crates/utils/src/msg_store.rs`. It runs only for `MsgStore::live()` (a newly started execution) and records the first time each entry was observed. A timestamp an executor did supply would win, but none do.
   - Replayed or adopted executions use `MsgStore::new()`, so their entries keep `timestamp: null` ("old output is not dated now"). The `MAX_ENTRY_TIMESTAMPS` cap (100,000) also leaves entries unstamped.
   - Result: new assistant messages usually have an anchor, and older or replayed ones usually do not. The no-anchor case is common, not an edge.
   - The stamp is first observation. A streamed message that is replaced in place keeps its first stamp (the enrich step reuses `self.0[index]`).
3. **Explicit years convert even without an anchor.** "December 6, 2026 at 01:55 UTC" needs no anchor, so the plugin mounts on every assistant message. Only yearless dates need the anchor. Without one they stay unchanged (FR-007). When both are present, an explicit year wins and the anchor is ignored.

## Format: `[ID] [P?] [Story] Description`

- **[P]**: can run in parallel (different files, no dependency on an unfinished task)
- **[Story]**: US1 to US4 from `spec.md`

---

## Phase 1: Setup and spec alignment

- [x] T001 Run `pnpm install --frozen-lockfile` in `vibe-kanban/` (required before any verification command).
- [x] T002 [P] Replace the "Observed" bullet in `homelab/specs/vk/d1ed-convert-utc-to-b/research.md` with the producer findings in decision 2 above, citing `crates/utils/src/msg_store.rs` (`EntryTimestamps::enrich`, `MsgStore::live`). Add a note that explicit-year dates need no anchor.
- [x] T003 [P] Amend `homelab/specs/vk/d1ed-convert-utc-to-b/spec.md`:
  - FR-002: say the anchor is the entry's event timestamp where available.
  - Add an FR that explicit-year dates MUST be converted when no anchor exists.
  - Edge case "A message with no timestamp": change to "yearless dates are left alone, explicit-year dates still convert".
  - Assumptions: replace "Messages already carry a timestamp" with "Live executions carry a first-observed timestamp. Replayed ones may not."
  - User Story 3: add an acceptance scenario for the no-anchor case.
- [x] T004 [P] Amend `homelab/specs/vk/d1ed-convert-utc-to-b/plan.md`: update Summary, Design item 3 (wiring) and the last Risks bullet to match decision 3. The plugin takes `anchorTimestamp: string | null`, and the editor mounts it whenever the caller opts in.

---

## Phase 2: Foundational – date helper (blocks all stories)

**Purpose**: the pure parse and format logic every story uses. Explicit years only here. Year resolution comes in Phase 5.

- [x] T005 [US1] Write failing tests in `vibe-kanban/packages/web-core/src/shared/lib/utcDate.test.ts` (style of `tableTransformer.test.ts`, explicit `timeZone` and `locale` arguments, no anchor):
  - "December 6, 2026 at 01:55 UTC" gives Dec 5 5:55 PM in America/Los_Angeles, Dec 6 1:55 AM in UTC and Dec 6 10:55 AM in Asia/Tokyo (assert on `formatToParts` parts, not the zone label).
  - `findUtcDateMatches` returns correct `start`/`end` offsets, several matches in one string, and a trailing-year form.
  - Unchanged: PST/EST/`+02:00` zones, bare "01:55 UTC", ISO strings, ranges, unknown month.
- [x] T006 [US1] Create `vibe-kanban/packages/ui/src/lib/utc-date.ts` with `findUtcDateMatches(text)` and `formatLocal(match, anchorMs | null, {locale?, timeZone?})`. Year is taken from the match. A yearless match returns null for now. Make T005 pass.

**Checkpoint**: explicit-year conversion works as a pure function with no anchor.

---

## Phase 3: User Stories 1 and 2 – convert in place, keep formatting (P1) 🎯 MVP

**Goal**: an assistant message with "December 6, 2026 at 01:55 UTC" renders in the reader's timezone, bold and links intact, code literal, stored text unchanged.

**Independent test**: mount the plugin on markdown fixtures and read the DOM and `exportMarkdown()`.

- [x] T007 [US2] Write failing tests in `vibe-kanban/packages/web-core/src/shared/components/ReadOnlyUtcDatePlugin.test.tsx`. Copy the `Editor` harness from `ReadOnlyAutoLinkPlugin.test.tsx`. Cases:
  - `**December 6, 2026 at 01:55 UTC**` stays inside `<strong>`.
  - A link's text converts and its `href` is unchanged.
  - Inline code and fenced code stay literal.
  - Several dates in one message each convert.
  - `exportMarkdown()` and any `onChange` output are byte-identical to the input.
  - With the anchor `null`, an explicit-year date still converts.
  - Guard: fail loudly if `Intl` ignores `TZ=America/Los_Angeles` for this file.
- [x] T008 [US1] Create `vibe-kanban/packages/ui/src/components/ReadOnlyUtcDatePlugin.tsx` (prop `anchorTimestamp: string | null`), modelled on `ReadOnlyAutoLinkPlugin.tsx`:
  - Skip nodes inside `CodeNode` or with the `code` format.
  - Replace right to left with `setTextContent`.
  - Skip the write when the text is unchanged.
  - Tag updates with `AUTO_LINK_UPDATE_TAG` and `HISTORY_MERGE_TAG`.
  - Make T007 pass.
- [x] T009 [P] [US1] Edit `vibe-kanban/packages/web-core/src/shared/components/WYSIWYGEditor.tsx`: add optional prop `utcDates?: { anchorTimestamp: string | null }` and mount `{disabled && utcDates && <ReadOnlyUtcDatePlugin anchorTimestamp={utcDates.anchorTimestamp} />}` beside `ReadOnlyAutoLinkPlugin` (about line 604). An absent prop leaves every other surface unchanged (FR-008).
- [x] T010 [P] [US1] Edit `vibe-kanban/packages/ui/src/components/ChatAssistantMessage.tsx`: add optional `anchorTimestamp?: string | null` and pass `utcDates: { anchorTimestamp }` through `renderMarkdown`. Only the assistant component opts in.
- [x] T011 [US1] Edit `vibe-kanban/packages/web-core/src/features/workspace-chat/ui/DisplayConversationEntry.tsx`: `AppChatMarkdown` forwards `utcDates` to `WYSIWYGEditor`. `AssistantMessageEntry` always opts in and passes `getDisplayEntryTimestamp(displayEntry)` (null when absent). The `assistant_message` case (about line 411) wires it. Leave the other `AppChatMarkdown` callers (about lines 322, 437, 696) untouched. Depends on T009 and T010.

**Checkpoint**: the screenshot case renders as December 5 in a Los Angeles browser, bold, with and without a year anchor.

---

## Phase 4: User Story 4 – DST and invalid input (P2)

**Goal**: correct offsets for the exact instant, and no invented dates.

- [x] T012 [US4] Add tests to `vibe-kanban/packages/web-core/src/shared/lib/utcDate.test.ts`:
  - "July 4, 2026 at 01:55 UTC" gives July 3 6:55 PM PDT in Los Angeles.
  - Instants either side of the March and November 2026 clock changes.
  - Unchanged: Feb 30, hour 25, minute 99, unknown month, unresolvable timezone (FR-007).
  - Fix `vibe-kanban/packages/ui/src/lib/utc-date.ts` if any fail (round-trip check through `Date.UTC`; return null when the browser timezone can't be determined).

---

## Phase 5: User Story 3 – yearless dates use the event timestamp (P2)

**Goal**: yearless dates resolve to the occurrence nearest the entry's event timestamp. Without an anchor they are left alone.

- [x] T013 [US3] Add failing tests to `vibe-kanban/packages/web-core/src/shared/lib/utcDate.test.ts` using ISO anchors:
  - Anchor 2026-12-06 + "December 6 at 01:55 UTC" gives 2026.
  - 2026-12-30 + "January 2" gives 2027.
  - 2027-01-02 + "December 30" gives 2026.
  - Feb 29 gives the nearest leap year, in both directions.
  - Yearless with a null anchor, or an unparseable anchor, is unchanged.
  - Explicit year with a conflicting anchor uses the explicit year.
- [x] T014 [US3] Implement `resolveYear` in `vibe-kanban/packages/ui/src/lib/utc-date.ts` (try anchor year ±4, pick the smallest absolute distance) and use it in `formatLocal` for yearless matches. Make T013 pass.
- [x] T015 [US3] Add plugin cases to `vibe-kanban/packages/web-core/src/shared/components/ReadOnlyUtcDatePlugin.test.tsx`: yearless date converts with an anchor and is unchanged with `null`; a mixed message (one explicit-year date, one yearless) with `null` converts only the first.
- [x] T016 [P] [US3] Check `vibe-kanban/packages/web-core/src/features/workspace-chat/ui/ConversationTimestamp.test.tsx` for an assistant entry with `timestamp: null` returning null from `getDisplayEntryTimestamp`. Add the case only if missing.

---

## Phase 6: Polish and verification

- [x] T017 Run `pnpm run format`, `pnpm run check`, `pnpm run lint` and `pnpm -C packages/web-core test` in `vibe-kanban/`. Report results as unit evidence.
- [x] T018 Real-browser check, reported separately from T017. Run `pnpm run dev` with the browser timezone set to America/Los_Angeles and confirm:
  - A message from a **live** execution containing **December 6 at 01:55 UTC** shows December 5, bold. This has a first-observed anchor.
  - A message from a **replayed or older** execution with a yearless date stays unchanged, and the same message with an explicit year converts.
  - A user message and a tool output containing the same text are unchanged.
- [x] T019 Walk through `spec.md` FR-001 to FR-012 and SC-001 to SC-005 against the test results. Note any requirement that only the browser check (T018) covers.

---

## Verification

The implemented display transformation runs during Markdown import in MarkdownSyncPlugin. The source remains in the controlling value. Explicit-year and anchored yearless dates render in browser time. A Chromium fixture using the read-only editor verified the screenshot case, a null anchor and an explicit year. This exercised the Markdown surface in isolation. The full repository check and lint ran, along with the web-core suite and targeted date and Markdown regression tests.

## Dependencies and execution order

- Phase 1 first. T002, T003 and T004 touch different files and run in parallel after T001.
- Phase 2 blocks everything. T005 then T006.
- Phase 3: T007 then T008. T009 and T010 are parallel with each other and can start after T006, since they only need the plugin's prop shape. T011 needs T008, T009 and T010.
- Phase 4 depends on T006. Phase 5 depends on T006 and T008.
- T012, T013 and T015 edit files that earlier tasks also edit, so run each after its predecessor in that file. T014 follows T013 and T012 (same `utc-date.ts`).
- T016 is independent of everything except T001 and can run any time after it.
- Phase 6 comes last. T018 needs T011 and T014.

### Parallel groups

```text
After T001:   T002, T003, T004
After T006:   T009, T010, T016
```

## Implementation strategy

- **MVP**: Phases 1 to 3. Explicit-year dates convert on every assistant message, with formatting intact. That already covers the reported screenshot case when the assistant writes a year.
- **Next**: Phase 5, so the common yearless form works on live executions. Phase 4 can run alongside it.
- Commit after each phase.
