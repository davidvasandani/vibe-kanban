# /speckit.specify

`<FEATURE_DIR>` is this task's feature directory: the single line in `.specify/feature-dir` (a path relative to the directory holding the .specify folder). Read that file first and use its value verbatim; never derive the directory from the git branch. The pointer is per-task and untracked: do not commit it, and do not edit this command file to hard-code a path.

Write the feature specification. Read `.specify/templates/spec-template.md` and `.specify/memory/constitution.md`. Write the spec to `<FEATURE_DIR>/spec.md`. Focus on WHAT and WHY (functional requirements, user stories, acceptance criteria) — not the tech stack. Mark anything unclear with `[NEEDS CLARIFICATION: ...]`. The feature description: $ARGUMENTS
