# merchant — Runtime protocol and state machines

*Status: proposed, December 2026. How the shop's page, the CDN and our servers talk to each other, and every state machine in the system made explicit. Companion to `ARCHITECTURE.md`, `AD-SERVING.md`, `TRAFFIC-QUALITY.md` and `AGENTIC.md`.*

---

## 1. The short answer

**When a shopper opens a page, the page does not call our server to ask for an ad.**

1. The page already contains (Shoptet/Shopify), or fetches from the CDN (custom sites), a **setup file**: every placement, every candidate ad, schedules, pacing probabilities, the ranked sponsored products and the house fallbacks.
2. Our script (`sc.js`) **decides in the browser** which ad goes into which placement, using the rules in `AD-SERVING.md`.
3. It renders the ad, measures it, and **sends events to our collector** in the background (`sendBeacon`). The page never waits for the answer.

So "the page knows there's an ad" because the setup file lists it, and the script checks it's eligible *right now* for *this* page. Our servers are only in the measurement path, never in the delivery path. (A live decision call exists as an optional phase-2 feature, §3.4.)

---

## 2. All network calls, in one table

### Browser ↔ us

| # | Call | From → to | Method | Cached | Blocking the page? | When |
|---|---|---|---|---|---|---|
| B1 | Loader `sc.js` | Browser → Shoptet CDN / Shopify CDN / our CDN | GET | 5 min | No (`async`) | Every page; points to the current base and core chunks |
| B2 | SDK `sc.<hash>.js` | Browser → same CDN | GET | 1 year, immutable | No | Parallel with B2a; boots once after core success or error |
| B2a | Core `sc.core.<hash>.js` (GA4 + viewability) | Browser → same CDN | GET | 1 year, immutable | No | Parallel with B2; failure preserves static rendering with no-op measurement |
| B3 | Setup | **Inline in the page** (`<script id="sc-setup">`, Shopify app block) **or** one `GET /s/{shop}.json` from our CDN, addressed either by the compact Shoptet `<script id="sc-boot">` config or by the default path (custom sites, or when the inline copy is expired). The `#sc-boot` fetch is bounded at **1,500 ms** and boots nothing on timeout or error | — / GET | 60 s + stale-while-revalidate | No | Every page, or only when expired |
| B4 | Version check | Browser → our CDN `GET /v/{shop}.json` (about 100 bytes: `version`, `kill`, `server_time`) | GET | 30 s | No, runs in parallel | Every page, on tab return, every 15 min while visible |
| B5 | Creatives | Browser → our CDN `GET /img/{hash}.webp` (or Shopify/Shoptet CDN) | GET | 1 year, immutable | Only the image itself | When rendered |
| B6 | Events | Browser → collector `POST /v1/e` (`text/plain`, JSON batch) | POST via `sendBeacon` | No | **Never** (fire and forget) | On flush (§4.4) |
| B7 | *(Phase 2)* Decision | Browser → `POST /v1/decide` | POST | No | **Max 150 ms**, then fallback to the setup file | Only for line items flagged "live decision" |

### Server ↔ server

| # | Call | Purpose |
|---|---|---|
| S1 | Shoptet / Shopify → `api` webhooks (`order:create`, product/stock changes, app uninstalled) | Orders, catalog, lifecycle. Signature checked, deduplicated by delivery ID |
| S2 | `workers` → Shoptet API (`/template-include`), Shopify Admin GraphQL (metafields) | Publishing the setup into the shop's pages |
| S3 | `workers` → R2 (write files) + Cloudflare API (purge) | Publishing the setup / version files to the CDN |
| S4 | `workers` → platform APIs | Catalog sync, order verification |
| S5 | Owner's AI / agency → `mcp` and REST `api` | Management (`AGENTIC.md` §6–7) |
| S6 | `api`/`workers` → GA4 (Measurement Protocol, optional), email, outgoing webhooks | Integrations |

**About Postman:** Postman is a tool developers use to *test* APIs by hand. It isn't part of the product. We publish an OpenAPI spec and a Postman/Bruno collection for the REST API so developers and agencies can try it, but the storefront never uses it.

---

## 3. What happens on a page view

### 3.1 Sequence

```mermaid
sequenceDiagram
  autonumber
  participant P as Shop page (HTML)
  participant S as sc.js (SDK)
  participant CDN as Cloudflare CDN / R2
  participant C as Collector
  P->>S: load (async), #sc-setup or #sc-boot present?
  alt inline #sc-setup valid
    S->>S: use inline setup
  else #sc-boot config (Shoptet, <= 8,192 chars per location)
    S->>CDN: GET setup_url (timeout 1,500 ms, non-blocking)
    CDN-->>S: setup (cached, ETag)
  else missing / expired (custom sites)
    S->>CDN: GET /s/{shop}.json
    CDN-->>S: setup (cached, ETag)
  end
  par in parallel, never blocking
    S->>CDN: GET /v/{shop}.json (version, kill, server_time)
    CDN-->>S: version
  and
    S->>S: read consent (GPP → TCF → Consent Mode → CMP adapter)
    S->>S: find placements (anchors / presets), wait up to 3 s for late DOM
    S->>S: decide per placement (eligibility → tier → pacing → rotation)
    S->>CDN: GET /img/{hash}.webp
    S->>P: render into reserved space (no layout shift)
  end
  opt newer version or kill
    S->>P: replace / remove affected ads (< 100 ms after render)
  end
  S->>S: measure: viewable (MRC), clicks
  S->>C: POST /v1/e batch (sendBeacon, on flush)
  C-->>S: 204 (ignored)
```

### 3.2 How the SDK decides, per placement (in the browser)

1. **Is the placement on this page?** Page type matches; anchor or preset element found (waits up to 3 s with a MutationObserver for late-rendering themes and single-page apps).
2. **Device and viewport rules** (e.g. skyscrapers desktop only, min. width).
3. **Candidates** = line items targeting this placement and context (page type, category, search term, cart contents).
4. **Eligibility per candidate:**
   - inside its schedule (by server time)
   - not budget-exhausted
   - products in stock (flags from the setup)
   - consent requirement met ("uses visitor data" items need consent)
   - frequency cap not reached (consented visitors only)
   - not already shown on this page (memory token)
5. **Tier order:** Takeover → Guaranteed → Performance → House.
6. **Within a tier:**
   - pacing probability (a "coin flip" with the published throttle rate)
   - then weights, or the rotation bandit's published probabilities (Thompson sampling)
   - sponsored products follow the pre-ranked list for this context
7. **Nothing eligible:** use the House fallback. No fallback: **collapse to 0 px.**
8. **Record the decision:** `impression_id`, chosen item, **the probability it was chosen with** (propensity), `setup_version`.

### 3.3 What's in the setup file

```json
{
  "schema": 3,
  "shop": "shp_8Kq2",
  "version": 1842,
  "published_at": "2026-12-14T10:00:00Z",
  "valid_until": "2026-12-15T10:00:00Z",
  "server_time": "2026-12-14T10:00:00Z",
  "kill": false,
  "consent": { "mode": "aggregate", "adapters": ["shoptet", "gpp", "tcf", "gcm"] },
  "collector": "https://e.example.eu/v1/e",
  "placements": [
    {
      "id": "plc_home_hero", "format": "hero_carousel", "page_types": ["home"],
      "anchor": { "preset": "shoptet.step.home.top" }, "aspect": { "d": "21:9", "m": "4:5" },
      "fallback": "li_house_spring",
      "candidates": [
        {
          "li": "li_brand_x_takeover", "tier": 1, "weight": 1,
          "start": "2026-12-14T00:00:00+01:00", "end": "2026-12-21T00:00:00+01:00",
          "pacing": 1.0, "requires_consent": false, "exhausted": false,
          "sponsor": { "advertiser": "Brand X s.r.o.", "paid_by": "Brand X s.r.o." },
          "creatives": [ { "id": "crv_9f", "p": 0.62, "img": { "d": "/img/ab12.webp", "m": "/img/cd34.webp" }, "href": "/kategorie/x/", "rel": "sponsored" } ]
        }
      ]
    }
  ],
  "sponsored_products": { "category:psi/krmivo": [ { "li": "li_sp_17", "product": "SKU-991", "pos": 1, "p": 1.0 } ] }
}
```

`p` = the published probability (pacing × rotation) the SDK uses. The browser never needs our server to choose.

### 3.4 Phase 2: a live decision call, only where needed

Some features can't be pre-computed:

- per-visitor frequency caps across devices
- real-time auctions with budgets that change by the second
- per-visitor experiments

For line items flagged `live: true`:

- The SDK calls `POST /v1/decide` with the placement context (no personal data without consent) and **waits at most 150 ms**.
- If that times out or fails, it **uses the setup file's decision**. The page never breaks, and the fallback is recorded as `decision_source: fallback`.

---

## 4. Client-side state machines (in `sc.js`)

Each machine is a small reducer (`state × event → state + effects`). They're unit-tested with every allowed and forbidden transition. **Illegal transitions are ignored and reported as SDK errors**, never crashes.

### 4.1 SDK lifecycle (per page)

```mermaid
stateDiagram-v2
  [*] --> Booting
  Booting --> SetupResolving: script loaded
  SetupResolving --> Ready: valid setup (inline or CDN)
  SetupResolving --> Dormant: no valid setup / fetch failed / expired
  SetupResolving --> Killed: kill flag
  Ready --> Ready: version check = same
  Ready --> Updating: version check = newer
  Updating --> Ready: new setup applied, affected placements re-decided
  Ready --> Killed: kill flag (version check)
  Ready --> Suspended: pagehide / bfcache store
  Suspended --> Ready: pageshow (persisted) → re-check version, new impressions
  Ready --> Navigating: SPA route change
  Navigating --> Ready: placements torn down + re-discovered
  Killed --> [*]
  Dormant --> [*]
```

- **Dormant:** nothing renders, all placements collapse. One `error` event is sent (reason: no setup).
- **Killed:** every rendered ad is removed immediately. No events except one `killed` diagnostic.

### 4.2 Placement

```mermaid
stateDiagram-v2
  [*] --> Discovered
  Discovered --> WaitingForAnchor: anchor not yet in DOM
  WaitingForAnchor --> Deciding: anchor appeared
  WaitingForAnchor --> Collapsed: 3 s timeout (error: anchor_missing)
  Discovered --> Deciding: anchor present
  Deciding --> Rendering: candidate chosen
  Deciding --> Collapsed: no candidate, no fallback
  Rendering --> Rendered: creative loaded
  Rendering --> Rendering: image failed → next creative / fallback (max 2 tries)
  Rendering --> Collapsed: all failed (error: render_failed)
  Rendered --> Revoked: newer version removed this item / kill
  Revoked --> Deciding: re-decide with new setup
  Rendered --> Destroyed: navigation / page hide (final)
  Collapsed --> Deciding: newer version adds a candidate
  Collapsed --> Destroyed
  Destroyed --> [*]
```

### 4.3 Impression (one per rendered creative, identified by `impression_id`)

```mermaid
stateDiagram-v2
  [*] --> Rendered: emit render
  Rendered --> InView: ≥50% visible (≥30% large), tab visible
  InView --> Rendered: left view / tab hidden (timer reset)
  InView --> Viewable: continuous 1 s (video 2 s) → emit viewable (once)
  Rendered --> Clicked: click (before viewable allowed, labelled)
  Viewable --> Clicked: click → emit click, append #sc=<impression_id>
  Clicked --> Clicked: further clicks → counted as repeat, not billable
  Rendered --> Ended: page hide / revoked / destroyed
  Viewable --> Ended
  Clicked --> Ended
  Ended --> [*]
```

- **Each event type is emitted at most once per impression** (`render`, `viewable`, first `click`), so de-duplication is built into the client as well as the server.
- A bfcache restore **never reopens** an ended impression; it creates a new one.

### 4.4 Event outbox (client)

```mermaid
stateDiagram-v2
  [*] --> Buffering
  Buffering --> Flushing: 20 events OR 10 s OR page hidden/pagehide
  Flushing --> Buffering: sendBeacon accepted
  Flushing --> RetryOnce: sendBeacon refused / fetch 5xx / network error
  RetryOnce --> Buffering: success
  RetryOnce --> Dropped: second failure (count in next batch as dropped_n)
  Flushing --> Dropped: 4xx (never retry; count as rejected_n)
  Dropped --> Buffering
```

- **Memory only, never device storage.** The batch carries `seq` and `dropped_n`, so the server measures client-side loss (the event-loss SLO).

### 4.5 Consent

```mermaid
stateDiagram-v2
  [*] --> Unknown
  Unknown --> Denied: CMP says no / no CMP / unreadable (treated as denied)
  Unknown --> Granted: positive signal
  Denied --> Granted: CMP update → start IDs from now (no back-fill)
  Granted --> Denied: withdrawal → delete our storage, drop IDs, stop caps/attribution
  Granted --> Granted: partial change → re-evaluate purposes
```

The mode per shop (`strict` / `aggregate` / `full`) decides what is sent in `Unknown` and `Denied`: nothing in strict, anonymous aggregate events in aggregate (`ARCHITECTURE.md` §6).

### 4.6 Click → landing confirmation

```mermaid
stateDiagram-v2
  [*] --> ClickSent
  ClickSent --> Confirmed: landing event with same impression_id within 60 s (same shop)
  ClickSent --> Unconfirmed: 60 s timeout
  Confirmed --> [*]
  Unconfirmed --> [*]
```

This one runs **on the server**, from the click and landing events. Only `Confirmed` clicks are billable (`TRAFFIC-QUALITY.md`, layer 3).

---

## 5. Server-side state machines

**How they're implemented** (all of them):

- **A Rust `enum` per machine**, with a single `transition(from, event) -> Result<to, TransitionError>` function. **Illegal transitions are compile-checked where possible and rejected at runtime otherwise.**
- **Persisted** as `state` + `state_version` (optimistic locking: `UPDATE … WHERE state_version = $n`) + `state_changed_at`.
- **Every transition is written in the same transaction** as an append-only `state_transitions` row (entity, from, to, event, actor, reason). That's the audit and "why" trail used by the Activity feed and the Advisor.
- **Side effects** (publish, email, webhook) use the **transactional outbox pattern**: an `outbox` row in the same transaction, picked up by `workers`. That makes them exactly-once in effect: retried, with idempotency keys.
- **Time-based transitions** (scheduled start/end, timeouts) are fired by a scheduler job, idempotent and safe to re-run.
- **Property tests** (`proptest`) generate random event sequences and assert the invariants listed under each machine.

### 5.1 Campaign / line item

```mermaid
stateDiagram-v2
  [*] --> Draft
  Draft --> InReview: submit (checks running)
  InReview --> Draft: checks failed (reasons attached)
  InReview --> Scheduled: checks passed, start in future
  InReview --> Live: checks passed, start now
  Scheduled --> Live: start time reached (scheduler)
  Live --> Paused: owner / Autopilot / MCP (confirmed)
  Paused --> Live: resume (re-check passes)
  Live --> Exhausted: budget or volume reached
  Exhausted --> Live: budget increased (high-risk action)
  Live --> Completed: end time reached
  Paused --> Completed: end time reached
  Scheduled --> Cancelled: cancel
  Draft --> Cancelled
  Completed --> Archived: +180 days
  Cancelled --> Archived
  Archived --> [*]
```

**Invariants:**

- Only `Live` items appear in a published setup.
- A placement always has a `Live` House fallback, or it's published as collapsed.
- Sponsor-paid items can't go `Live` without advertiser and payer names (DSA/consumer-law transparency).

### 5.2 Creative

```mermaid
stateDiagram-v2
  [*] --> Uploaded
  Uploaded --> Processing: pipeline started
  Processing --> NeedsAttention: check failed (claims, resolution, text cut)
  NeedsAttention --> Processing: owner fixed / re-uploaded
  Processing --> Ready: all crops + checks OK
  Ready --> Approved: owner approves (or auto, Autopilot + low risk)
  Approved --> InUse: attached to a Live line item
  InUse --> Approved: detached
  Approved --> Retired: retire / fatigue replaced
  InUse --> Retired: retire (line item falls back to other creatives)
  Retired --> [*]
```

**Invariant:** only `Approved` / `InUse` creatives can be published, and their content hash is immutable. Editing creates a new creative version.

### 5.3 Publish (setup version)

```mermaid
stateDiagram-v2
  [*] --> Requested
  Requested --> Compiling: debounce 2 s (merge rapid changes)
  Compiling --> Invalid: validation failed (e.g. missing fallback, size budget)
  Compiling --> Pushing: setup vN compiled + validated
  Pushing --> Live: all targets acknowledged (CDN file + purge, template-include / metafields)
  Pushing --> PartiallyLive: some targets failed
  PartiallyLive --> Pushing: retry with backoff (idempotent per version + target)
  PartiallyLive --> Failed: retries exhausted → alert, previous version stays live
  Live --> Superseded: vN+1 Live
  Live --> RolledBack: rollback requested → re-push vN-1 as vN+2
  Superseded --> [*]
  RolledBack --> [*]
  Failed --> [*]
  Invalid --> [*]
```

**Invariants:**

- Versions only increase.
- A target never receives an older version than it has.
- The version file (`/v/{shop}.json`) only advances after the setup file it points to is readable on the CDN.

### 5.4 Event (server pipeline)

```mermaid
stateDiagram-v2
  [*] --> Received
  Received --> Rejected: schema / size / unknown shop (400, counted)
  Received --> Labelled: GIVT labels, server time, country, stale check
  Labelled --> Queued: published to NATS
  Labelled --> Spooled: NATS unavailable → local disk
  Spooled --> Queued: drained on recovery
  Queued --> Stored: inserted in ClickHouse (dedup by event_id), then acked
  Stored --> Rescored: nightly SIVT pass
  Rescored --> Frozen: day closed for billing
  Frozen --> [*]
```

### 5.5 Attribution (per click)

```mermaid
stateDiagram-v2
  [*] --> Open: confirmed click (window starts)
  Open --> Attributed: verified order with matching product/session inside window
  Open --> Attributed: (halo) any order inside window, flagged halo
  Open --> Expired: window ended
  Attributed --> Reversed: order cancelled / refunded (webhook)
  Attributed --> [*]
  Expired --> [*]
  Reversed --> [*]
```

**Invariant:** one order is attributed at most once per attribution model (dedup by shop + order ID + model).

### 5.6 Billing day (per sponsor, per shop)

```mermaid
stateDiagram-v2
  [*] --> Open
  Open --> Closing: day ended (shop time zone) + 6 h for late events
  Closing --> Frozen: nightly IVT re-score done → usage snapshot written
  Frozen --> Invoiced: invoice period closed
  Invoiced --> Credited: later IVT / stale finding → credit note on next invoice
  Invoiced --> [*]
  Credited --> [*]
```

**Invariant:** frozen usage never changes. Corrections are always new credit entries in the ledger.

### 5.7 Connector install (Shoptet / Shopify / web embed)

```mermaid
stateDiagram-v2
  [*] --> PendingAuth
  PendingAuth --> Installed: OAuth OK / token stored (encrypted)
  PendingAuth --> Abandoned: 24 h without completion
  Installed --> Syncing: initial catalog import
  Syncing --> Active: import done, webhooks registered, first publish OK
  Syncing --> Degraded: API errors
  Active --> Degraded: token invalid / rate-limited / webhooks failing
  Degraded --> Active: recovered (auto-retry or re-auth)
  Active --> Uninstalled: platform uninstall webhook
  Degraded --> Uninstalled
  Uninstalled --> Purged: retention period (e.g. 30 days) → delete shop data
  Purged --> [*]
```

**Invariant:** in `Degraded`, the last good setup stays live on the storefront. Owners get an alert; nothing breaks for shoppers.

### 5.8 Autopilot action (from `AGENTIC.md`)

```mermaid
stateDiagram-v2
  [*] --> Proposed
  Proposed --> AutoApproved: policy = auto for this risk + autonomy level
  Proposed --> AwaitingApproval: policy = ask
  AwaitingApproval --> Approved: owner / confirmed MCP
  AwaitingApproval --> Declined
  AwaitingApproval --> Expired: 7 days
  AutoApproved --> Applied
  Approved --> Applied
  Applied --> Verifying: holdout / metric watch window
  Verifying --> Kept: result OK
  Verifying --> RolledBack: result worse than guardrail → auto undo
  Applied --> Undone: owner undo
  Kept --> [*]
  RolledBack --> [*]
  Undone --> [*]
  Declined --> [*]
  Expired --> [*]
```

---

## 6. Timeouts and limits (one place)

| What | Value |
|---|---|
| Anchor wait | 3 s |
| Live decision (phase 2) | 150 ms |
| Image load per creative | 4 s, then the next creative / fallback |
| Revoke after a newer version | < 100 ms after render (before viewability) |
| Event flush | 20 events / 10 s / on page hide |
| Client retries | 1, memory only; never retry 4xx |
| Landing confirmation window | 60 s |
| Setup validity | 24 h (re-published at least daily) |
| Version check cache | 30 s; re-check after 15 min hidden or every 15 min visible |
| Stale grace window | 10 min |
| Publish debounce | 2 s |
| Billing day close | day end + 6 h |
| Pending OAuth | 24 h |
| Awaiting approval | 7 days |

All values are in one config module (Rust) and one constants file (SDK), and the tests read them from there.

---

## 7. Build order hook

- **Step 1 (foundation):** server machines 5.3, 5.4 and 5.7 as Rust enums + persistence + `state_transitions` + outbox.
- **SDK v1:** client machines 4.1–4.5 as reducers with exhaustive unit tests.
- **Before sponsors:** 5.5 and 5.6.
- **With the agentic layer:** 5.8.
