# Contract: resolution behavior

Public entry points are unchanged: `resolve_environment_secrets(values)` and
`server_credentials()`. The local configuration is read inside
`resolve_environment_secrets`; callers pass nothing new.

## Order for one reference

1. Local listener, if configured, bound to this credential's host, and not
   suppressed. Uses the credential's token.
2. `OP_CONNECT_HOST`, if not suppressed. Same token.
3. Service account, if configured. Only after every attempted Connect endpoint
   failed.

## Outcomes

| Local | VIP | Result |
|---|---|---|
| ok | not contacted | value |
| any failure | ok | value, no user-visible error, warn log with kind and cause |
| invalid value | not contacted | `InvalidValue`; no service account |
| any failure | any failure, service account ok | value; warn log |
| any failure | any failure, no service account | `ConnectFailed` |
| not configured | any | exactly today's behavior and messages |

## `ConnectFailed` message shape

```text
1Password lookup for <VAR> failed through the local 1Password Connect listener
(VK_OP_CONNECT_LOCAL_HOST): <cause>; and through 1Password Connect
(OP_CONNECT_HOST): <cause>
```

`<cause>` is one of the existing fixed `LookupFailure` texts. The message never
contains a token, reference, value, address, or provider output. It maps to
`ApiError::BadRequest` like the other `EnvironmentSecret` errors
(`crates/server/src/error.rs:198`).

## Suppression

Keyed per endpoint host string. A timeout suppresses only that endpoint for 60
s. A suppressed endpoint is skipped without waiting and counts as a failed
attempt. Non-timeout failures never suppress.

## Invariants

- One request per reference per endpoint per resolution.
- The same token for every endpoint; no other token substituted.
- The child process receives only `OP_CONNECT_HOST` and `OP_CONNECT_TOKEN`
  (Connect) or `OP_SERVICE_ACCOUNT_TOKEN` (service account); never both.
- No worker-side caller of the resolver.
