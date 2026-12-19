# Step 2 Overview: Storefront SDK v1 (`sdk/`)

Step 2 is split into **3 small, sequential, dumb-AI-proof sub-briefs** (one PR each). Run them in order — do not combine them into one giant prompt:

1. [`02a-sdk-core-machines-and-transport.md`](02a-sdk-core-machines-and-transport.md) — Pure JS (zero DOM): constants, all 5 client state-machine reducers, browser ad decisioning, `/v1/e` transport batch serializer, and a Rust contract test against `sc_core::event::IncomingEventBatch`.
2. [`02b-sdk-consent-viewability-ga-traffic.md`](02b-sdk-consent-viewability-ga-traffic.md) — Browser signals: Equativ consent waterfall (GPP → TCF v2.2 → GCM v2 → CMP adapters), MRC viewability, GA4 bridge (zero UTMs), landing confirmation (`#sc=`), automation signals, and `/v/{shop}.json` version check + bfcache.
3. [`02c-sdk-renderers-loader-and-ci.md`](02c-sdk-renderers-loader-and-ci.md) — Shadow DOM `<sc-placement>` Web Component, 4 launch formats (`hero_carousel`, `strip`, `in_grid_sponsored`, `basket_sponsored`) + honeypot, unminified deterministic build script, gzip size budget (≤ 12 KB), and `sdk` CI job.

Each sub-brief is self-contained with exact JSON payloads, exact state transition tables, explicit common traps to avoid, a concrete test matrix, and an orchestrator review checklist.
