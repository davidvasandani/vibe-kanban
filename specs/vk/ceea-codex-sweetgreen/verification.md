# Verification: isolated Sweetgreen Codex credentials

## Runtime contract probe

- Deployed binary: `codex-cli 0.171.0`.
- A clean temporary `CODEX_HOME` with a non-secret placeholder
  `OPENAI_API_KEY` returned `Not logged in` from `codex login status`.
- `codex login --help` states that `--with-api-key` reads the variable from
  standard input; login persists the resulting state rather than treating the
  environment variable alone as an active login.

The temporary directory was removed after the read-only probe. No real
credential was read, written, or printed.

## Documentation checks

- `pnpm install --frozen-lockfile` — completed.
- `pnpm --filter @vibe/web-core exec prettier --check
../../specs/vk/ceea-codex-sweetgreen/*.md` — passed. The legacy MDX page was
  kept to a targeted 20-line insertion rather than bulk-reformatted.
- `pnpm --filter @vibe/web-core exec prettier
../../docs/settings/agent-configurations.mdx >/dev/null` — passed, confirming
  the changed MDX parses without rewriting the legacy page.
- `git diff --check` — passed.
- Secret-pattern scan for API-key and bearer-token shaped values — no match.

No runtime source or deployment file changed.
