# `/speckit.clarify`: isolated Sweetgreen Codex credentials

No user-supplied answer identified whether the Sweetgreen credential is an API
key or OAuth login. The specification resolves this safely by covering both
branches explicitly:

- API key: `OPENAI_API_KEY` alone is not a Codex login and does not replace the
  canonical auth linked into the execution-scoped home.
- OAuth login: do not run login against the personal canonical Codex home. A
  separately scoped auth design is required before using it.

No blocking product question remains for the documentation change.
