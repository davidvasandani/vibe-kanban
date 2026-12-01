# Feature specification: isolated Sweetgreen Codex credentials

**Feature dir**: `specs/vk/ceea-codex-sweetgreen/`  
**Status**: Clarified

## Summary

Give operators an unambiguous warning that the existing `Sweetgreen` Codex
profile does not isolate a second OpenAI identity, while preserving the
personal login used by `Personal Codex`. The guidance prevents a plausible but
incorrect environment-variable recipe from routing work through the wrong
account.

## User stories

- As an operator, I want the Sweetgreen Codex profile to use my Sweetgreen API
  entitlement so that work use is billed and authorized by Sweetgreen.
- As the same operator, I want Personal Codex to retain my existing personal
  login so that switching profiles does not overwrite or invalidate it.
- As a maintainer, I want the credential boundary documented accurately so
  that users do not put secrets in Git or override execution-owned state.

## Functional requirements

- **FR-1:** Documentation must identify the existing `Sweetgreen` Codex
  configuration and give exact UI navigation to its environment-variable
  editor.
- **FR-2:** Documentation must explain that `OPENAI_API_KEY` alone is not a
  Codex login and must not be presented as an isolated credential recipe.
- **FR-3:** Documentation must explain that selecting `Sweetgreen` still uses
  authentication linked into the execution-scoped Codex home.
- **FR-4:** Documentation must tell the operator not to set `CODEX_HOME`, edit
  the personal profile, or run interactive `codex login` as part of the API-key
  procedure.
- **FR-5:** Documentation must instruct the operator to keep using
  `Personal Codex` and not enter the Sweetgreen credential until isolated auth
  support exists.
- **FR-6:** Documentation must distinguish an OpenAI API key from a
  Sweetgreen-managed ChatGPT/Codex OAuth login and must not claim that the
  former procedure isolates the latter.
- **FR-7:** Documentation must keep credential values out of source control,
  logs, screenshots, task artifacts, and copyable examples.

## Out of scope

- Entering or validating the user's actual credential.
- Creating a second persistent Codex OAuth home.
- Changing Codex execution, profile persistence, or deployment configuration.
- Modifying the shared homelab repository or another service.

## Acceptance criteria

- [ ] The Agent Configurations guide contains a Codex section that clearly says
      the current `Sweetgreen` profile cannot safely isolate a second login.
- [ ] The guide states that `Personal Codex` remains unchanged and explains
      how to select either profile.
- [ ] The guide warns against `CODEX_HOME` and interactive login for this
      workflow.
- [ ] The guide gives a truthful next step when the Sweetgreen credential is
      OAuth-only rather than an API key.
- [ ] Documentation formatting/checks pass and the diff contains no credential
      value.

## Open questions

None.

## Clarification resolution

`/speckit.clarify` and `/speckit.analyze` resolved the credential ambiguity
without treating unlike credential types as interchangeable. Neither an API
key environment variable nor an OAuth login is isolated by the current named
profile. Both branches stop until profile-specific execution-scoped Codex auth
is implemented.
