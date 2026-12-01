# Implementation plan: isolated Sweetgreen Codex credentials

Task: `vk/ceea-codex-sweetgreen`

1. Refresh the SpecKit constitution and capture the task-specific constitution
   check.
2. Specify the operator journey and safety requirements, then resolve whether
   the supplied Sweetgreen credential is an API key or OAuth credential by
   documenting the boundary rather than assuming equivalence.
3. Confirm from the executor environment merge, deployed Codex login probe, and
   scoped-home paths that profile environment precedence does not create a
   separate login and `CODEX_HOME` is execution-owned.
4. Add a Codex section to `docs/settings/agent-configurations.mdx` with the
   current limitation, safe stop condition, and required future capability.
5. Run formatting/documentation checks appropriate to the touched MDX file and
   inspect the diff for accidental secret material.
6. Run independent Codex review, address every confirmed significant finding,
   and repeat until clean.
7. Record the reusable credential-boundary rule in the project knowledge base,
   tag it with `vk/ceea-codex-sweetgreen`, and refresh the index.
8. Commit the completed change, open a pull request against `main`, wait for
   required checks, and merge it.

No `homelab` implementation change is planned: the existing service deployment
already provides the canonical personal Codex home, and this task must remain
inside the Vibe Kanban service repository.
