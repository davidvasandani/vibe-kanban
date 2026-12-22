# Queue or Interrupt for new messages

## User scenarios and acceptance criteria

1. **P1, correction.** While the agent works on a wrong assumption, I can type a correction and choose Interrupt. Only the displayed turn stops. The correction starts once in that session with my selected settings and review context.
2. **P1, additional work.** When my message can wait, Queue or keyboard submission lets the current turn continue. I can cancel a queued message to edit it. Stop remains a separate action.
3. **P1, safe failure.** If the target has changed or stopping cannot be confirmed, I see a reason, retain my draft and can decide how to proceed.

## Functional requirements

- FR1. Offer Interrupt for a sendable running-session draft, including review context. Keep idle, pending, queued, edit and approval controls intact.
- FR2. Only an explicit Interrupt may end a turn to send a follow-up. Never stop a different session, helper or replacement turn. Do not reset files or replace an existing queued message.
- FR3. Prevent repeated submission while pending. Clear the submitted content only on acceptance. Surface a failed handoff without scheduling an implicit retry.
- FR4. Reject an already-ended target before issuing a stop. If the target finishes naturally during cancellation, allow continuation only after confirmed settlement and only if no newer turn or queued work intervened.

## Success criteria

Rendered checks distinguish the two actions. Lifecycle checks prove that only the intended turn can be interrupted and that uncertain cancellation cannot start a second turn.

## Clarifications

Interrupt means stop and send a new turn, across executors. Queue stays the keyboard default. There is no per-user preference change. No open questions remain.
