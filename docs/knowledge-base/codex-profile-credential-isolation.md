# Codex profile credentials are not login stores

Contributing task: `vk/ceea-codex-sweetgreen`

A named Vibe Kanban Codex profile controls executor settings and process
environment. It does not, by itself, own an independent Codex login.

## Environment input is not saved-login isolation

Codex 0.171.0 reports `Not logged in` when a clean home contains only an
`OPENAI_API_KEY` environment variable. Its `login --with-api-key` command reads
the key from standard input and persists login state. This probe does not prove
request-time precedence when an environment key and saved login coexist. Never
turn it into such a claim.

The safe conclusion is narrower: a profile variable does not establish a
separate persisted login and cannot guarantee account isolation while another
credential source is available.

## Clustered and local homes differ

Clustered workers replace a profile-supplied `CODEX_HOME` with an
execution-owned scoped home. On file-backed deployments, the overlay links the
canonical `auth.json` into that home along with other persistent assets. Local
execution passes the merged profile environment to Codex, so it may honour a
profile `CODEX_HOME`.

That local behavior is not a portable profile contract. A recipe that works by
redirecting a local home fails on clustered workers and can bypass Vibe
Kanban's continuation, MCP, and configuration ownership.

## Safe product contract

Until Vibe Kanban explicitly supports profile-specific authentication:

- do not describe a named Codex profile as an isolated identity;
- do not recommend `OPENAI_API_KEY` or `CODEX_HOME` as an isolation recipe;
- tell users to remove any already-saved overrides from the second profile;
- do not run `codex login` against the canonical personal home; and
- pause work that requires the second identity.

Real support must materialise the selected profile's credential only inside
that execution's scoped home, preserve continuation and configuration state,
avoid copying or replacing canonical credentials, define cleanup and redaction,
and behave consistently across local and clustered execution.
