# Tasks: isolated Sweetgreen Codex credentials

**Plan**: `./plan.md`

Tasks are dependency-ordered. `[P]` marks work in independent files that may be
performed together within a layer.

## Phase 1: pre-implementation gates

- [x] **T001** Cross-check the specification, plan, tasks, prior knowledge, and
      constitution; resolve significant gaps in
      `specs/vk/ceea-codex-sweetgreen/{spec.md,plan.md,tasks.md,analysis.md}`.

## Phase 2: implementation

- [x] **T002** Add the current isolation limitation, `OPENAI_API_KEY` and
      `CODEX_HOME` warnings, personal-profile preservation guidance, and required
      future capability to `docs/settings/agent-configurations.mdx` (depends on
      T001).

## Phase 3: verification and delivery

- [x] **T003** Run targeted MDX/format verification and a secret-pattern diff
      review; record results in
      `specs/vk/ceea-codex-sweetgreen/verification.md` (depends on T002).
- [x] **T004** Run independent Codex CLI review until no significant findings;
      record the clean result in
      `specs/vk/ceea-codex-sweetgreen/review.md` (depends on T003).
- [x] **T005** Distil reusable profile-versus-login ownership knowledge into
      `docs/knowledge-base/codex-profile-credential-isolation.md` and update
      `docs/knowledge-base/INDEX.md`, tagged `vk/ceea-codex-sweetgreen` (depends on
      T004).
- [ ] **T006** Commit all task changes, open a pull request against `main`, wait
      for required checks, and merge it (depends on T005).
