# Verification: GPT-6.3 Astra (2026-12-13)

| Command | Result |
| --- | --- |
| New tests before implementation (`cargo test -p executors --lib`) | Failed as intended (`ReasoningEffort::Persistent` missing) |
| `cargo test -p executors --lib` | 373 passed, 0 failed, 1 intentional ignored (after the review fixes) |
| `cargo clippy -p executors --all-targets -- -D warnings` | Clean |
| `pnpm run generate-types` / `generate-types:check` | `shared/types.ts` and `shared/schemas/codex.json` gain `persistent`; check up to date |
| `pnpm run local-web:check`, `remote-web:check`, `web-core:check` | Pass |
| `pnpm run format`, `git diff --check` | Pass |

A `///` doc comment on the new variant made schemars emit `oneOf` for the
whole enum. A plain `//` comment keeps the schema a flat `enum`, so the
generated diff is one line.

## Runtime evidence

| CLI | Check | Result |
| --- | --- | --- |
| 0.177.4 | `model/list` | `gpt-6.3-astra` visible, efforts low…ultra, persistent |
| 0.177.4 | `exec -m gpt-6.3-astra`, low and persistent | `pong` |
| 0.171.0 (deployed) | `model/list` | absent |
| 0.171.0 (deployed) | `exec -m gpt-6.3-astra` | `The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account.` |
| 0.171.0 (deployed) | `exec -m gpt-6.2-astra -c model_reasoning_effort=persistent` | `pong`: the old client accepts the value without a parse error |

## Effort reaches the turn (after the review fix)

App-server probe replaying VK's sequence (`thread/start` config effort, then
`turn/start` with `collaborationMode`), reading the rollout's `turn_context.effort`:

| CLI / model | Mode effort | Turn effort |
| --- | --- | --- |
| 0.171.0 / gpt-6.2-astra, thread `xhigh` | `null` (before the fix) | `None` |
| 0.171.0 / gpt-6.2-astra, thread `xhigh` | no mode (control) | `xhigh` |
| 0.171.0 / gpt-6.2-astra, thread `xhigh` | `xhigh` (after the fix) | `xhigh` |
| 0.177.4 / gpt-6.3-astra, thread `persistent` | `persistent` (after the fix) | `persistent` |

## Ship gate

Open: the deployed CLI must move to ≥ 0.177.4 (shared homelab
`pkgs/codex/package.nix` pin) before GPT-6.3 Astra works from VK.
