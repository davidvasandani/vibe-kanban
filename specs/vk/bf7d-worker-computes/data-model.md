# Data model

Dispatch carries repository names and target branches. Evidence carries a complete aggregate of files changed and added/removed lines plus the subset of repositories with uncommitted changes. A coordinator-local token ties the original dispatch to the cache generation. No migrations or public API changes.
