# Plan
1. entra_mint.rs: add `unproxied_host`, `is_mcas_host`, Step::{McasHandoff,McasProxied}; classify_probe returns them for non-Entra origins; tests.
2. aws.rs: use unproxied host in `aws_page_verdict`; add expected-code parameter + `check_user_code`; thread code from `parse_device_prompt`; tests.
3. wiki/unattended-reauth.md: MCAS note, deferred Windows MCP.
4. cargo test -p services (reauth, entra_mint), pnpm run format.
5. Codex review, wiki, PR, merge.
