# `/speckit.constitution`: isolated Sweetgreen Codex credentials

The existing project constitution was refreshed by reading it in full against
this task. No constitutional amendment is needed for a documentation-only
clarification of existing behavior.

Applicable principles:

- **I (Clarity over cleverness):** give one exact, readable profile-local
  setup and state its boundary.
- **II (Test the contract):** validate the MDX and verify the documented
  environment precedence in existing code/tests.
- **III (Small, reversible steps):** document the proven limitation; do not
  build speculative multi-login plumbing.
- **VI (Don't rebuild what shipped):** reuse profile environment variables and
  profile selection.
- **IX (External agent protocols are defensive contracts):** distinguish API
  keys from Codex OAuth without claiming either is profile-isolated, and
  preserve credential redaction.
- **XXIII (Remote execution receives authoritative configuration snapshots):**
  do not repurpose or bypass the coordinator/worker configuration boundary.
- **XXV (Executor continuation artifacts move by manifest, never by home
  copy):** never suggest copying or switching a full Codex home.
- **XXIX (Settings-owned MCP materialization is executor-neutral and
  isolated):** retain execution-scoped Codex configuration ownership.

Gate result: pass. The planned change is narrow, reversible, secret-safe, and
does not alter service behavior.
