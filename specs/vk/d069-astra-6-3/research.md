# Research: GPT-6.3 Astra

## Method (2026-12-13)

- `npm view @openai/codex`: latest is 0.177.4 (2026-12-12). Unpacked
  `@openai/codex@0.177.4-linux-x64` into an isolated directory.
- Ran `codex app-server` with scoped `CODEX_HOME=/tmp/d069/home`. Its
  `auth.json` symlinks the shared credential. Called `initialize`, then
  `model/list {includeHidden:true}` on both 0.177.4 and the deployed
  `$VIBE_CODEX_COMMAND` (0.171.0).
- Smoke test: `codex exec -m gpt-6.3-astra "Reply with exactly the word:
  pong"` on both CLIs.

## Findings

| ID | 0.171.0 lists | 0.177.4 lists | Hidden | Efforts |
| --- | --- | --- | --- | --- |
| gpt-6.3-astra | no | yes (isDefault) | no | low, medium, high, xhigh, max, ultra, persistent |
| gpt-6.2-sol / astra, 6.1-terra / sol, 6-astra / sol | yes | yes | no | low–ultra |
| gpt-6-luna, gpt-5.6-luna | yes | yes | no | low–max |
| gpt-5.6-sol / terra | yes | yes | **yes** (new) | low–ultra |
| gpt-reserve, codex-auto-review | yes | yes | yes | low–max |

| Smoke | Result |
| --- | --- |
| 0.171.0, gpt-6.3-astra, low | `ERROR: The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account.` |
| 0.177.4, gpt-6.3-astra, low | `pong` |
| 0.177.4, gpt-6.3-astra, persistent | `pong` (header shows `reasoning effort: persistent`) |

The `persistent` description is "Keep working on long-running tasks". The
`ultra` description is "Maximum reasoning with automatic task delegation".

## Decisions

- Label "GPT-6.3 Astra" (VK spaced style; vendor uses "GPT-6.3-Astra").
- Effort order follows `supportedReasoningEfforts`.
- Add a typed `Persistent` variant rather than making the field a free-form
  string. That keeps the schema-validated profile contract (III).
- Keep GPT-5.6 Sol/Terra (see `clarifications.md`).
- No dependency changes.
