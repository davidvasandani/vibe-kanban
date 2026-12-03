# Contract: host configuration

Read from the Vibe Kanban server's process environment. Both values are
non-secret addresses. Neither is read from organization Env Vars.

| Variable | Required | Value |
|---|---|---|
| `VK_OP_CONNECT_LOCAL_HOST` | no | `http(s)://host[:port]` of this host's own Connect listener |
| `VK_OP_CONNECT_LOCAL_FOR_HOST` | yes, if the above is set | The VIP URL that listener replicates. Must equal the credential's `OP_CONNECT_HOST` after normalization for the local attempt to run. |

## Rules

- Both unset or blank: no local attempt, no log line, no delay.
- Exactly one set: a configuration error naming the variable. The value is not
  echoed. Lookups that would use Connect fail until the host is fixed.
- Invalid value (scheme other than http/https, no host, userinfo, query,
  fragment, or `0.0.0.0`/`::`): the same error.
- Normalization: lowercase scheme and host, remove the default port and a
  trailing slash.
- Local equal to the VIP after normalization: treated as no local address.
- A credential whose `OP_CONNECT_HOST` differs from `..._FOR_HOST`: the local
  attempt is skipped and only that credential's own host is contacted. This
  applies to organization tokens and to the operator token alike.

## Nix (homelab, unverified)

| Host role | `VK_OP_CONNECT_LOCAL_HOST` | `VK_OP_CONNECT_LOCAL_FOR_HOST` |
|---|---|---|
| Coordinator, or any host without a listener | unset | unset |
| Host with a listener | from the host's own listener config | from the existing VIP option (same source as `OP_CONNECT_HOST`) |

The module asserts that the pair is set together and that the two values
differ. No token appears in the unit environment or the Nix store.
