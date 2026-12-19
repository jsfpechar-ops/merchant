# Milestone `09` — Launch Hardening & Lean v1 Cut (CTO Orchestrator Overview)

**Status:** Split into 13 single-PR, zero-ambiguity sub-briefs (`09a`–`09m`) per `AGENTS.md` §8.  
**Goal:** Ship a lean, secure, financially accurate **Shoptet + Web-Embed v1** SaaS release with `sc-decision` and Valkey deferred to Phase 2, and Shopify + MCP hardened behind env-var gates (`09k`–`09m`).

---

## 1. Execution Phases & Dependency DAG

### Phase 1 — Shoptet + Web-Embed v1 Launch Blockers (10 PRs)

```text
09a (Auth, RBAC, CSRF, Magic Link, RLS test)
 ├──► 09b (Dashboard controls, remove dead htmx stub, atomic publish/rollback)
 ├──► 09c (Money decimals, sc-creative validation wired into API, static CDN media)
 │     └──► 09d (13-key SetupDocument, shared DNS-pinning SSRF, Shoptet feed/auth/purge)
 │           └──► 09e (Wire PlatformPublishers in workers, compiler, Web-Embed SSRF/XML)  [also depends on 09b]
 │                 └──► 09f (SDK PCI SPA fix, targeting/copy, consented freq-cap, chunk fallbacks)
 └──► 09i (ClickHouse agg_hourly_v2/quality fix, ROAS honesty, worker SIVT/billing/pacing/reports) [also depends on 09g]
       └──► 09j (Ansible env allowlists, cut sc-decision/Valkey from v1 deploy, repo cleanup)      [also depends on 09a, 09d, 09g, 09h]

Parallel track (disjoint crates, can run alongside 09a–09f):
09g (Collector verified=false clamp, 16 KiB CORS limit, proxy trust, UA/CIDR, pipelined NATS)
09h (Event-sink Parquet-first ordering, fsync before rename, chunked acks, /healthz+/readyz)
```

### Phase 2 — Post-Launch Behind Env-Var Gates (3 PRs)

```text
09c ─► 09k (Shopify X-Shopify-Access-Token, raw-query OAuth HMAC, JWT, webhooks/GDPR)
        └──► 09l (Shopify 2026-01 bulk JSONL assembler, active billing, 3-gate publisher)

09m (MCP write-scope fix, writes.rs client_id binding, constant-time verifier, shop_id gate)
```

### Shoptet Marketplace Readiness (3 PRs — before 1 February 2027 submission)

```text
09c + 09e ─► 09p (sc-storage SigV4 EU R2 CDN for /m/* banners + /s/*, /v/* setups + Tofu rules)
              └──► 09q (POST /api/template-include OpenAPI snippets + #sc-boot <= 8,192 chars + hash dedup)  [also depends on 09d, 09f]
                    └──► 09r (Shoptet-Access-Token + 3-conn cap + 423, HMAC-SHA1, sendPayload:"full" + stock:movement/massMovement, 0018_ + /api/products/snapshot)
```

---

## 2. Complete Verified Gap Coverage (`GAP-01`–`GAP-52`)

- **Control plane auth, RBAC, CSRF & magic links (`GAP-01`, `GAP-02`, `GAP-49a`):** `09a`
- **Dashboard UX, dead `htmx.min.js`, atomic publish/rollback (`GAP-03`, `GAP-04`):** `09b`
- **Money scale/`i64::MIN`, live creative upload validation, storefront CDN media delivery (`GAP-15`, `GAP-16`, `GAP-29`, `GAP-44`, `GAP-49b`):** `09c`
- **Full 13-key `SetupDocument`, shared DNS-pinning SSRF guard, Shoptet CZ/SK stock/auth/purge/orders (`GAP-10`, `GAP-11`, `GAP-12`, `GAP-23`, `GAP-24`, `GAP-25`, `GAP-28`, `GAP-30`):** `09d`
- **Workers publisher wiring, compiler targeting/copy/aspect, poison NATS cap, Web-Embed feed safety (`GAP-05`, `GAP-06`, `GAP-20`, `GAP-36`):** `09e`
- **Storefront SDK PCI SPA checkout exclusion, line-item targeting/copy, v1 consented freq-caps, chunk fallbacks (`GAP-45`, `GAP-48`, `GAP-51`):** `09f`
- **Collector `verified` spoof block, 16 KiB streaming CORS limit, socket-IP/proxy trust, UA/CIDR, pipelined NATS & spool quarantine (`GAP-26`, `GAP-31`, `GAP-32`, `GAP-33`, `GAP-34`, `GAP-35`):** `09g`
- **Event-sink Parquet-first ordering (zero `agg_hourly_mv` double-count), `fsync` before rename, chunked acks & `/healthz`/`/readyz` (`GAP-39`, `GAP-40`, `GAP-43a`):** `09h`
- **ClickHouse `agg_hourly` `SimpleAggregateFunction` + `traffic_class` merge safety, honest `roas`, tenant-scoped `sc-replay-ips`, worker SIVT/billing/pacing/reports/pool (`GAP-13`, `GAP-14`, `GAP-17`, `GAP-18`, `GAP-19`, `GAP-37`, `GAP-46`, `GAP-52`):** `09i`
- **Lean v1 deploy (Ansible env allowlists, defer `sc-decision`/Valkey, legacy cleanup) (`GAP-47`, `GAP-30c`):** `09j`
- **Shopify GraphQL auth, OAuth HMAC, JWT, webhooks/GDPR (`GAP-07`, `GAP-09`, `GAP-21`, `GAP-22`):** `09k`
- **Shopify bulk JSONL assembler, active billing, 3-gate publisher (`GAP-08`, `GAP-27`):** `09l`
- **MCP write-scope escalation fix, `writes.rs` `client_id` binding, constant-time verifier, shop gate (`GAP-38`, `GAP-41`, `GAP-42`, `GAP-43b`, `GAP-50`):** `09m`

---

## 3. Recorded CTO Decisions Baked Into Wave 09

1. **Shoptet `/api/template-include` & official `api@shoptet.cz` rulings (2026-12-16 / 2026-12-17):** Shoptet confirmed addon intake reopens **1 February 2027**, merchant-uploaded banner images may be served from our own EU CDN (never partner e-shop FTP; addon JS/CSS stays on Shoptet CDN via Addon Repository; final confirmation at code review), production webhooks support `sendPayload: "full"` and `stock:movement`, and `/template-include` has a hard **8,192-character** limit per location with no guaranteed cache propagation SLA. Briefs **`09q`** (real `POST /api/template-include` `{"data":{"snippets":[...]}}` + tiny `#sc-boot` JSON + snippet-hash deduplication) and **`09r`** (`Shoptet-Access-Token` + 3-conn semaphore + `423 Locked`, `renew-signature-key` + 40-char HMAC-SHA1, real 11-event `{"data":[...]}` registration with `job:finished` + `stock:movement` + `stock:massMovement`, and async `/api/products/snapshot` JSONL sync) supersede the earlier `09d` `/template-include` and webhook assumptions before Marketplace submission.
2. **Line-item `country` targeting deferred to Phase 2:** Static CDN setups do not know a shopper's IP country without live edge/decision headers. `09f` enforces `line_items.targeting.page_type` in `sdk/src/decision.js` and hides/disables `country` targeting in the v1 dashboard until Phase 2.
3. **Honest `roas` in `metrics.yaml`:** `09i` replaces the hardcoded revenue/revenue `100%` expression so merchants are never shown fabricated ROAS figures before cost data is ingested into ClickHouse.
4. **Migrations:** Postgres adds `0017_harden_session_resolver.sql` (`09a`) and `0018_products_sku_code.sql` (`09r`); ClickHouse adds `0005_agg_hourly_v2_and_quality.sql` (`09i`). Zero numbering collisions.
