# Feature specification · Live workspace summary counts (VAS-1458)

## User scenarios and testing

1. **P1** As an operator watching the sidebar I want to see what an agent
   changed as its turn completes. Finish a turn with edits, then one that
   clears them. Verify all three counts, including zeros, without refreshing.
2. **P2** As a user returning to the page after connectivity loss I want
   missed changes to recover. Drop an update and allow one successful poll.

## Requirements

- FR-1 Show refreshed file, addition and removal counts for the matching
  workspace in its current list. Preserve PR, approval and other metadata.
- FR-2 Deliver successful updates through the existing workspace connection.
  Do not require a successful first summary read to display a push.
- FR-3 Keep a one-minute fallback for active and archived lists. Preserve
  focus recovery, explicit refresh and last successful values on read failure.
- FR-4 Prevent older reads from undoing new results. Do not announce a
  superseded computation as current. Keep host and workspace identity isolated.

## Success criteria

With an ordinary healthy connection and refresh, the sidebar reflects the turn
within about five seconds. No extra request is needed for a push. In steady
state each list polls once per 60 seconds. A missed update is repaired by the
next successful snapshot with current data.

## Edge cases and assumptions

The workspace remains visible when stats are unavailable. Slow or failed git
work can delay fresh data. Removed workspaces must stay removed.

## Clarifications

The requested refresh concerns the diff portion of a summary. Other metadata
retains its existing sources and explicit invalidations. The five seconds run
from turn completion, subject to the existing bounded work queue. The fallback
interval concerns periodic requests only. No open questions remain.
