# /speckit.plan

`<FEATURE_DIR>` is this task's feature directory: the single line in `.specify/feature-dir` (a path relative to the directory holding the .specify folder). Read that file first and use its value verbatim; never derive the directory from the git branch. The pointer is per-task and untracked: do not commit it, and do not edit this command file to hard-code a path.

Read `<FEATURE_DIR>/spec.md`, the constitution at `.specify/memory/constitution.md`, and `.specify/templates/plan-template.md`. Write the technical plan to `<FEATURE_DIR>/plan.md`, and, when relevant, `research.md`, `data-model.md`, and `contracts/` in that same directory. Ground every step in real files. Confirm the approach honors the constitution.
