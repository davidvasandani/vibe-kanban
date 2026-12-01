# Implementation plan: isolated Sweetgreen Codex credentials

**Spec**: `./spec.md`  
**Status**: Ready

## Technical context

This is a Mintlify MDX documentation change in
`docs/settings/agent-configurations.mdx`. Vibe Kanban stores named executor
profiles and merges the selected profile's command environment into the child
process environment. Codex execution separately creates an execution-scoped
home and applies that execution-owned `CODEX_HOME` after profile resolution.

## Architecture and approach

1. Add a `Using separate credentials with Codex` section directly after the
   general Environment Variables explanation and before the existing
   Claude-provider examples.
2. Use Mintlify `<Info>` and `<Warning>` components to make the unsupported
   current state and required future capability unmistakable.
3. Name the exact existing UI objects from the supplied screenshot:
   `Personal Codex` and `Sweetgreen`.
4. Explain that profile environment precedence does not equal Codex login
   selection: execution-scoped homes still link canonical authentication.
5. Reserve `CODEX_HOME` and interactive login explicitly because the runtime
   owns scoped homes and the deployment owns the canonical credential source.

No runtime code, persistence schema, API contract, dependency, image, or
deployment change is required.

## Data model

No data-model change. Existing profile fields (`variant`, executor command
configuration, and environment map) are used as-is.

## Contracts

No API contract changes. The documented user contract is:

- `Sweetgreen` today → settings variant, not a separate login.
- `Personal Codex` → existing personal login.
- Sweetgreen API key or OAuth account → do not enter it until profile-specific
  execution-scoped authentication is implemented.

## Research notes

See `./research.md`.

## Constitution check

See `./constitution-check.md`. The change satisfies principles I, II, III, VI,
IX, XXIII, XXV, and XXIX with no deviation.

## Risks and dependencies

- OpenAI/Codex credential behavior can evolve. Keep wording narrow to the
  variable and profile precedence already supported in this pinned executor.
- Users may call an OAuth login a “credential”. The prominent branch warning
  prevents them from applying API-key instructions to OAuth.
- Profile values can be secret material. Examples show only variable names and
  tell users not to enter the second credential until isolated auth exists.
