# merchant — Stale ads and bot defense

*Status: proposed, December 2026. Companion to `ARCHITECTURE.md` (§5 events, §7 IVT) and `AD-SERVING.md`.*

These are the two places where a pre-computed, CDN-delivered ad system goes wrong in practice:

1. **Stale ads:** a shopper still sees an old ad because a browser, CDN or the platform's page cache holds an old copy. That's normal and unavoidable. The goal is to make it **harmless, short-lived and never billed**.
2. **Bots:** they'll be our biggest data-quality problem. The goal is that **no bot traffic ever reaches a sponsor invoice**, owners see honest numbers, and real shoppers are never thrown away by mistake.

---

## Part 1 — Stale ads (caching)

### Where old copies come from

| Cache | What can be stale | Typical age |
|---|---|---|
| Browser HTTP cache | SDK script, setup file, images | Minutes to days |
| Back/forward cache (bfcache) | **The whole page with the old ad already rendered** | Until the shopper navigates back |
| Cloudflare CDN | Setup file, script | Up to the TTL |
| Shoptet / Shopify page cache | The setup inlined in the page via `/template-include` or the app block | Unknown; ask Shoptet (question 4 in `MESSAGES.md`) |
| A tab left open for hours | Everything | Hours |

### The rules

**1. Content-hashed, immutable files for everything that never changes**

- SDK builds: `sc.<contenthash>.js`. Creatives and crops: `img/<contenthash>.webp`.
- Served with `Cache-Control: public, max-age=31536000, immutable`.
- A new version is a new URL, so a stale file can never be "half updated".

**2. A tiny, short-lived loader and setup file**

| File | Cache | Notes |
|---|---|---|
| `sc.js` loader (about 1 KB; on Shoptet, served from the Shoptet CDN) | `max-age=300` | Points to the current hashed SDK. On Shoptet the loader is stable and the hashed SDK is the part that changes. |
| `/s/{shop}.json` setup | `max-age=60, stale-while-revalidate=300, stale-if-error=86400` | Has an `ETag`. **Purged from Cloudflare on every publish** (by cache tag if our plan supports it, otherwise by exact URL, since we know every URL), so most shoppers get the new setup within seconds. |

**3. Every setup carries its own expiry, checked in the browser.** This is what makes stale copies harmless even when we can't purge a cache (for example the platform's page cache):

- `version` (increasing), `published_at`, and **`valid_until`**: publish time + 24 h. Workers re-publish every shop at least daily, so a healthy setup never expires.
- Every campaign and line item carries **its own start and end time** and a **budget-exhausted flag**. The SDK checks them against the **server clock**: the setup includes the server time when it was generated, and the SDK estimates the offset from the CDN `Date` header. So a device with a wrong clock can't revive an ended campaign.
- **An expired setup is never used.** The SDK fetches the current setup from the CDN, or shows nothing (placements collapse to 0 px).

**4. A fresh "version check" runs in parallel, never blocking rendering**

- On every pageview, the SDK renders from what it has, and at the same time asks the CDN for the current `version` (a tiny response, `max-age=30`).
- **Newer version → swap.** If the ad currently on screen was **paused, ended, killed or edited**, it's replaced (or removed) at once, before it can be counted as viewable. In practice that's under 100 ms after render, so viewability (1 s) is never reached for a revoked ad.
- **The kill switch rides the same check**, so a global or per-shop kill reaches shoppers within about 30–60 seconds even through stale page caches.

**5. Back/forward cache**

- On `pageshow` with `persisted = true` (the page came back from bfcache), the SDK re-runs the version check and **starts new impressions**. Old impression IDs are never re-counted.
- Viewability timers pause on `pagehide` and resume only for valid, current ads.

**6. Measurement and billing know about staleness**

- Every event carries `setup_version` and the creative's content hash.
- The collector compares them with the published history:
  - **within the grace window** (10 minutes after a change): counted normally, flagged `stale_grace`
  - **beyond it, or after a campaign ended or its budget ran out**: counted for the owner's reports as **`stale_delivery`**, **never billed** to a sponsor, and shown in a "stale delivery" metric (it should stay under 0.5%; an alert fires above that)
- Clicks on stale ads still work (links are direct), but CPC billing ignores them.

**7. Long-open tabs**

- The SDK re-checks the version when a tab becomes visible again after more than 15 minutes, and every 15 minutes while it stays visible.

---

## Part 2 — Bot defense ("Traffic quality")

### Principles

1. **Label, never drop.** Every event is stored with its labels. Owners can see filtered traffic; we can audit false positives; nothing is silently lost.
2. **Billing uses only clean traffic.** Sponsor invoices count only events that pass every layer, after the nightly re-check.
3. **Defense in depth.** No single signal decides. Each layer adds labels with a reason code, and the final decision combines them.
4. **Use the industry definitions**: MRC's General IVT (GIVT: known bots, data centres, obvious automation) and Sophisticated IVT (SIVT: behaviour that needs analysis to detect).
5. **Proportionate and privacy-safe.** Fraud prevention is a recognized purpose (TCF Special Purpose 1) that doesn't need consent. We use request and behaviour signals, **never device fingerprinting** for identification, and we keep IP addresses only in memory.

### The layers

**Layer 1 — Edge (Cloudflare)**

- WAF rate-limiting rules on the collector:
  - per IP and per /24 (IPv4) or /64 (IPv6) subnet
  - per shop: events per minute against the shop's own baseline
- Cloudflare's bot features available on our plan (Bot Fight Mode / Super Bot Fight Mode; verified-bot detection). Cloudflare's numeric bot score needs the Enterprise Bot Management add-on, so we don't depend on it.
- Payload limits (16 KB, 100 events). Only `POST` with `text/plain`.
- `Origin` must match a domain registered for that shop. A mismatch gets the label `origin_mismatch`, and real browsers always send `Origin`.

**Layer 2 — Collector (GIVT, at intake)**

- **Known bots and crawlers:**
  - User-agent patterns from a maintained list. **License the IAB/ABC International Spiders & Bots List** once sponsors pay real money; it's the industry reference.
  - Plus **search-engine crawlers that execute JavaScript** (e.g. Googlebot renders pages and would otherwise send events).
- **Data-centre traffic:** published cloud IP ranges (AWS, Google Cloud, Azure, Oracle, Hetzner, OVH, DigitalOcean…) plus an ASN database (e.g. IPinfo or MaxMind GeoLite2 ASN). The label is `datacenter`, *not* auto-excluded from owner reports, because some real shoppers use VPNs or corporate proxies. Excluded from billing.
- **Automation signals sent by the SDK:**
  - `navigator.webdriver`
  - a zero-size or impossible viewport
  - a page that is never visible
  - no animation frames
  - render events from a hidden tab
- **Impossible sequences:**
  - a click without a render
  - viewable before render
  - a click within 300 ms of render
  - the same `impression_id` clicked repeatedly
  - events from a `setup_version` that never existed
  - a client time far from server time

**Layer 3 — Proof that clicks are real ("landing confirmation")**

This is our strongest and cheapest anti-fraud signal:

- When a shopper clicks an ad, the SDK adds a short fragment to the target URL: `#sc=<impression_id>`. A fragment is never sent to servers and doesn't affect GA or SEO.
- On the landing page, our SDK reads the fragment, **immediately removes it** with `history.replaceState`, and sends a `landing` event.
- **A click counts as confirmed only when the landing event arrives** from the same shop, within 60 s, with a matching impression.
- Bots that only fire fake click events never produce landings. Bots that do navigate still have to pass layers 2 and 4.
- **CPC billing uses confirmed clicks only.**

**Layer 4 — Behaviour (SIVT, streaming + nightly)**

- **Velocity:** events per IP, per subnet and per user-agent family, per shop, per minute, compared with the shop's normal level.
- **Outliers:** a placement or creative whose click rate is far outside its own baseline and its peer group (robust z-score). A sudden traffic spike from one country or ASN.
- **Clusters:** many sessions with identical request attributes and identical timing patterns (server-side request data only).
- **Honeypot placements:** an invisible, off-screen placement that no human can see or click. Any "viewable" or click on it labels that traffic source.
- **Nightly re-scoring** with the full day's data, before usage is frozen for billing (`ARCHITECTURE.md` §8). Late findings become **credits** on the sponsor's next invoice, never silent changes to past invoices.

**Layer 5 — Outcomes**

- **Orders are verified server-side** through platform webhooks. Bots don't buy, so attributed revenue is naturally robust.
- Report **revenue-based metrics** (revenue per 1,000 viewable impressions, ROAS) next to click metrics, so a click-fraud spike is visible as "clicks up, revenue flat".

### Decision and labels

Each event gets `ivt_flags` (a bitmask of reason codes) and a final `traffic_class`:

| `traffic_class` | Meaning | Owner reports | Sponsor billing |
|---|---|---|---|
| `valid` | Passed every layer | ✅ | ✅ |
| `suspect` | One weak signal (e.g. data centre / VPN only) | ✅, marked | ❌ |
| `givt` | Known bot, crawler, automation, impossible sequence | Hidden by default, visible in Traffic quality | ❌ |
| `sivt` | Behavioural detection (velocity, cluster, honeypot, outlier) | Hidden by default, visible in Traffic quality | ❌ (credit if found after billing) |
| `stale` | Stale delivery beyond the grace window (Part 1) | ✅, marked | ❌ |

### Protecting real shoppers (false positives)

- Nothing is dropped. Every rule change is **replayed against the last 30 days first**, and the impact is shown before rollout.
- The **IVT rate is monitored per shop**. A sudden jump after a rule change triggers an alert and an automatic rollback of that rule.
- Owners can report "this is real traffic" (e.g. their office IP, an agency's test). It's checked, then allow-listed for that shop.
- Labels are explained in the UI with plain reasons ("Known search-engine crawler", "Clicked 40 ads in 1 minute").

### Protecting our own systems (abuse of the collector)

- Someone can flood `/v1/e` to inflate costs or poison a shop's stats. The defenses:
  - Cloudflare rate limits
  - **per-shop event quotas** tied to the shop's normal traffic (above 10× its baseline, excess events are sampled and labelled `quota`)
  - the payload limits above
- A shop under attack keeps working: delivery doesn't depend on the collector.
- Alerts on per-shop spikes, and a runbook in `docs/runbooks/collector-abuse.md`.

### SEO hygiene for paid placements

- Links in **sponsor-paid** placements get `rel="sponsored"`, Google's recommended marking for paid links. House promos keep normal links.
- Ads never cover content or use interstitials that hurt Google's page experience.

### Traffic quality dashboard (for owners, sponsors and us)

- IVT rate by reason, over time
- clicks confirmed by landing vs all clicks
- data-centre share
- honeypot hits
- stale delivery rate
- consent rate

For sponsors: billed vs filtered impressions and clicks, with reasons, exportable to CSV. **Transparency about filtering builds trust and sells.**

---

## Build order

1. **With the foundation (step 1):**
   - hashed files + loader
   - setup expiry and server-clock check
   - Cloudflare purge by tag
   - the version check + kill switch
   - GIVT labels at the collector
   - `traffic_class` in the schema
2. **With SDK v1:**
   - automation signals, bfcache handling, landing confirmation
   - `rel="sponsored"`
   - honeypot placement
3. **Before the first paying sponsor:**
   - SIVT streaming rules + nightly re-scoring
   - frozen usage with credits
   - the Traffic quality dashboard
   - license the IAB/ABC Spiders & Bots List
4. **Ongoing:** rule replay tests, a false-positive review queue, quarterly review of thresholds.

## Sources and references

- MRC Invalid Traffic Detection and Filtration Guidelines (GIVT / SIVT definitions); IAB/ABC International Spiders & Bots List
- IAB Europe TCF Special Purpose 1 (security, fraud prevention, debugging)
- Google Search Central: qualifying outbound links (`rel="sponsored"`)
- Cloudflare docs: cache purge by tag, WAF rate limiting, bot features per plan (check what's available on your plan)

*Verify each against its current version before implementing.*
