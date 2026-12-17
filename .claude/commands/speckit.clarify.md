# /speckit.clarify

`<FEATURE_DIR>` is this task's feature directory: the single line in `.specify/feature-dir` (a path relative to the directory holding the .specify folder). Read that file first and use its value verbatim; never derive the directory from the git branch. The pointer is per-task and untracked: do not commit it, and do not edit this command file to hard-code a path.

Review `<FEATURE_DIR>/spec.md` and resolve underspecified areas. If answers are provided in $ARGUMENTS, fold them in and remove the matching `[NEEDS CLARIFICATION]` markers. List any questions that remain open.
