# Contract: host configuration

Read from the Vibe Kanban server's process environment. The values are
non-secret addresses. None is read from organization Env Vars.

| Variable | Required | Value |
|---|---|---|
| `VK_OP_CONNECT_LOCAL_HOST` | no | `http(s)://host[:port]` of this host's own Connect listener |
| `OP_CONNECT_HOST` (ambient, already set) | yes, if the above is set | The operator's VIP URL that the listener replicates. It is the binding: the local attempt runs only for a credential whose normalized host equals it. |

## Rules

- `VK_OP_CONNECT_LOCAL_HOST` unset or blank: no local attempt, no log line, no
  delay. The ambient `OP_CONNECT_HOST` is not inspected.
- Local set and ambient `OP_CONNECT_HOST` missing, blank or invalid: a
  configuration error naming the variable. The value is not echoed. Lookups
  that would use Connect fail until the host is fixed.
- Invalid local value (scheme other than http/https, no host, userinfo, query,
  fragment, or `0.0.0.0`/`::`): the same error.
- Normalization: lowercase scheme and host, remove the default port and a
  trailing slash.
- Local equal to the VIP after normalization: treated as no local address.
- A credential whose `OP_CONNECT_HOST` differs from the ambient
  `OP_CONNECT_HOST`: the local attempt is skipped and only that credential's
  own host is contacted. This applies to organization tokens. The operator
  token (`server_credentials`) always carries the ambient host, so it always
  qualifies.

## Nix (homelab)

| Host role | `VK_OP_CONNECT_LOCAL_HOST` |
|---|---|
| Coordinator, or any host without a listener | unset |
| Host with a listener | from the host's own listener config |

`OP_CONNECT_HOST` is already set by the module from the VIP option. The module
asserts that the local value requires the VIP and that the two differ. No token
appears in the unit environment or the Nix store.
