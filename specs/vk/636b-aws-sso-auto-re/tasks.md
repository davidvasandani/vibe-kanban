# Tasks

## Layer 1 (foundation)
- [x] T001 Add `unproxied_host`, `Step::McasHandoff/McasProxied`, classify_probe branch + tests — `crates/services/src/services/entra_mint.rs`

## Layer 2
- [x] T002 AWS verdict on unproxied host; `user_code_from_url`, `check_user_code`, thread expected code into drive closure + tests — `crates/services/src/services/reauth/aws.rs` (depends T001)
- [x] T003 [P] Document MCAS handling and deferred Windows MCP — `wiki/unattended-reauth.md`

## Layer 3
- [x] T004 `cargo test -p services`, `pnpm run format`, clippy on the crate
