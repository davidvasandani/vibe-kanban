# `/speckit.analyze`: isolated Sweetgreen Codex credentials

Cross-checked the specification, plan, tasks, constitution, executor merge,
scoped-home preparation, and the deployed Codex 0.171.0 login contract before
implementation.

## Findings

1. **ERROR — `spec.md` / `plan.md`: `OPENAI_API_KEY` in the process
   environment is not itself a Codex login.** A clean-home probe with the
   deployed binary and a non-secret placeholder returned `Not logged in`.
   `codex login --help` confirms that API-key login reads the key from standard
   input through `codex login --with-api-key` (its example pipes the variable
   into stdin) and persists API-key auth in `auth.json`.
   The probe does not establish which credential a launched process would
   prefer when both sources exist. It does establish that the environment
   variable alone is not a separately persisted login; on the target cluster,
   the scoped home still links canonical personal auth, so the proposed recipe
   cannot promise isolation.
2. **ERROR — `technical-spec.md`: the proposed secret-reference alternative is
   not proven for agent profile values.** Remove that suggestion; the current
   profile editor stores environment values as profile configuration and this
   task must not overclaim a secret-store integration.
3. **WARNING — `tasks.md`: documentation alone cannot make API-key isolation
   available.** The implementable, truthful scope for this task is a prominent
   limitation and safe stop condition. Actual isolated credentials require a
   follow-up runtime feature that materialises profile-specific auth inside an
   execution-scoped Codex home without touching the canonical login.

## Resolution

Revise all planning artifacts before `/speckit.implement`: document that neither
an API key environment variable nor interactive login in the current profile
UI safely creates a second Codex identity. Tell users not to enter the
credential yet, preserve `Personal Codex`, and define the runtime capability
needed for a future implementation. This is the only constitution-compliant
answer supported by current evidence.

After those revisions, no significant coverage or constitution gap remains for
the documentation task.
