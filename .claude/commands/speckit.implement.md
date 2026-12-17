# /speckit.implement

`<FEATURE_DIR>` is this task's feature directory: the single line in `.specify/feature-dir` (a path relative to the directory holding the .specify folder). Read that file first and use its value verbatim; never derive the directory from the git branch. The pointer is per-task and untracked: do not commit it, and do not edit this command file to hard-code a path.

Execute `<FEATURE_DIR>/tasks.md` in dependency order. Tasks marked `[P]` within the same group may be done together. As you finish each task, mark its checkbox `[x]` in `<FEATURE_DIR>/tasks.md`. Follow the plan and the constitution at `.specify/memory/constitution.md`.
