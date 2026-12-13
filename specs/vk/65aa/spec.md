# Feature Specification: Discover externally opened pull requests

**Feature dir**: `specs/vk/65aa/`
**Status**: Draft

## Summary
Today the merge monitor only follows pull requests that Vibe Kanban itself recorded. If someone opens a PR for a workspace branch outside the app (from the GitHub UI, the `gh` CLI, or another tool), the workspace never learns about it. A PR that is opened and merged in quick succession is never seen at all, so the workspace never archives. This feature makes the monitor look for such PRs on every eligible workspace repository, attach a PR only when it is clearly the right one, and let the existing lifecycle handling take over from there.

## User Stories
- As a developer, I want a PR I opened outside Vibe Kanban to show up on its workspace so that status tracking works the same as for PRs created in the app.
- As a developer, I want a PR that was merged before the monitor noticed it to still be recognised so that the workspace archives without manual action.
- As a developer, I want an ambiguous, stale or unrelated PR to be left alone so that a workspace is never linked to the wrong change or archived by mistake.
- As an operator, I want repeated monitor passes to cause no duplicate records or repeated side effects, so that discovery is safe to run continuously.

## Functional Requirements
- FR-1: Each monitor pass MUST consider every workspace repository that is eligible for monitoring, including those with no PR recorded yet.
- FR-2: For each such repository, the system MUST look up the workspace head branch on the provider, covering open, merged and closed PRs.
- FR-3: A provider result MUST be attached only if the head repository is uniquely identified and both the head repository and head branch match the workspace repository exactly.
- FR-4: Results with missing repository or branch identity, results from a different repository (for example a fork with the same branch name), and results for a different branch MUST be skipped.
- FR-5: After the filters in FR-3, FR-4 and FR-5a, the system MUST attach a PR only if exactly one candidate remains across all states (open, merged and closed). If two or more candidates remain, the system MUST NOT attach any of them and MUST NOT rank or choose between them (no preference for merged over closed, open over merged, or newer over older). If none remain, nothing is attached. Either way the repository is re-evaluated on a later pass.
- FR-5a: A candidate whose creation time is earlier than the workspace's creation time MUST be rejected, so stale PRs from a reused branch name are excluded. There MUST be no other age or lookback limit.
- FR-6: Attaching a discovered PR MUST be idempotent. Repeating discovery, or racing with a PR already recorded by the app, MUST NOT create duplicates.
- FR-7: Discovery MUST record the PR with the provider's current state and then hand it to the existing lifecycle handling. That includes PRs that were already merged before discovery. The system MUST NOT add a separate path for merged or closed PRs.
- FR-8: Discovery MUST finish for all of a workspace's repositories before the system decides whether the workspace is eligible for automatic archival.
- FR-9: A provider failure for one repository MUST NOT stop discovery for the others. It MUST be retried on the next pass.
- FR-10: Discovery MUST keep using the credential selection already used for the repository's owner.
- FR-11: Archival of a workspace triggered by a discovered merged PR MUST follow the same admission rules and remote sync as archival triggered by a tracked PR.

## Out of Scope
- Creating PRs, or changing how the app creates and records its own PRs.
- Discovering PRs for repositories that are not eligible for monitoring.
- Choosing between multiple matching PRs (in any state) on behalf of the user.
- Changes to manual archival.
- Providers other than the one the monitor already supports.

## Acceptance Criteria
- [ ] A PR created externally for a workspace branch is attached on the next pass and then tracked like an app-created PR.
- [ ] A PR created and merged between passes is attached as merged. The existing lifecycle handler processes the merge and archival rules apply.
- [ ] A transient provider failure is retried on a later pass and succeeds without duplicates.
- [ ] A closed, unmerged PR is attached and handled by the existing closed-PR behaviour. It does not archive the workspace.
- [ ] With two or more matching PRs in any mix of states (open, merged, closed), none is attached and none is ranked.
- [ ] A PR created before the workspace was created is never attached, even if it is the only head/branch match. A stale PR plus one newer match attaches the newer one.
- [ ] No lookback window is applied beyond the workspace creation time.
- [ ] A PR from a different repository, or for a different branch, is never attached. This includes results missing identity data.
- [ ] Running discovery repeatedly produces exactly one record and no repeated lifecycle side effects.
- [ ] In a multi-repository workspace, all repositories are discovered before archive eligibility is evaluated.
- [ ] Owner-specific credential selection is unchanged.
- [ ] Regression tests cover each case above and pass with the existing test suite.

## Clarifications
### Session 2026-12-06
- Q: Merged vs. older closed PR when both match, which wins? A: Neither. Ranking is never done. If more than one candidate remains after filtering, nothing is attached (FR-5).
- Q: Attach several closed/merged PRs, or one? A: Only when exactly one candidate exists across all states. Otherwise none (FR-5).
- Q: Age or lookback limit for reused branch names? A: No arbitrary lookback. The only time bound is rejecting PRs created before the workspace's creation (FR-5a).

## Open Questions
None.
