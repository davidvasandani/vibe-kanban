# /speckit.analyze

`<FEATURE_DIR>` is this task's feature directory: the single line in `.specify/feature-dir` (a path relative to the directory holding the .specify folder). Read that file first and use its value verbatim; never derive the directory from the git branch. The pointer is per-task and untracked: do not commit it, and do not edit this command file to hard-code a path.

Cross-check `spec.md`, `plan.md`, and `tasks.md` under `<FEATURE_DIR>/` against the constitution at `.specify/memory/constitution.md` for inconsistencies, coverage gaps, and constitution violations. Report findings as a list, each tagged error/warning/info and naming the artifact it concerns. Do not modify files.
