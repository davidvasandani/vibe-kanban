# Implementation Plan: Browser-local dates in assistant messages

**Feature dir**: `specs/vk/d1ed-convert-utc-to-b/` | **Date**: 2026-12-06 | **Spec**: [spec.md](spec.md)

**Input**: `spec.md`, `technical-spec.md`, `implementation-plan.md`, `prior-knowledge.md`. The user asked for the smallest change in the `vibe-kanban` repo, driven by the message timestamp, a read-only Lexical text transformation, and the existing tests.

## Summary

Add one read-only Lexical plugin, `ReadOnlyUtcDatePlugin`, modelled on the existing `ReadOnlyAutoLinkPlugin`. It rewrites the text of matching text nodes in place, so bold, italic and link wrappers survive. It skips code. Markdown is parsed from the unchanged stored string on every value change, so stored text is never touched.

The assistant renderer passes the entry's own event timestamp (or null) down as the anchor for yearless dates. Explicit-year dates convert with or without an anchor. No backend, DB or generated-type change.

## Technical Context

**Language/Version**: TypeScript / React, Lexical (already a dependency)

**Primary Dependencies**: `lexical`, `@lexical/code`, `@lexical/link`, built-in `Intl.DateTimeFormat`. No new packages.

**Storage**: N/A (display only)

**Testing**: Vitest (`pnpm -C packages/web-core test`), jsdom, same harness as `ReadOnlyAutoLinkPlugin.test.tsx`

**Target Platform**: Local and remote web apps (both consume `web-core`)

**Project Type**: Web app, frontend-only change

**Performance Goals**: One regex scan per changed text node, no extra renders

**Constraints**: No change to stored markdown, no tooltip, no custom copy, assistant messages only

**Scale/Scope**: 4 existing files get small edits, 2 new source files, 2 new test files

## Grounding in the code (read this session)

- Assistant messages render through `AssistantMessageEntry` → `ChatAssistantMessage` (`packages/ui/src/components/ChatAssistantMessage.tsx`, which only calls `renderMarkdown({content, workspaceId})`) → `AppChatMarkdown` → `WYSIWYGEditor disabled`. All three are in `packages/web-core/src/features/workspace-chat/ui/DisplayConversationEntry.tsx` (`assistant_message` case near line 411, `AssistantMessageEntry` near 924, `AppChatMarkdown` near 522). Only the `assistant_message` case uses `AssistantMessageEntry`, so threading a prop there satisfies FR-008.
- `packages/web-core/src/shared/components/WYSIWYGEditor.tsx` mounts `{disabled && <ReadOnlyAutoLinkPlugin />}` and `<ReadOnlyLinkPlugin />` at lines 604-605. A third read-only plugin goes next to them.
- Message time already exists. `getDisplayEntryTimestamp(entry)` in `packages/web-core/src/features/workspace-chat/ui/ConversationTimestamp.tsx` returns the entry's `content.timestamp` only when it is a valid date, and deliberately returns null rather than the process creation time. Reuse it. A null result means no anchor, which matches the spec's "no timestamp" edge case.
- `packages/ui/src/components/ReadOnlyAutoLinkPlugin.tsx` is the pattern to copy. It queues a tagged update on mount (`queueMicrotask`), registers an update listener for dirty leaves, skips `$isCodeNode` ancestors and non-simple text (so `CodeHighlightNode` is excluded), and tags updates with `AUTO_LINK_UPDATE_TAG` so `MarkdownSyncPlugin` does not export them.

## Design

1. **Pure helper** `packages/ui/src/lib/utc-date.ts`
   - `findUtcDateMatches(text)` returns `{start, end, month, day, year?, hour, minute}`. Regex: English month name, day, optional `, YYYY`, `at`, `H:mm`, ` UTC`.
   - `resolveYear(...)` tries years around the anchor year (±4, so Feb 29 finds a leap year) and picks the smallest absolute distance from the anchor.
   - `formatLocal(match, anchorMs, {locale?, timeZone?})` returns null for an impossible date (checked by round-tripping through `Date.UTC`), hour ≥ 24 or minute ≥ 60. It formats with `Intl.DateTimeFormat(locale, {month:'long', day:'numeric', year (only if the source had one), hour:'numeric', minute:'2-digit', timeZoneName})`. `locale` and `timeZone` exist for tests and default to the browser's. If the browser timezone cannot be determined, return null (FR-007).
   - `Intl` applies the DST rules for the exact instant (FR-003).
2. **Plugin** `packages/ui/src/components/ReadOnlyUtcDatePlugin.tsx`, prop `anchorTimestamp: string | null`
   - For each simple text node that is not inside a `CodeNode` and does not have the `code` format, replace matches with `node.setTextContent(...)`. Links are converted on purpose, so unlike auto-link there is no link exclusion. Only the text changes, so format flags (bold, italic) and the parent link are kept. Replace right to left so offsets stay valid. Skip the write when the result equals the current text, which prevents a loop for UTC browsers and 24-hour locales whose output could match again.
   - Tag every update with `AUTO_LINK_UPDATE_TAG` plus `HISTORY_MERGE_TAG` so `MarkdownSyncPlugin` does not export it. The assistant path passes no `onChange` anyway, and a test pins that.
   - Re-run on dirty leaves as the auto-link plugin does. No unmount cleanup: the tree is reparsed from the stored string whenever `value` changes.
   - A match spanning two text nodes (partial formatting such as `**Dec** 6 at 01:55 UTC`) is left alone. That is acceptable under FR-007 and noted in research.md.
3. **Wiring** (the whole diff outside new files)
   - `WYSIWYGEditor.tsx`: new optional prop `utcDates?: { anchorTimestamp: string | null }`, with `{disabled && utcDates && <ReadOnlyUtcDatePlugin anchorTimestamp={utcDates.anchorTimestamp} />}`.
   - `ChatAssistantMessage.tsx`: optional `anchorTimestamp`, passed through to `renderMarkdown`.
   - `DisplayConversationEntry.tsx`: `AssistantMessageEntry` always opts in and `AppChatMarkdown` forwards `utcDates`. The `assistant_message` case passes `getDisplayEntryTimestamp(props.displayEntry)` (null when absent). The other `AppChatMarkdown` callers (near lines 322, 437, 696) pass nothing, so they are unchanged.

## Tests (existing harness, no new tooling)

- `packages/web-core/src/shared/lib/utcDate.test.ts` (same style as `tableTransformer.test.ts`), table-driven, using explicit `timeZone` and `locale` arguments:
  - LA, UTC and Tokyo for "December 6 at 01:55 UTC" with an anchor of 2026-12-06.
  - July 4 DST and a clock-change boundary.
  - Nearest-year cases: 2026-12-30 + "January 2" → 2027; 2027-01-02 + "December 30" → 2026; Feb 29 → nearest leap year.
  - Left unchanged: Feb 30, 25:99, unknown month, PST/EST/offset zones, bare times, ISO strings, ranges.
- `packages/web-core/src/shared/components/ReadOnlyUtcDatePlugin.test.tsx`: copy the `Editor` harness from `ReadOnlyAutoLinkPlugin.test.tsx` and mount the new plugin. Cases:
  - `**December 6 at 01:55 UTC**` stays inside `<strong>`.
  - A link's text converts and its `href` is unchanged.
  - Inline code and fenced code stay literal.
  - Several dates in one message each convert.
  - `exportMarkdown()` and any `onChange` output are byte-identical to the input.
  - With a null anchor, explicit-year dates convert and yearless dates are unchanged.
  - The LA case needs the process timezone set (`TZ=America/Los_Angeles` in the vitest env for that file). Guard it so the test fails loudly if `Intl` does not honour it.
- `ConversationTimestamp.test.tsx` already covers `getDisplayEntryTimestamp`. Add a case only if the null-timestamp assistant path is missing there.

## Constitution Check

`homelab/.specify/memory/constitution.md` is an append-only log of per-service sections. I searched it for Vibe Kanban, Lexical, markdown, timezone and rendering entries. None govern this change directly, so no new principle is needed. The relevant ones:

- **Vibe Kanban issue references**: "Do not broaden arbitrary relative-link permissions." Pass. `ReadOnlyLinkPlugin` is untouched and links keep their targets.
- **Vibe Kanban verification handoff**: test evidence must separate unit results from real-browser validation. Pass, see Verification.
- **vibe-kanban releases built in CI** (principle 197): this repo ships through its own release pipeline, so there is no homelab Nix or deploy change. Nothing outside `specs/` in homelab is touched.
- Scope stays inside what the user authorised: `vibe-kanban` frontend only.

Result: no violations, so no Complexity Tracking entry.

## Project Structure

```text
specs/vk/d1ed-convert-utc-to-b/
├── spec.md
├── plan.md        # this file
└── research.md

vibe-kanban/packages/
├── ui/src/lib/utc-date.ts                                         # new
├── ui/src/components/ReadOnlyUtcDatePlugin.tsx                    # new
├── ui/src/components/ChatAssistantMessage.tsx                     # pass anchor
├── web-core/src/shared/components/WYSIWYGEditor.tsx               # prop + mount
├── web-core/src/features/workspace-chat/ui/DisplayConversationEntry.tsx
├── web-core/src/shared/lib/utcDate.test.ts                        # new
└── web-core/src/shared/components/ReadOnlyUtcDatePlugin.test.tsx  # new
```

**Structure Decision**: Frontend only, following the existing `ui` (plugin and lib) plus `web-core` (wiring and tests) split. No `data-model.md` (no stored data) and no `contracts/` (no API or generated-type change; `shared/types.ts` is untouched).

## Verification

1. `pnpm install --frozen-lockfile`, then `pnpm -C packages/web-core test`, `pnpm run check`, `pnpm run lint`, and `pnpm run format` (required by the repo guide).
2. Unit evidence covers SC-001 to SC-005. Real-browser evidence is separate: run the app (`pnpm run dev`), open an assistant message containing **December 6 at 01:55 UTC** with the browser timezone set to America/Los_Angeles, and confirm December 5 in bold. Report the two kinds of evidence separately.
3. The last step of the implementation plan (review the diff, record rendering guidance, merge the reviewed PR) follows the repo's normal PR process.

## Risks

- `timeZoneName` output depends on the browser's ICU version ("Pacific Standard Time" vs "PST"). Tests assert on date and time parts via `formatToParts`, not the zone label.
- Replayed or older entries have `timestamp: null` (see research.md), so yearless dates there stay unchanged while explicit-year dates still convert. The plugin therefore mounts on every assistant message and takes `anchorTimestamp: string | null`.
