# Interrupt delivery plan

See [spec](spec.md) and [prior knowledge](prior-knowledge.md).

## Design

- Rust/Axum. Add a session route in crates/server/src/routes/sessions, taking the existing follow-up body plus the targeted process ID in the URL. Reuse executor checks and immediate follow-up dispatch. Reject resets, blank prompts, queued work and stale targets before stopping. Reserve the session against competing submissions while stopping. Release admission while waiting for stop and finalization, then revalidate under admission. Fail closed on uncertain evidence or a bounded settlement timeout.
- React/TypeScript. Keep Queue and Stop, add a localized Interrupt action in packages/ui/src/components/SessionChatBox.tsx. Derive the exact running agent ID from the existing process stream in web-core. Pass it through the ordinary send handler, useSessionSend and sessionsApi. Keep draft cleanup conditional on execution success. Disable automatic recovery for an interrupt failure.
- Test admission and terminal states with Rust tests, and exercise actions and exclusions in remote-web Vitest. Format and check the shared UI and both clients.

## Constitution check

II, III, IV, XII, XVIII and XXVIII apply. Reuse process-specific stop and session admission. Never report acceptance before actual dispatch. Keep state in existing execution rows and drafts. No schema, deployment or executor protocol changes.
