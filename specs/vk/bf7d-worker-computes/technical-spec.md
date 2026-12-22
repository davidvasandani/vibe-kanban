# Worker-computed workspace counts (bf7d-worker-computes)

Complete VAS-1352 FR-011. A worker already has the worktree hot in its NFS cache. Give it the repository comparison inputs with the job and return aggregate file, added-line and deleted-line counts on the existing terminal evidence. Preserve the same comparison semantics as the sidebar including uncommitted changes. Keep paths inside the job workspace. Workers must not need coordinator database access.

After validating the completion and before advertising finished summaries, the coordinator publishes current results through DiffStatsCache::store_if_current. Prevent older work from overwriting newer mutations. Share a valid result with remote sync. The successful worker path must neither queue a second exit refresh nor run coordinator Git to obtain counts. Retain normal refresh behavior for missing or unusable data, legacy peers and local work. Stats failures must never change the process outcome.

Verify wire compatibility, realistic worktree counts, stale publication rejection and the next summaries read without coordinator computation. Limit changes to the Vibe Kanban repository. No UI, database or deployment changes are expected.
