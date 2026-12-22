# Queue or Interrupt tasks

## Contract and independent surfaces

- [x] T001 [P] Implement process-specific handoff, competing submission guards and Rust tests in crates/server/src/routes/sessions/{mod.rs,interrupt.rs,queue.rs}.
- [x] T002 [P] Render the running choice in packages/ui/src/components/SessionChatBox.tsx and translate it in packages/web-core/src/i18n/locales/{en,es,fr,ja,ko,zh-Hans,zh-Hant}/tasks.json.
- [x] T003 [P] Route the optional target through packages/web-core/src/shared/lib/api.ts and packages/web-core/src/features/workspace-chat/model/hooks/useSessionSend.ts and its adjacent useSessionSend.test.tsx.

## Integration and validation

- [x] T004 [P] Connect the running process and shared prompt handling in packages/web-core/src/features/workspace-chat/ui/SessionChatBoxContainer.tsx after T001–T003.
- [x] T005 [P] Test running controls, keyboard and exclusions in packages/remote-web/src/test/SessionChatBox.test.tsx after T002.
- [x] T006 Format and verify the affected Rust and frontend paths after T004 and T005.
