# Queue or Interrupt for new messages

Give a user composing a follow-up during an active coding turn an explicit delivery choice. Queue keeps the current turn running and remains the keyboard default. Interrupt requests an early end to that turn and submits the composed follow-up in the same session. Stop remains available independently.

Use the shared session composer and existing session execution APIs. Preserve review context, executor configuration, draft recovery, queued-message cancellation and approval behavior. Target only the active coding process shown for this session. Never interrupt a replacement process or silently overwrite queued work. A failed interrupt must be visible and leave the message available. Guard against repeated submissions and test both the running and already-ended cases.

Scope is the Vibe Kanban app. No hosting changes or global default preferences.
