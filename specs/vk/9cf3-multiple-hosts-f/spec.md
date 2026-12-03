# Feature Specification: Local-first 1Password Connect reads

**Feature dir**: `specs/vk/9cf3-multiple-hosts-f/`
**Status**: Draft

## Summary

Vibe Kanban turns 1Password secret references into values when it launches an
agent. When an organization uses 1Password Connect, the lookup goes to one
configured Connect endpoint, the organization's `OP_CONNECT_HOST`, which in a
multi-host deployment is a shared virtual IP (VIP). Each host may also run its
own Connect listener. Today every host sends its lookups to the VIP, even when
a listener sits on the same machine. If the VIP is unreachable, launches fail
although a working local listener exists.

This feature adds an optional, operator-configured local listener address on
the host. When it is set, the host that performs the resolution tries that
listener first. If the lookup through it fails, the host retries once through
`OP_CONNECT_HOST`. When it is not set, the host skips the local attempt.
Installations with a single endpoint behave exactly as before. The same
Connect token is used for both attempts, and no credential appears in logs or
errors (constitution XLV, LV, XXIII).

## User Stories

- As an operator running several hosts, I want each host to read secrets from
  its own Connect listener first, so that launches stay fast and keep working
  when the shared VIP is down or distant.
- As an operator, I want a host whose local listener is down to fall back to
  the VIP automatically, so that one broken listener does not block launches.
- As an operator with a single Connect endpoint, I want nothing to change, so
  that I do not have to reconfigure anything.
- As a security-conscious admin, I want the fallback to reuse the same
  authorized token and never log or return it, so that adding an endpoint adds
  no exposure.
- As an operator whose launch failed, I want the error to say that both
  endpoints failed and why, so that I can tell a local fault from a VIP fault.

## Functional Requirements

- FR-1: A host may have an optional local Connect listener address, supplied
  by the operator in host-level configuration (the server environment, as the
  Connect token file setting is today). Nothing is derived from a fixed
  loopback address, and the address is never taken from organization Env Vars.
- FR-2: The VIP is the existing organization `OP_CONNECT_HOST`. It keeps its
  meaning and its validation. The local address only adds an earlier attempt.
- FR-3: When a local address is configured, the host that resolves a reference
  attempts it first, before `OP_CONNECT_HOST`.
- FR-4: When no local address is configured, the local attempt is skipped
  without delay. This is the case on the coordinator and on any host that runs
  no listener. No connection is tried and nothing is logged as a failure.
- FR-5: `op read` reports lookup failures without a reliable cause, so a local
  failure is treated as opaque. Any failed lookup through the local listener
  (the command could not start, exited with an error of any kind, or stayed
  silent past the attempt timeout) is retried once through `OP_CONNECT_HOST`.
  A successful retry yields the value with no user-visible error. The error
  classification from `op` is not used to decide whether to retry.
- FR-6: If the local attempt succeeds, the VIP is not contacted.
- FR-7: A value that was read but cannot be used (too large, contains a NUL
  byte, or is not valid UTF-8) is terminal. It is not retried through the VIP
  and not passed to the service account, as today.
- FR-8: Both attempts use the Connect token the organization selected. No
  other token is substituted, and a token that is missing or invalid is
  reported exactly as it is today. Both Connect settings stay a required pair.
- FR-9: The existing fallback to a service-account credential, and the existing
  handling of invalid or empty configured values, are unchanged. The service
  account is tried only after every attempted Connect endpoint has failed.
- FR-10: Timeout suppression is kept per endpoint. A local attempt that times
  out suppresses only the local address, and a VIP attempt that times out
  suppresses only the VIP, each for the existing cooldown and each using the
  existing per-attempt timeout. A suppressed endpoint is skipped without
  waiting, and the other endpoint is still attempted. Failures that are not
  timeouts do not start suppression, as today.
- FR-11: Within one resolution, the same reference is not requested twice from
  the same endpoint.
- FR-12: When every endpoint fails and no service account succeeds, the error
  names the configuration input involved and a fixed cause category for each
  endpoint that was attempted, with a remedy. It never includes the token, the
  reference, the value, the local address, or the provider's raw output.
- FR-13: No log line, error, diagnostic or persisted record contains the
  Connect token or a resolved value, on any path.
- FR-14: An installation with no local address, or whose local address equals
  `OP_CONNECT_HOST`, resolves as it did before this feature, with no extra
  attempt and no extra delay.
- FR-15: A host resolves only against its own configured local address. It
  never contacts another host's listener directly, and a worker does not
  reconstruct the endpoint choice from defaults when the coordinator has
  already resolved it for that execution.

## Out of Scope

- Running, installing, or supervising Connect listeners.
- Load balancing, health checking, or ordering across more than two endpoints.
- Changing how service-account credentials are chosen or stored.
- Changing the reference syntax, the secret cache, or the Env Var settings UI.
- Moving or rotating the Connect token.

## Acceptance Criteria

- [ ] With a working local listener, a lookup succeeds and a fake VIP records
      no request.
- [ ] With a failing local listener and a working VIP, the lookup succeeds, and
      the requests arrive local first, then VIP, once each.
- [ ] A local failure of any kind that `op` reports (including not-found and
      token-rejected output) is retried through the VIP once, and the VIP
      answer is returned.
- [ ] A value that is too large, contains NUL, or is not UTF-8 from the local
      listener is returned as the existing invalid-value error, with no VIP
      request and no service-account request.
- [ ] With both endpoints failing and no service account, the lookup fails with
      an error naming the variable and a cause for each endpoint, and no
      captured log, error or output contains the token, the reference, the
      value, or the local address.
- [ ] With no local address configured, there is no local attempt and no extra
      delay, and the requests, results and errors match those before the
      change.
- [ ] A silent local listener does not stop later lookups from reaching the
      VIP, and does not stop later lookups from retrying the local listener
      after its cooldown. A silent VIP behaves the same toward the local
      listener.
- [ ] Service-account fallback and invalid-value cases keep their existing test
      results unchanged.
- [ ] The documentation for the Connect settings describes the optional local
      address, local-first resolution, and the case with no local address.

## Open Questions

None. These were resolved from repository evidence:

- Local address: optional and operator-configured on the host (FR-1, FR-4).
- VIP: the existing `OP_CONNECT_HOST` (FR-2).
- What counts as unavailable: every failed `op read` lookup, because its cause
  is opaque (FR-5). Invalid decoded values are terminal (FR-7).
- Timeouts: the existing 10 s attempt timeout and 60 s cooldown, kept per
  endpoint (FR-10).
- Hosts without a listener: skip the local attempt (FR-4).

The exact name of the host setting is a planning detail, not a spec question.

## Notes

- Output path: the command named `specs/vk/723d-don-t-run-auto-f/spec.md`. That
  file holds a different feature's finished spec, so this spec lives next to
  its technical spec instead.
- Branch: stays on `vk/9cf3-multiple-hosts-f`, as requested. Nothing was
  committed.
- Clarification evidence: `crates/services/src/services/environment_secrets.rs`
  (per-host `ConnectBreaker` with a 10 s attempt timeout and 60 s cooldown;
  `op read` failures classified from stderr; `InvalidValue` returned before any
  fallback; Connect host and token read only as an organization literal pair;
  the server-level Connect token file) and
  `docs/settings/organization-settings.mdx`. The `../homelab` repository was
  not readable from this session, so the deployment facts taken from the
  request (the existing `OP_CONNECT_HOST` VIP, an optional per-host listener)
  are not checked against it. Confirm them there before planning.
- Review note: this revision drops the earlier rule that not-found and
  token-rejected answers are never retried. `op` hides the real cause, and a
  local listener can fail for reasons the VIP does not share, so every failed
  lookup retries once.
