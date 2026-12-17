# /speckit.tasks

`<FEATURE_DIR>` is this task's feature directory: the single line in `.specify/feature-dir` (a path relative to the directory holding the .specify folder). Read that file first and use its value verbatim; never derive the directory from the git branch. The pointer is per-task and untracked: do not commit it, and do not edit this command file to hard-code a path.

Read `<FEATURE_DIR>/plan.md` and `.specify/templates/tasks-template.md`. Write `<FEATURE_DIR>/tasks.md`: dependency-ordered tasks with stable `T###` ids, `[P]` on tasks that touch independent files (parallel-safe), and the exact file path(s) each task changes.
