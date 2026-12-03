# Data Model: Local-first 1Password Connect reads

No database, API-type or `shared/types.ts` change. All types are private to
`crates/services/src/services/environment_secrets.rs`, except the error
variants, which are public like their siblings.

## LocalConnect (new, from process environment)

| Field | Type | Notes |
|---|---|---|
| `local` | normalized URL string | From `VK_OP_CONNECT_LOCAL_HOST`. |
| `for_host` | normalized URL string | The ambient `OP_CONNECT_HOST` (the operator's VIP), read at resolve time. |

`Option<LocalConnect>`: `None` when `VK_OP_CONNECT_LOCAL_HOST` is unset or
blank, or equals the VIP. `Err(LocalConnectConfig)` when it is set but the
ambient `OP_CONNECT_HOST` is missing or invalid. Created per resolution,
not stored. Never serialized or logged.

## Credentials (changed)

```text
Credentials {
    connect: Option<ConnectCredential>,   // was Option<(String, String)>
    service_account: Option<String>,
}
ConnectCredential { token: String, endpoints: Vec<Endpoint> }   // 1 or 2 entries
Endpoint { host: String, kind: EndpointKind }                   // Local | Vip
```

- `endpoints` is `[Local, Vip]` or `[Vip]`. `Vip` is always last and always
  present when Connect is configured.
- All endpoints share `token`.

## ConnectBreaker (unchanged)

`silent_until: HashMap<host string, Instant>`. Local and VIP are separate keys.

## Errors (additions)

| Item | Fields | Message names |
|---|---|---|
| `Via::ConnectLocal` | none | `VK_OP_CONNECT_LOCAL_HOST` |
| `EnvironmentSecretError::ConnectFailed` | `variable: Option<String>`, `local: LookupFailure`, `vip: LookupFailure` | the env var, both inputs, one cause each |
| `EnvironmentSecretError::LocalConnectConfig` | `variable: &'static str` | the variable name only |

No error field holds an address, token, reference or value.

## State transitions per reference

```text
for endpoint in [Local?, Vip]:
    silent?            -> record failure, next
    Ok(value)          -> return value
    InvalidValue       -> return InvalidValue (terminal)
    other / timeout    -> record failure (mark_silent on timeout), next
service account present -> try it
else                    -> ConnectFailed (two endpoints) or ReadFailed (one)
```
