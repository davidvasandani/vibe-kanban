# AWS SSO auto re-auth: MCAS-proxied sign-in pages (636b)

## Problem
`reauthenticate aws-sso:ai-foundry` fails with "sign-in did not finish within 240s".
Defender for Cloud Apps (MCAS) now proxies the AWS sign-in, so the driver lands on
`*.mcas.ms` hosts (`sweetgreen-com.access.mcas.ms/aad_login`,
`us-east-1.signin.aws.mcas.ms/platform/<id>/login`). `aws_page_verdict` only accepts
real AWS hosts and `classify_probe` only knows Entra origins, so both return
Continue/Unknown, nothing is clicked, and the loop idles until the deadline.

## Design (this change)
1. `entra_mint`: `unproxied_host(host)` strips the `.mcas.ms` suffix (MCAS appends it
   to the original host; `access.mcas.ms` is the Entra hand-off, which carries the
   tenant as a dashed prefix).
2. New steps `McasHandoff` (host `*.access.mcas.ms`) and `McasProxied` (any other
   `*.mcas.ms`) so the transcript names them. Neither receives credentials: Entra
   handling still requires an exact HTTPS Entra origin.
3. `aws::aws_page_verdict` evaluates the AWS host check on the unproxied host.
4. User-code check: the confirm click requires the code the CLI issued to be on the
   page. A different code => Fail (never confirm a foreign code). Code not shown yet
   => keep waiting. The expected code comes from the device URL the CLI printed.
5. Transcript never contains the code (redacted URL; the check compares in memory only).

## Out of scope / deferred
- Windows MCP driven sign-in. `windows-mcp` returned 502 from its Cloudflare endpoint
  on 2026-12-19/20; its tool schema cannot be inspected or tested, and the backend has
  no MCP-client path to it. Building a driver blind would be unverifiable. The
  host-recognition fix is the fallback the task asks for and ships first.
- Whether MCAS/conditional access is why a managed device is wanted: unverified from
  here; stated as a question in the PR.
- The cache `~/.aws/sso/cache` is written by the running `aws sso login` child, which
  polls throughout; nothing extra is needed on the Playwright path.

## Acceptance
Unit tests: mcas host mapping, step names, AWS verdict on proxied hosts, code match /
mismatch / absent, lookalike hosts (`mcas.ms.evil.example`, `evilmcas.ms`) rejected.
