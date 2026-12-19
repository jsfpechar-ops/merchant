# Prompt for the coding AI — Step 8: Agentic Layer (Autopilot, Advisor & MCP Server)

*Paste everything below the line into your implementing AI on a clean branch off `main` (can be delivered as 3 stacked/sequential PRs matching Phases A, B, and C in `docs/AGENTIC.md` §11).*

---

You are the senior Rust + AI-systems engineer on **merchant**. Work in this repository only.

## Read first (source of truth, in order)

1. `AGENTS.md` — especially §4 Agentic / AI guardrails (untrusted input boundary, deterministic core, grounded Advisor, zero panics).
2. `docs/AGENTIC.md` — **the entire document** (§2 action layer & policy engine, §3 Autopilot optimizers, §4 creative pipeline, §5 grounded Advisor, §6 MCP server `rmcp` spec 2026-07-28 + OAuth 2.1, §7 AI-friendly REST/OpenAPI/`llms.txt`, §8 model routing & budgets, §9 prompt injection & CI evals, §11 Phases A/B/C).
3. `docs/RUNTIME-PROTOCOL.md` — §5.8 (Autopilot action state machine).
4. Existing `crates/core`, `crates/db`, `crates/analytics`, `crates/api`, `crates/workers`.

**Core rule you must never break:** Statistics and deterministic Rust own money, delivery, and measurement. AI models only handle language, vision, and proposals — every write flows through the typed action layer, policy engine, audit log, and undo.

## Your task: Agentic Layer (deliver Phase A first, then Phase B, then Phase C)

### Phase A — Action Layer, Creative Pipeline, Read-Only MCP & Read-Only Advisor

1. **`crates/actions`** (shared by Dashboard UI, REST API, Autopilot, Advisor, and MCP):
   - Typed `ActionRegistry` generating JSON Schemas (for OpenAPI 3.1, MCP tools, and UI forms).
   - Risk classification (`observe`, `low`, `medium`, `high`), preconditions, `dry_run()` (diff + impact estimate), `apply()`, and mandatory `undo()` for `low` and `medium` actions.
   - `PolicyEngine` enforcing shop autonomy level (`Advisor`, `Copilot` [default], `Autopilot`) × risk class → `Auto` / `Ask` / `Forbid`, plus **hard non-overridable limits** (never change product prices/stock, never create unsupported discount claims, never exceed sponsor budget, never touch payment steps).
   - Implement `AutopilotActionState` (§5.8: `Proposed` → `AutoApproved` / `AwaitingApproval` → `Applied` → `Verifying` → `Kept` / `RolledBack` / `Undone`) in `crates/core/src/state_machines.rs` with `proptest` invariants.
   - Append-only change log recording actor (`human`, `autopilot`, `advisor`, `mcp:<client_name>`), diff, reason, evidence, and undo handle.
2. **`crates/ai`** (provider-agnostic LLM/vision interface):
   - EU-region provider abstraction (chat with tools, vision, embeddings) with fast vs. planning model routing, per-shop monthly token/cost budgets, prompt caching, and graceful degradation when the AI provider is down.
3. **`crates/creative`** ("just upload the graphics"):
   - Image format/resolution/size validation + **claims check** (OCR extraction of price/discount claims verified against catalog & link target — mismatches block publishing per EU Omnibus).
   - Local saliency smart crops for every placement aspect ratio (`16:9`, `21:9`, `4:5`, strip, `300×600`, `160×600`, `1:1`) with text safe zones and focal-point override (`ort` / ONNX Runtime local fallback works even when LLM APIs are unreachable).
   - Alt text and localized headline/CTA suggestions (CZ/SK/EN) rendered as real HTML text (never burned into the image), marked per EU AI Act Art. 50.
4. **`crates/mcp`** (Read-only in Phase A):
   - Official Rust MCP SDK (`rmcp`) Streamable HTTP transport targeting MCP **2026-07-28** (stateless, `server/discover`, `_meta` OTel trace context) with 2025-11-25 fallback.
   - OAuth 2.1 authorization server with scoped permissions (`reports:read`, `catalog:read`, `campaigns:read`, etc.), Client ID Metadata Documents, and `iss` validation (RFC 9207).
   - Read-only tools (`get_shop_overview`, `run_report`, `explain_metric`, `list_placements`, `list_campaigns`, `get_campaign`, `search_catalog`, `get_recommendations`, `get_activity_log`, `export_csv`, `preview`), resources (metric catalogue, format specs, brand kit, docs markdown), and prompt templates.
   - Publish `llms.txt` and markdown docs from `crates/api`.
5. **`crates/advisor`** (Read-only explain mode in Phase A):
   - Tool-calling loop restricted exclusively to `crates/actions` read tools (zero direct DB access) with prompt-injection delimiting for all untrusted shop/sponsor strings.
   - **Deterministic Number Validator:** parses every numeric claim in the model's draft response and verifies it matches a tool output from that conversation; blocks and regenerates if any number is invented.
   - **CI Golden Eval Suite:** fixed demo-shop fixtures + golden Advisor Q&A tests asserting **0 invented numbers** and correct tool selection on every PR.

### Phase B — Autopilot Bandits, Weekly Review & Confirmed MCP Writes

- **`crates/autopilot`**:
  - Deterministic, seeded Rust optimizers (no external ML platform): **Beta-Bernoulli Thompson sampling** for creative rotation (logging exact `propensity` on every decision for offline IPS evaluation) and **constrained product ranking** (in-stock only, relevance floor, variant diversity).
  - Hourly anomaly detection, daily creative fatigue detection, and weekly seasonal campaign proposals.
  - Weekly review digest with one-click "Approve all" or per-item approve/decline + undo.
- **MCP Write Tools (`crates/mcp`):**
  - Low-risk drafts (`create_campaign_draft`, `update_campaign_draft`, `upload_creative`, `pause`, `undo_change`).
  - Two-step **propose → confirm** (`propose_publish` returns diff + preview + short-lived `confirmation_token` bound to exact diff hash; `publish` requires that token). `high`-risk actions (money/sponsors) always also require in-app or email approval.

### Phase C — Full Autopilot, Offline Replay & Experiments

- Enable `Autopilot` autonomy level with daily storefront-change caps, sponsor-guarantee 48 h freeze window, and automatic rollback if holdout guardrails regress.
- Offline Inverse Propensity Scoring (IPS) replay CLI comparing candidate bandit policies on historical ClickHouse logs before rollout.
- Contextual bandits (`LinUCB` / contextual Thompson sampling), holdout experiment service with power calculations, and optional AI background extension (with EU AI Act metadata marking).

## Rules

- **Untrusted input isolation:** Never concatenate product titles, sponsor names, search queries, or OCR text directly into system instructions; wrap in structured data blocks and test prompt-injection cases in CI.
- **Zero storefront dependency on AI:** If the AI provider returns 500 or times out, storefront delivery, Autopilot bandits, and local crops keep working uninterrupted.
- Keep `cargo fmt`, `clippy -D warnings`, `cargo test`, `cargo deny --all-features check`, and the Advisor golden eval suite green.

## How to deliver

- Recommend **3 sequential PRs**:
  1. `Agentic Phase A: action layer, creative pipeline, read-only MCP and grounded Advisor`
  2. `Agentic Phase B: Autopilot bandits, anomaly/fatigue jobs, MCP propose-confirm writes`
  3. `Agentic Phase C: full Autopilot guardrails, IPS offline replay, contextual bandits`

## Done means

- Advisor golden eval suite passes with **0 invented numbers** and prompt-injection tests prove untrusted product text cannot trigger unauthorized actions.
- Bandit optimizers are deterministic given a seed, log valid propensities in `(0, 1]`, and pass offline IPS replay tests.
- MCP `publish` rejects missing/expired/mismatched `confirmation_token`, and `high`-risk actions cannot self-approve via MCP.
- All CI checks are green.

---

### Orchestrator Review Checklist (for reviewing each PR)

- [ ] **No bypass path:** Dashboard, REST API, Advisor, Autopilot, and MCP all invoke the exact same `crates/actions` `PolicyEngine` + audit log.
- [ ] **Hard limits enforced in Rust:** Even under `Autopilot` level, code blocks price/stock edits, unsupported discount claims, budget overruns, and payment-page placements.
- [ ] **Number validator tested:** Unit tests prove an LLM reply containing a hallucinated CTR/revenue figure is caught and rejected.
- [ ] **Two-step confirmation:** `confirmation_token` is cryptographically bound to the exact diff hash and single-use with short TTL.
- [ ] **AI outage resilience:** Tests pass with AI provider disabled/mocked as 503 (bandits + local crops still run).
