# Plan: MCAS-proxied AWS SSO re-auth

Constitution check: III (small, reversible; generalises existing host check), II (unit tests per FR), no frontend/remote/shared-type impact. Credential rule (wiki/unattended-reauth.md): credentials only to exact Entra origins — unchanged.

## Files
- `crates/services/src/services/entra_mint.rs`
  - `pub(crate) fn unproxied_host(host:&str)->&str`: strip a trailing `.mcas.ms` (exact label boundary).
  - `Step::{McasHandoff, McasProxied}`; `classify_probe` returns them for non-Entra origins whose host is `*.mcas.ms` (`.access.mcas.ms` => handoff). Never for Entra origin; drive() takes no action on them (wait).
- `crates/services/src/services/reauth/aws.rs`
  - `aws_page_verdict(p, expected_code: Option<&str>)`: host check on `unproxied_host`; confirm click gated by `check_user_code`.
  - `user_code_from_url(url)` extracts the code from the device URL; passed into the drive closure.
- `wiki/unattended-reauth.md`: MCAS notes + deferred Windows MCP.

## Risks
- Page text truncated to 900 chars: code is near top of the page; if absent we wait.
- MCAS host patterns beyond suffix form unseen; the Unknown label would still surface them.
