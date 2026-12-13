# Clarifications: vk/d069-astra-6-3

1. **Default model.** No change. VK's Default stays implicit, and Codex's own
   default (GPT-6.3 Astra on ≥ 0.177.4) applies when no model is selected.
2. **Ship gate.** The deployed Codex 0.171.0 returns "model is not supported
   when using Codex with a ChatGPT account". As in `vk/b1ec`, the PR is
   opened but not merged until the shared homelab Codex pin moves to
   ≥ 0.177.4. That pin belongs to another service, so it needs operator
   approval; the operator can also explicitly accept merging first.
3. **GPT-5.6 Sol/Terra hidden upstream.** Left advertised. Removal was not
   requested, and it would strand saved selections (constitution L).
   Recorded as a follow-up.
4. **Persistent level order.** It goes after Ultra, matching
   `supportedReasoningEfforts` order.
