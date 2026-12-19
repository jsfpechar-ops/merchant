# merchant — Agentic design: Autopilot, Advisor and MCP

*Status: proposed, December 2026. Companion to `ARCHITECTURE.md` and `AD-SERVING.md`.*

---

## 0. The idea in one paragraph

**The shop owner uploads graphics (or nothing at all) and approves. We do the rest**, like a good marketing manager and ads manager working full-time for every shop:

- set up placements
- crop and adapt creatives
- write alt text and headlines
- schedule seasons
- rotate what works
- swap sold-out products
- fix broken slots
- pace sponsors
- report

Two parts deliver this, both built on **one action layer**:

| Part | What it is | How it decides |
|---|---|---|
| **Autopilot** | Background jobs that set up and optimize every shop continuously | **Statistics and rules for numbers** (bandits, pacing, anomaly detection); **AI models for images and language** |
| **Advisor** | A chat and an insights feed: explains, plans, proposes | An AI model with tools; **every number comes from a tool, never from the model** |

**The same action layer is exposed through an MCP server and a REST API**, so the owner's own AI (Claude, ChatGPT, Cursor), an agency's agents or our Advisor can all do anything a human can do in the dashboard, within the same permissions and guardrails.

**The practical rule we never break:** AI models handle language, vision and planning. Statistics and deterministic code handle money, delivery and measurement. The model proposes; the policy engine decides; everything is logged and can be undone.

---

## 1. What the owner actually does

| Moment | Owner effort | What we do |
|---|---|---|
| **Install** (2 minutes) | Click "Accept plan" | We crawl the shop: catalog, categories, bestsellers, stock, template, languages, existing GA4 and consent tool. We propose a complete setup: which placements, product carousels per page type, a seasonal calendar for the next 90 days, and the house fallbacks. The preview shows it on their real shop. |
| **Upload graphics** (whenever) | Drag images in, optionally type "Spring sale −20% on garden" | Quality check, claims check, smart crops for every placement size, alt text, headline and button suggestions (CZ/SK/EN), link target suggestion, schedule suggestion, and variants ready for testing (section 4) |
| **Weekly review** (1 minute) | Read one email or screen; "Approve all" or tap individual items | "What I did and why" (with undo), results vs last week, 3–5 proposals ranked by expected impact |
| **Anything else** | Optional | Ask the Advisor ("Why did clicks drop on mobile?", "Plan Easter"), or use their own AI through MCP |

**Product carousels need no graphics at all.** A shop that never uploads anything still gets a fully working, self-optimizing setup on day one.

---

## 2. Architecture: one action layer for everyone

```mermaid
flowchart TB
  subgraph Actors
    UI["Dashboard (human)"]
    AP["Autopilot jobs"]
    ADV["Advisor (AI model + tools)"]
    MCP["MCP server (owner's/agency's AI)"]
    API["REST API + webhooks"]
  end
  subgraph ActionLayer["Action layer (crates/actions)"]
    REG["Action registry<br/>typed schemas, risk class, reversibility"]
    POL["Policy engine<br/>autonomy level × risk → auto / ask / forbid"]
    DRY["Dry-run + impact estimate"]
    LOG["Change log + one-click undo"]
  end
  subgraph Engines
    OPT["Optimizers (Rust): bandits, pacing, anomaly detection"]
    CRE["Creative pipeline: vision, crops, OCR, copy"]
    REP["Semantic layer (reports)"]
  end
  UI & AP & ADV & MCP & API --> REG --> POL --> DRY --> LOG
  LOG --> Core["Domain services (Postgres, publish to platforms / CDN)"]
  AP --> OPT
  AP --> CRE
  ADV --> REP
  MCP --> REP
```

### Actions

Every change anyone can make is a **typed action** with:

- a JSON Schema for its inputs (the same schema generated for the API, the MCP tools and the UI forms)
- a **risk class**: `observe` (read only), `low` (reversible, no money or legal impact), `medium` (visible on the storefront), `high` (money, sponsors, legal, or anything irreversible)
- preconditions (e.g. the creative passed checks; the placement has a fallback)
- **dry-run**: returns a diff ("these 3 placements change"), a preview link, and an expected-impact estimate with a confidence level
- **apply** and **undo** (undo is required for `low` and `medium`)

Examples:

- `create_campaign_draft`, `publish_campaign`, `pause_line_item`, `upload_creative`, `approve_creative_variant`
- `set_product_rule`, `swap_out_of_stock`, `schedule_season`, `set_placement_enabled`
- `set_reserve_price`, `adjust_sponsor_budget`
- `run_experiment`, `rollback_publish`

### Autonomy levels (per shop; the owner chooses, default = Copilot)

| Level | `low` risk | `medium` risk | `high` risk |
|---|---|---|---|
| **Advisor** | Ask | Ask | Ask |
| **Copilot** (default) | Auto | Ask (bundled in the weekly review) | Ask, always individually |
| **Autopilot** | Auto | Auto, within limits (below) | Ask, always individually |

Autopilot's `medium` limits:

- at most N storefront changes a day
- never during a running sponsor guarantee's last 48 hours
- anything that underperforms its holdout is rolled back automatically

**Hard limits nobody can override, not even Autopilot or MCP:**

- never change product prices, discounts or stock
- never create claims ("−20%") that the catalog doesn't support
- never exceed a sponsor's budget or break a guarantee
- never show creatives that failed checks
- never touch the payment steps
- never send data outside the shop's own GA4 and our EU systems

**Every change, by anyone, is logged:**

- who: human, Autopilot, Advisor, or MCP client (with the client's name)
- what (the diff), why (the reason and evidence), expected impact
- the undo link
- shown in an Activity feed and exportable to CSV

---

## 3. Autopilot: what runs in the background

| Job | Method (practical, proven) | Runs | Risk class |
|---|---|---|---|
| **Onboarding planner** | Rules + catalog statistics + per-template presets + seasonal calendar. An AI model only writes the explanation | On install, then monthly | medium (approved once) |
| **Creative rotation** | **Thompson sampling** (a multi-armed bandit) on viewable click rate, or on revenue per 1,000 viewable impressions once enough orders exist. Starts from priors pooled across shops (aggregate statistics only) | Every minute, published with pacing | low |
| **Product ranking in carousels** | Contextual bandit (page type, category, device) on click and add-to-cart rate, **constrained**: in stock only, relevance floor, diversity (no 4 variants of one product), optional margin weight | Every few minutes | low |
| **Out-of-stock swap** | Rule: catalog webhook → re-rank and re-publish within seconds | Event-driven | low |
| **Creative fatigue** | Click-rate decay detection per creative (vs its own first week and vs priors) → propose a refresh or new variants | Daily | medium (proposal) |
| **Seasonal scheduling** | CZ/SK calendar + the shop's own sales history → propose campaigns 3–4 weeks ahead, with suggested products and dates | Weekly | medium |
| **Placement health** | Synthetic checks + SDK error events → auto-switch a broken placement to its fallback, alert the owner | Continuous | low |
| **Anomaly detection** | Seasonal baselines per metric (clicks, viewability, IVT rate, consent rate, orders) → alert with a likely cause | Hourly | observe |
| **Experiments** | Holdouts for bigger changes (new placement, new format); minimum sample size enforced; auto-stop | As needed | medium |
| **Sponsor optimization** | Pacing (`AD-SERVING.md` §1), reserve-price suggestions from auction data, renewal proposals with results | Minute / weekly | high for money changes |

**Engineering details that make this trustworthy:**

- **Every automated decision logs the probability it was chosen with** (the "propensity"). That lets us evaluate a new optimization policy offline on past data (inverse propensity scoring) before switching it on for real shops.
- **Optimizers are plain Rust** in the `autopilot` crate (Beta-Bernoulli Thompson sampling, LinUCB/contextual Thompson sampling). They're small, fast, deterministic with a seed, and unit-tested. No ML platform is needed at this scale.
- **Cold start:** new shops start from priors computed from aggregate, non-personal statistics across all shops ("hero banners in fashion get about X% viewable click rate"). That's allowed under our processor role only for aggregates; say so in the DPA.
- **If the AI model provider is down, Autopilot keeps working.** Only the language and vision features pause.

---

## 4. Creative pipeline: "just upload the graphics"

Every upload goes through these steps:

1. **Validate:** format, resolution per target placement, file size; reject or upscale with warning.
2. **Understand** (vision model): what's in it (product, people, text), dominant colours, where the subject is.
3. **Claims check:** OCR reads any text in the image. If it contains a price or discount ("−20%", "499 Kč"), we check it against the catalog and the link target. A claim that doesn't match blocks publishing (EU Omnibus and unfair-practice rules).
4. **Smart crops for every placement** (hero 16:9 / 21:9, mobile 4:5, strip, 300×600, 160×600, tile 1:1):
   - built from the subject position (saliency detection running locally in Rust via ONNX Runtime, the `ort` crate, with the vision model's subject box as a cross-check)
   - with safe zones so text is never cut off
   - the owner can drag the focal point once; every crop updates
5. **Optional background extension** for formats the image doesn't fit, using image generation (marked as AI-generated in the image metadata, as the EU AI Act requires since August 2026).
6. **Copy:** headline, sub-line and button text suggestions in the shop's languages (CZ/SK/EN), in the shop's tone (learned from its product texts). Shown as **real HTML text over the image** (accessible, translatable, editable), never burned into it.
7. **Alt text** generated for every creative (accessibility, EAA), editable.
8. **Link target suggestion:** match the image to a product, category or search via image and text embeddings against the catalog.
9. **Variants:** 2–3 variants (crop, headline, button) ready for the rotation bandit.
10. **Approve** (or auto-approve under Autopilot for `low`-risk house creatives that passed every check).

**Brand kit (automatic):** logo, colours and fonts extracted from the shop once, and used for templates and button styles. The owner can correct it.

---

## 5. Advisor: chat and insights feed

**What it does:**

- **Explains:** "Why did mobile clicks drop 18% this week?" → finds that the hero creative changed on Tuesday and its mobile crop cuts off the headline, shows the evidence, proposes the fix.
- **Plans:** "Plan Easter" → proposes campaigns, products, creatives needed, dates and placements as **one bundle of actions** to review and approve.
- **Teaches:** "What does viewability mean?" → answers from our metric catalogue and docs.
- **Proactive insights feed:** the top 3 things worth attention, refreshed daily, in the dashboard and the weekly email.

**How it stays truthful:**

- The model only gets **tools** (the same ones as MCP: reports, metric definitions, change log, recommendations, catalog lookup) and the shop's settings. **It doesn't get raw database access.**
- **Every number in an answer must come from a tool result** in that conversation. A validator checks numbers against tool outputs and blocks answers that invent figures.
- Answers link to the underlying report, so the owner can verify in one click.
- **Proposals are actions**, so they go through the policy engine like everything else.
- It says clearly when data is thin ("only 120 viewable impressions — too early to tell").
- It's labelled as an AI assistant (EU AI Act Art. 50 transparency).

---

## 6. MCP server: let any AI run the shop's ads

**Why:** owners and agencies increasingly work through their own AI assistants. With MCP, "Claude, set up a spring campaign for my shop and tell me how last month went" just works, safely.

**Implementation:**

- **Crate `mcp`**, using `rmcp`, the official Rust MCP SDK, with its Streamable HTTP server transport, mounted at `https://mcp.<our-domain>/`.
- **Protocol version:** target MCP **2026-07-28**, the latest stable revision. It's stateless: no `initialize` handshake, `server/discover` required. Also accept 2025-11-25 clients during the transition. Check `rmcp`'s support for 2026-07-28 at implementation time.
- **Auth:** OAuth 2.1 through our own authorization server, following the MCP authorization spec.
  - Client registration via **Client ID Metadata Documents**. Dynamic client registration is deprecated in 2026-07-28 but kept for older clients.
  - Validate `iss` (RFC 9207).
  - The owner sees "Claude wants access to Shop X: read reports, create drafts", and can revoke at any time.
- **Scopes:** `reports:read`, `catalog:read`, `campaigns:read`, `campaigns:write_draft`, `campaigns:publish`, `creatives:write`, `settings:write`, `sponsors:read`, `sponsors:write`. Defaults are read-only + drafts.

**Tools** (generated from the action registry, deterministic order). Annotations: `readOnlyHint`, `destructiveHint`, `idempotentHint`.

| Tool | Kind |
|---|---|
| `get_shop_overview` | read |
| `run_report` (metrics, dimensions, filters, dates; same semantic layer as the dashboard) | read |
| `explain_metric` | read |
| `list_placements`, `list_campaigns`, `get_campaign` | read |
| `search_catalog` | read |
| `get_recommendations` (Autopilot's current proposals with expected impact) | read |
| `get_activity_log` | read |
| `export_csv` (returns a signed download link) | read |
| `upload_creative` (URL or file) → runs the pipeline, returns crops, checks and suggestions | write (low) |
| `create_campaign_draft`, `update_campaign_draft` | write (low) |
| `preview` (returns a preview link of the real shop) | read |
| `propose_publish` → returns the diff, a preview, expected impact and a `confirmation_token` | read |
| `publish` (requires `confirmation_token`) | write (medium/high) |
| `pause`, `undo_change` | write (low), idempotent |
| `apply_recommendation` | write (by risk) |

**Confirmation for risky writes:**

- `medium` / `high` actions use the **two-step propose → confirm pattern** with a short-lived token bound to the exact diff.
- Where the client supports it, MCP's **multi round-trip "input required"** pattern asks the user to confirm inside their AI client.
- `high` actions (money, sponsors) **always** also need approval in our app or by email, whatever the client.

**Also exposed:**

- **Resources:** the metric catalogue, the placement format specs, the shop's brand kit, and docs (as markdown).
- **Prompts:** "Weekly review", "Plan a seasonal campaign", "Diagnose a drop", "Prepare a sponsor report".

**Operations:**

- Per-client rate limits.
- Every call in the audit log with the client name.
- OpenTelemetry trace context passed in `_meta` (part of the 2026-07-28 spec), so agent sessions are traceable in Grafana.
- `ttlMs` / `cacheScope` on list results.
- Listed in the official MCP registry once stable.

---

## 7. AI-friendly everywhere (not only MCP)

- **REST API with an OpenAPI 3.1 spec**, generated from the same action schemas. Idempotency keys on every write. Errors are machine-readable, with a `fix` hint ("placement has no fallback: call `set_fallback`").
- **`llms.txt` and every docs page also available as markdown**, so any AI can read the documentation.
- **Webhooks** for every important event (campaign ended, budget reached, placement broken, recommendation ready), signed.
- **A public demo shop and sandbox tenant**, so agents and developers can try every tool without a real shop.
- **Stable, readable IDs** (`cmp_…`, `plc_…`, `crv_…`) and consistent names across UI, API, MCP and CSV.

---

## 8. AI models and providers

- **One provider-agnostic interface** in the `ai` crate: chat with tools, vision, embeddings, image generation. Model routing:
  - a small, fast model for classification, alt text and claims extraction
  - a large model for planning and the Advisor
  - a dedicated image model for background extension
- **EU processing and no training on customer data**, contractually. For example, Claude through AWS Bedrock or Google Vertex AI in EU regions; check current regional availability and terms per model before choosing.
- **Cost control:**
  - a per-shop monthly AI budget by plan
  - prompt caching for the system prompt and tool list
  - batch APIs for nightly jobs (copy variants, fatigue reviews)
  - AI cost per shop, per feature and per model in Grafana
- **Fallbacks:** if a model call fails, the feature degrades gracefully. Crops still come from local saliency detection; copy suggestions just don't appear. Nothing on the storefront depends on an AI model at serving time.

---

## 9. Safety, quality and law

- **Prompt injection:** everything from shops and sponsors is **untrusted data**: product texts, uploaded images (they can contain text), sponsor names, search terms.
  - It's passed to models clearly separated from instructions.
  - It never decides which tools run.
  - Write actions always go through the policy engine, whatever a model says.
- **Evaluations in CI:**
  - a golden set of Advisor questions over fixed demo data (correct numbers, correct tool use, no invented figures)
  - claims-check and crop test sets
  - **offline replay** of past weeks to compare Autopilot policies before rollout (using the logged propensities)
- **Human oversight:** autonomy levels, the weekly review, one-click undo, a per-shop and global **Autopilot kill switch**.
- **Monitoring:** agent and tool-call traces (OpenTelemetry GenAI conventions) in Grafana/Tempo; approval rate, undo rate and holdout lift per Autopilot job on a dashboard.
- **EU AI Act (Art. 50):** the Advisor is disclosed as AI; AI-generated or AI-edited images and text are marked (metadata plus a label in the editor). The marking deadline for AI-generated content may differ for systems already on the market; check the current date with a lawyer.
- **Consumer law:** sponsored content always labelled; no AI-generated price or discount claims; claims check before publishing.

---

## 10. How we measure that the agents work

| Metric | Target |
|---|---|
| Shops fully live within 10 minutes of install | > 80% |
| Owner time per week | < 5 minutes |
| Recommendation approval rate | > 60% |
| Undo rate of automated changes | < 5% |
| Autopilot lift vs holdout (click rate / revenue per 1,000 viewable impressions) | Positive and reported honestly, with confidence intervals |
| Advisor answers with invented numbers (eval set) | 0 |

---

## 11. Build order (fits into `ARCHITECTURE.md` §15)

**Phase A (with v1):**

- the action layer (registry, policy engine, change log, undo)
- the onboarding planner (rules)
- the creative pipeline: validation, claims check, smart crops, alt text, copy suggestions
- **read-only MCP** (reports, catalog, activity, recommendations)
- the Advisor in read-only explain mode

**Phase B:**

- Thompson-sampling creative rotation and constrained product ranking, with propensity logging
- anomaly alerts, fatigue detection
- the weekly review with "Approve all"
- **MCP write tools** with propose → confirm; Copilot as default

**Phase C:**

- Autopilot level
- contextual bandits with offline evaluation
- experiments service
- sponsor optimization
- background extension (image generation)
- MCP registry listing

**New crates:**

- `actions`: registry, policy engine, change log
- `autopilot`: optimizers, jobs
- `creative`: pipeline, `ort` saliency, OCR
- `ai`: provider abstraction, routing, budgets
- `advisor`: tool-calling loop, number validator
- `mcp`: `rmcp` server, OAuth

---

## Sources

- MCP specification [2026-07-28 changelog](https://modelcontextprotocol.io/specification/latest/changelog) (stateless transport, `server/discover`, Client ID Metadata Documents, multi round-trip requests, `_meta` trace context)
- MCP blog: [first anniversary / 2025-11-25 release](https://blog.modelcontextprotocol.io/posts/2025-11-25-first-mcp-anniversary/)
- [`rmcp`, the official Rust MCP SDK](https://docs.rs/crate/rmcp)
- EU AI Act Art. 50 status: [Morgan Lewis, Aug 2026](https://www.morganlewis.com/ru/blogs/sourcingatmorganlewis/2026/08/eu-ai-acts-transparency-rules-what-went-into-effect-on-2-august); [Ropes & Gray](https://www.ropesgray.com/en/insights/viewpoints/2026/08/102nfqm/you-talkin-to-me-operationalising-the-eu-ai-acts-transparency-obligations); [Usercentrics](https://usercentrics.com/knowledge-hub/eu-ai-act-high-risk-delay-article-50-transparency-consent/?output_format=md)
