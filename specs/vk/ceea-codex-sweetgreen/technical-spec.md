# Technical specification: isolated Sweetgreen Codex credentials

Task: `vk/ceea-codex-sweetgreen`

## Problem

The deployment has one canonical Codex home containing the operator's personal
Codex login. The Agents settings UI can create a separate `Sweetgreen` Codex
configuration, but it does not currently explain which credential mechanism is
safe for that profile. Running `codex login` or changing `CODEX_HOME` from the
profile risks either replacing the canonical personal login or conflicting with
Vibe Kanban's execution-scoped Codex homes.

## Outcome

Document the current safe boundary: a named Codex profile does not own a
separate persisted Codex login, and setting `OPENAI_API_KEY` cannot guarantee
which identity a clustered execution uses while canonical authentication is
also linked into its scoped home. Tell the operator not to enter the Sweetgreen
credential through the current profile form, leave `Personal Codex` unchanged,
and describe the isolated-auth capability required before this can be safe.

## Scope

- Vibe Kanban repository only.
- Improve the Agent Configurations documentation with the Codex credential
  limitation, evidence, and cautions.
- Confirm existing environment precedence makes the profile variable apply
  only when that profile launches.
- Add proportionate documentation verification if the repository has a
  suitable check.

## Non-goals

- Do not modify the personal or Sweetgreen credential itself.
- Do not change `homelab` or any other deployed service.
- Do not add a second OAuth login store or alter scoped `CODEX_HOME` behavior.
- Do not claim that a ChatGPT workspace login can be represented by
  `OPENAI_API_KEY`; if Sweetgreen supplied OAuth rather than an API key, the
  current profile environment-variable mechanism is insufficient and requires
  a separately designed product change.

## Requirements

1. Guidance names **Settings → Agents → Codex → Sweetgreen** and says the
   current profile form cannot safely hold a second Codex login.
2. Guidance says not to add `OPENAI_API_KEY`, not to set `CODEX_HOME`, not to
   run interactive `codex login` for this purpose, and not to edit
   `Personal Codex`.
3. Guidance explains that an environment variable is not a Codex login and the
   execution-scoped home still links the canonical personal authentication.
4. Guidance tells the operator to keep using `Personal Codex` until isolated
   Codex authentication is implemented.
5. Secrets never appear in source, tests, logs, screenshots, or task artifacts.
6. Documentation accurately identifies both API-key and OAuth limitations and
   gives a safe next step: request profile-specific execution-scoped auth.

## Acceptance criteria

- A reader cannot accidentally route Sweetgreen-labelled work through the
  personal login or overwrite the personal login.
- Existing Codex execution behavior and deployment configuration remain
  unchanged.
- Repository documentation checks pass.
- Independent review reports no significant finding.

## Security notes

The credential value must not be entered into the current profile form, Git,
logs, screenshots, shell history, or task artifacts.
