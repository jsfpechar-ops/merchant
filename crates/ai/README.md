# sc-ai

One provider-agnostic AI interface with EU-only processing and a per-shop budget
(`docs/AGENTIC.md` §8).

- `AiProvider` covers chat with tools, vision and embeddings.
- `AiRouter` routes fast work (classification, alt text, claims extraction) to a small model and
  planning/Advisor work to a large one.
- `AiConfig::validate` refuses a deployment that is not `DataRegion::Eu` or that permits training on
  customer data.
- `BudgetGuard` checks `ai_usage_ledger` before a call and records exact integer minor-unit cost
  afterwards, so a shop can never overspend its plan.
- `OpenAiCompatibleProvider` talks to any EU-hosted OpenAI-compatible endpoint
  (`AI_BASE_URL`, `AI_API_KEY`).

**Degradation is a feature.** `DisabledProvider` answers `503` and `AiError::is_degraded()` tells
callers to continue without AI: crops still come from local saliency, and Autopilot keeps pacing.

```sh
cargo test -p sc-ai
```

The tests use scripted and disabled providers only: no network, no API key, no clock.
