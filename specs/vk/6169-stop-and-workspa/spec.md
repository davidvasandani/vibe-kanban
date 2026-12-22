# Recover an interrupted follow-up

Created 2026-12-22 for 6169-stop-and-workspa.

## User scenarios and testing

1. P1. A user loses the connection after the turn appears and before dispatch. Stop ends the abandoned turn as killed, clears its start record and lets the user resend without a server restart.
2. P1. An operator restarts the workspace on the affected session. Once the abandoned turn ends, exactly one continuation resumes the same session, including any queued user text.
3. P1. A stop overlaps dispatch. An active launcher or evidence that work could have begun prevents any speculative replacement.

## Functional requirements

- FR1. Require proof of non-dispatch before ending an ownerless turn. Repeated stops must preserve the recorded outcome.
- FR2. Keep the original message visible with resend guidance. Do not silently discard another queued message.
- FR3. Workspace restart must resume even when nothing can report process exit. Honor cancellation and preserve the existing stop confirmation gate.
- FR4. Preserve recovery for process groups, uncertain local spawns and worker jobs, including evidence appearing during stop.

## Success criteria

A cancelled launch test must leave zero running rows for that turn and zero stale start entries after Stop. Restart must claim one continuation at most. Tests with launch evidence must leave the original running state for the owner or recovery.

## Clarifications

Stop is explicit. It does not retry a dropped prompt automatically. The user can resend from history. A separate pending user message remains theirs. Workspace restart may resume only after stop confirmation and must yield to an existing consumer or cancellation. The local spawn window counts as possible work even before the process group is recorded. No questions remain.
