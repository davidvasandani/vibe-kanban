# Feature Specification: AWS SSO re-auth through MCAS-proxied pages

**Feature dir**: `specs/vk/636b-aws-sso-auto-re/`
**Created**: 2026-12-20
**Status**: Draft
**Input**: AWS SSO unattended re-auth must recognise Defender for Cloud Apps (`*.mcas.ms`) proxied sign-in pages, name each step in the transcript, verify the device user code before confirming, and keep credentials out of logs. Windows MCP driven sign-in is deferred.

## User Scenarios & Testing

### User Story 1 - Unattended re-auth completes through MCAS (P1)
An operator (or the sweep) re-authenticates `aws-sso:ai-foundry`. The browser lands on `access.mcas.ms/aad_login` and the AWS page served from `signin.aws.mcas.ms`. The run treats them as the hand-off and the AWS device page, confirms, and finishes.

**Why**: Every run since 2026-12-16 times out at 240s.
**Independent Test**: Unit-test the page verdict on proxied URLs and text.
**Acceptance**:
1. **Given** the AWS "Confirm and continue" page on `us-east-1.signin.aws.mcas.ms`, **When** it shows the code the CLI issued, **Then** the confirm button is clicked.
2. **Given** "Request Approved" on a proxied host, **Then** the drive finishes and the CLI's token lands in `~/.aws/sso/cache` via the running CLI.

### User Story 2 - Never confirm a foreign code (P1)
**Acceptance**:
1. **Given** a confirm page showing a different code, **Then** the run fails with a clear message and nothing is clicked.
2. **Given** the code is not yet rendered, **Then** the run waits rather than clicking.

### User Story 3 - Readable transcript (P2)
**Acceptance**: The `*.access.mcas.ms` hop is reported as `McasHandoff`, other proxied pages as `McasProxied`, never `Unknown`. No code, password or query string appears.

### Edge Cases
- Look-alike hosts (`mcas.ms.evil.example`, `evilmcas.ms`) get no click and no credentials.
- Entra credentials are still submitted only to exact HTTPS Entra origins; an MCAS page never receives them.
- Code case/whitespace differences on the page compare equal.

## Requirements
- **FR-001**: Treat a host `X.mcas.ms` as the AWS host `X` when deciding whether to approve.
- **FR-002**: Name MCAS hand-off and proxied pages as distinct steps.
- **FR-003**: Click confirm only when the issued user code is visible; fail when a different code is visible.
- **FR-004**: Transcript and errors never include the code, credentials, or URL queries.
- **FR-005**: Cache write stays the CLI's job; no new token handling.
- **FR-006**: Windows MCP routing is out of scope for this change (see Clarifications).

## Success Criteria
- `reauthenticate aws-sso:ai-foundry` succeeds unattended and `aws sts get-caller-identity --profile sweetgreen-bigdata.ViewOnlyAccess` works (verified live after deploy).
- Unit tests cover FR-001..004.

## Clarifications
- Windows MCP: deferred. The endpoint returned 502 on 2026-12-19/20, the backend has no MCP-client path to it, and a driver cannot be tested blind. This change is the fallback path the request asks for. Follow-up task once the endpoint is reachable.
- Whether MCAS conditional access is why a managed Windows device is wanted is unverified; flagged as an open question in the PR.
- Missing code on the confirm page: wait (no click), the 240s budget then reports the timeout.
