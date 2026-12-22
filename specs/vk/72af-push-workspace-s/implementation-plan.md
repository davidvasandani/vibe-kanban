# VAS-1458 · Implementation sequence

1. Add bounded notifications at the shared cache publication point. Include
   queued and remote-sync results and exclude invalidated computations.
2. Assign matching HTTP rows and stream updates comparable
   revisions. Generate the shared TypeScript contract from Rust.
3. Subscribe before the workspace snapshot, route by current membership, and
   deliver counts as a sibling JSON Patch map. Keep workspace patches lossless.
4. Prefer newer pushes for diff fields in useWorkspaces. Retain initial fetch,
   focus recovery and request timeout. Set both fallback timers to one minute.
5. Exercise the cache, stream, sidebar and polling races. Format, run checks,
   independently review, document the contract and merge through a PR.
