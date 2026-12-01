# Prior knowledge: isolated Sweetgreen Codex credentials

Task: `vk/ceea-codex-sweetgreen`

The project knowledge base is populated. Read-only recall searched
`docs/knowledge-base/INDEX.md`, relevant pages in `docs/knowledge-base/`, and
`wiki/` for Codex homes, agent profiles, credentials, and environment
inheritance.

## Relevant findings

- `docs/knowledge-base/workspace-environment-inheritance.md` establishes that
  execution secrets must be injected explicitly and execution-owned values are
  applied last. This supports a profile-local API variable but rules out using
  a profile to take ownership of Vibe Kanban's scoped `CODEX_HOME`.
- `docs/knowledge-base/cluster-mcp-runtime-connectivity.md` records that Codex
  execution uses an execution-scoped native configuration while preserving
  persistent sessions and exact project trust. Credential guidance must not
  suggest bypassing that scoped-home machinery.
- `docs/knowledge-base/codex-rollout-transfer.md` notes that `CODEX_HOME`
  contains credentials, configuration, logs, SQLite state, and sessions. It is
  therefore not a safe generic profile switch and must not be treated like an
  ordinary provider selector.
- `wiki/executor-model-catalogs.md` confirms the deployment convention: a
  scoped Codex home links to the shared credential so token rotation and model
  cache remain canonical. Interactive login is consequently a host-level
  operation, not a profile-level API-key workflow.
- `wiki/agent-picker-visibility.md` confirms that Settings → Agents profiles
  are host-scoped and stored in `profiles.json`; selecting a named profile is
  the intended user-facing boundary.
- Existing `docs/settings/agent-configurations.mdx` says profile environment
  variables override the launched process environment and presents the same
  isolation pattern for Claude providers, but it has no Codex-specific section
  or warning about OAuth versus API keys.

## Planning consequences

1. Do not document `OPENAI_API_KEY` as an isolated login mechanism; the
   deployed Codex probe disproves that assumption.
2. Explicitly reserve `CODEX_HOME` for Vibe Kanban's execution machinery.
3. Do not promise profile-local API-key or OAuth isolation; distinguish it as a
   separate capability that needs design and implementation.
4. Keep this task documentation-only unless verification disproves the current
   environment-precedence behavior.
