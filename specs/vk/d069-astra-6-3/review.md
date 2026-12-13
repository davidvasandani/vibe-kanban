# Codex review: vk/d069-astra-6-3

Reviewer: `codex review` (deployed Codex 0.171.0, model `gpt-6.2-astra`,
effort high).

## Round 1 (`--commit ee17ca30`)

| # | Finding | Verdict | Action |
| --- | --- | --- | --- |
| 1 | [P1] `turn/start` collaboration mode sends `reasoning_effort: None`, so Persistent is discarded | **Confirmed, pre-existing, and wider:** it affected every effort on every VK Codex turn. Probe: thread `xhigh` → rollout `turn_context.effort = None`; control without `collaborationMode` → `xhigh` | Fixed in 183795d9. The client records the effort from the thread/start, fork or resume response and repeats it in every collaboration mode. Re-probe: `xhigh` (0.171.0) and `persistent` (0.177.4) reach `turn_context` |
| 2 | [P1] Entry advertised on launchers that can't run it (deployed 0.171.0; npx fallback 0.144.1) | Confirmed | Ship gate: the PR is held until the homelab Codex pin is ≥ 0.177.4. The npx fallback pin is Renovate-managed, the same arrangement under which 6.2/6.1 shipped |
| 3 | [P2] Default effort shows High; the model's default is Medium | Confirmed for 6.3 | Fixed: Medium marked `is_default`, asserted in the catalog test. Other models' defaults are a pre-existing follow-up |
| 4 | [P2] Inherited Persistent carried to an older model on a model-only override | Plausible, pre-existing (Ultra → Luna has the same shape). 0.171.0 ran `gpt-6.2-astra` with `persistent` without error | Follow-up, not in scope |

## Round 2 (`--base origin/main`)

Finding 1 was not raised again. Findings 2 and 4 repeated (same dispositions).
New:

| # | Finding | Verdict | Action |
| --- | --- | --- | --- |
| 5 | [P2] Rendered picker reverses catalog order, so Astra isn't at the top | Existing deliberate presentation: `sortByRecency(…, 'bottom')` puts catalog-first nearest the trigger for every executor, 6.2 Astra included | No code change. FR-1 wording corrected |

No remaining finding needs a code change. The only blocker is the ship gate.
