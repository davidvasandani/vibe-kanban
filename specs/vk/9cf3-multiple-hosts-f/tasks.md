# Tasks: Local-first 1Password Connect reads

**Plan**: `./plan.md`

Tasks are ordered by dependency. Tasks marked **[P]** touch independent files
and may run in parallel within their group. Each task names the file(s) it
changes.

## Scope notes

- **Path.** The command text named `specs/vk/723d-don-t-run-auto-f/`. That
  directory is a different feature. These tasks follow the arguments and use
  `specs/vk/9cf3-multiple-hosts-f/`.
- **Ambient VIP reuse (new, from the arguments).** The plan asked for a second
  variable, `VK_OP_CONNECT_LOCAL_FOR_HOST`, naming the VIP the local listener
  replicates. The server process already carries the operator-configured VIP as
  ambient `OP_CONNECT_HOST` (`server_credentials` pairs the token file with it).
  These tasks use that value as the binding and **drop the second variable**.
  One new variable remains: `VK_OP_CONNECT_LOCAL_HOST`. Effects:
  - The binding cannot drift from the VIP, because it is the same value.
  - The Nix module needs one new environment entry, not two.
  - If the server process has no ambient `OP_CONNECT_HOST` while
    `VK_OP_CONNECT_LOCAL_HOST` is set, that is a configuration error (the
    half-configured rule from plan B, with a different variable).
  - Org tokens keep the binding rule: the local attempt runs only when the
    credential's normalized host equals the ambient `OP_CONNECT_HOST`.
  - T001-T004 record this change in the planning documents first.
- **Homelab.** The homelab repository was **not readable** when these tasks
  were written (outside this session's allowed directories). Every homelab path
  below is a placeholder to confirm in T024. Those tasks land as a separate PR
  in the `homelab` repository.
- **Open decisions carried over.** Loopback-only restriction (plan Open
  Question 2) and the constitution's transport-only fallback line (Open
  Question 3) are not decided here. T033 raises the second.

## Phase 1: Plan reconciliation (docs only)

- [ ] T001 Replace the two-variable design with ambient-VIP binding in
      `specs/vk/9cf3-multiple-hosts-f/plan.md` (sections A, B, C, F, G, test
      plan, Risks). Remove `VK_OP_CONNECT_LOCAL_FOR_HOST`.
- [ ] T002 [P] Update `LocalConnect` fields and error text in
      `specs/vk/9cf3-multiple-hosts-f/data-model.md` (`for_host` becomes the
      ambient `OP_CONNECT_HOST`, read at resolve time).
- [ ] T003 [P] Rewrite the variable table, rules and Nix table in
      `specs/vk/9cf3-multiple-hosts-f/contracts/host-configuration.md` for one
      variable plus the ambient VIP.
- [ ] T004 [P] Amend decision 2 in
      `specs/vk/9cf3-multiple-hosts-f/research.md` (binding to the ambient
      VIP; the rejected alternative is a second variable).

## Phase 2: Setup

- [ ] T005 Run `pnpm install --frozen-lockfile` in the worktree. No file
      changes. Required before verification (repository guidelines).

## Phase 3: Core (all in `environment_secrets.rs`, so serial)

Every task in this phase edits
`crates/services/src/services/environment_secrets.rs`, except T007.

- [ ] T006 Add `Via::ConnectLocal`, `EnvironmentSecretError::ConnectFailed
      { variable, local, vip }` and `EnvironmentSecretError::LocalConnectConfig
      { variable }`, with messages from `contracts/resolution-behavior.md`.
      Messages carry names and fixed categories only.
      File: `crates/services/src/services/environment_secrets.rs`
- [ ] T007 [P] Map the two new variants to `ApiError::BadRequest` beside their
      siblings.
      File: `crates/server/src/error.rs` (near line 198)
- [ ] T008 Add `LocalConnect::from_env(env: impl Fn(&str) -> Option<String>)`
      and a `normalize_connect_url` helper, modelled on
      `server_credentials_from`. Reads `VK_OP_CONNECT_LOCAL_HOST` and ambient
      `OP_CONNECT_HOST`. Rules: both blank gives `Ok(None)`; local set without
      a valid ambient VIP is an error; scheme `http`/`https`, host present, no
      userinfo/query/fragment, not `0.0.0.0` or `::`; lowercase, drop default
      port and trailing slash; local equal to VIP gives no local attempt.
      Uses `url::Url` (already a dependency). Never echoes a value.
      File: `crates/services/src/services/environment_secrets.rs`
      (depends on T006)
- [ ] T009 Extend the test fake (`fake_op` / `fake_routed_op`) with a per-host
      branch and a call log recording each call's host, so order and counts
      are assertable. Existing tests must pass unchanged.
      File: `crates/services/src/services/environment_secrets.rs` (tests)
- [ ] T010 Change `Credentials.connect` to `ConnectCredential { token,
      endpoints: Vec<Endpoint> }`, add `Endpoint { host, kind }`, and give
      `select_credentials` a `&LocalConnect` argument. Include the local
      endpoint only when configured, the normalized credential host equals the
      ambient VIP, and it differs from the credential host. Keep
      `IncompleteConnect` and `usable_literal` first and unchanged.
      File: `crates/services/src/services/environment_secrets.rs`
      (depends on T008)
- [ ] T011 Replace the single Connect block in `read_with_credentials` with a
      loop over `endpoints`: skip silent hosts, `Ok` returns, `InvalidValue`
      returns, anything else is recorded (and `mark_silent` on timeout), then
      continue. Service-account step stays after the loop. Build `ConnectFailed`
      when two endpoints were attempted; keep `ReadFailed { via: Connect }` for
      one. Add the `tracing::warn!` with `variable`, `?cause`, `timed_out`,
      `kind` only.
      File: `crates/services/src/services/environment_secrets.rs`
      (depends on T006, T010)
- [ ] T012 Thread `LocalConnect` through `resolve_with_provider` and
      `resolve_environment_secrets` (read once from the process environment),
      and update the `map_err` in `resolve_with_binary` and `without_variable`
      so the new variants get the variable name.
      File: `crates/services/src/services/environment_secrets.rs`
      (depends on T011)

## Phase 4: Tests (constitution II)

Same file as Phase 3, so serial. Each test names the acceptance criterion it
covers.

- [ ] T013 `from_env` table: both unset, blank, only local set, ambient VIP
      missing, userinfo, query, fragment, bad scheme, `0.0.0.0`, `::`, local
      equals VIP, case/default-port/trailing-slash normalization.
      File: `crates/services/src/services/environment_secrets.rs` (tests)
- [ ] T014 Local works and VIP is not contacted; local fails and VIP works with
      call log exactly `local`, `vip`; table of exit codes and stderr
      (including not-found and token-rejected) each retried once.
      File: `crates/services/src/services/environment_secrets.rs` (tests)
- [ ] T015 Invalid value (too large, NUL, non-UTF-8) from local is terminal: no
      `vip` call, no service-account call.
      File: `crates/services/src/services/environment_secrets.rs` (tests)
- [ ] T016 Both endpoints fail with no service account gives `ConnectFailed`;
      message names the variable and both causes. Captured error, `Debug` and
      `tracing` output contain no token, reference, value or local address.
      Service account tried only after both endpoints fail.
      File: `crates/services/src/services/environment_secrets.rs` (tests)
- [ ] T017 Binding: org host differs from the ambient VIP, so no `local` call
      and the token never reaches the local host; equal after normalization,
      so local is called. Operator token (`server_credentials`) uses the same
      rule against the same ambient value.
      File: `crates/services/src/services/environment_secrets.rs` (tests)
- [ ] T018 Breaker with a paused clock: silent local is skipped and the VIP is
      still reached; local is retried after 60 s; mirror case for a silent VIP.
      File: `crates/services/src/services/environment_secrets.rs` (tests)
- [ ] T019 No local address: calls, results and errors equal today's. Single
      endpoint keeps `ReadFailed { via: Connect }`. Local equals VIP makes no
      extra attempt.
      File: `crates/services/src/services/environment_secrets.rs` (tests)
- [ ] T020 Extend `reader_does_not_put_token_in_argv...`: the local-endpoint
      child has no `VK_OP_CONNECT_LOCAL_HOST` and no service-account token.
      File: `crates/services/src/services/environment_secrets.rs` (tests)
- [ ] T021 [P] Worker guard: a test scans `crates/` sources for
      `environment_secrets::` and fails on a caller outside the allow list
      (`local-deployment/src/container.rs`, `github_credentials.rs`,
      `github_owner_tokens.rs`). Enforces FR-15.
      File: `crates/services/tests/environment_secrets_callers.rs` (new)

## Phase 5: Documentation

- [ ] T022 [P] Describe the optional local listener, local-first order,
      per-endpoint 10 s / 60 s suppression, the no-local-address case, the
      ambient-VIP binding rule and the two-endpoint error row.
      File: `docs/settings/organization-settings.mdx` (step 3, near lines
      160-197)
- [ ] T023 [P] Add `VK_OP_CONNECT_LOCAL_HOST` to the server credential table as
      host configuration, not a secret, and note it applies only when
      `OP_CONNECT_HOST` is the ambient VIP.
      File: `docs/settings/projects-repositories.mdx` (near lines 221-229)

## Phase 6: Homelab VK module (separate repo and PR; paths unconfirmed)

Applies to hosts that run a Connect listener. The coordinator and any host
without a listener stay unset. Needs a session that can read `homelab`.

- [ ] T024 Locate the VK service module and the option that already sets
      `OP_CONNECT_HOST` (the VIP) and `VK_SERVER_OP_CONNECT_TOKEN_FILE`. Record
      the file and option names in
      `specs/vk/9cf3-multiple-hosts-f/research.md` ("Not verified" section).
      Confirm `http://<vip>:8081` is the deployed VIP.
      Read-only in `homelab`; writes `research.md`.
- [ ] T025 Add a per-host option (default `null`) for the node-local listener
      URL, derived from the host's own Connect module (listen address and
      port), not a literal.
      File: `homelab/<vk-module>.nix` (path from T024) (depends on T024)
- [ ] T026 When the option is non-null, set `VK_OP_CONNECT_LOCAL_HOST` in the
      VK service environment. Do not add a second variable: the existing
      `OP_CONNECT_HOST` is the binding. When null, set nothing. No token in the
      unit environment or the Nix store.
      File: `homelab/<vk-module>.nix` (depends on T025)
- [ ] T027 Add a Nix `assertions` entry: local option set requires the VIP
      option set and a different value.
      File: `homelab/<vk-module>.nix` (depends on T026)
- [ ] T028 Enable the option on each host that runs a Connect listener, pointing
      at that host's listener. Leave the coordinator and listener-less hosts
      untouched.
      File: `homelab/hosts/<host>/...` per listener host (paths from T024)
      (depends on T027)
- [ ] T029 Verify on one listener host: stop the listener and confirm launches
      fall back to the VIP; restore it and confirm local is used. On the
      coordinator confirm no local attempt. Record results in the wiki
      (`implementation-plan.md` step 4). No file changes in code.
      (depends on T028 and the VK release containing T012)

## Phase 7: Final verification

- [ ] T030 Run `pnpm run format`.
- [ ] T031 Run `cargo test -p services environment_secrets`, then
      `pnpm run backend:check` and `pnpm run lint`. Fix findings.
      (depends on T005, T012, T021)
- [ ] T032 Run the acceptance checklist in `spec.md` against the tests and
      tick each box.
      File: `specs/vk/9cf3-multiple-hosts-f/spec.md`
- [ ] T033 Reconcile the constitution's transport-only fallback line with
      FR-5 via `/speckit.constitution`.
      File: `.specify/memory/constitution.md`

<!--
Conventions:
- `T001` … task ids are stable and referenced by the dependency graph.
- `[P]` … parallel-safe (independent files). Omit for tasks that must be serial.
- `[ ]` / `[x]` … completion checkbox, toggled from the workbench.
-->
