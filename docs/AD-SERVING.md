# Ad serving and consent: proven practices we adopt

*Status: proposed, December 2026. Companion to `ARCHITECTURE.md`.*

**Principle: we don't invent ad-serving rules.** We copy what the two reference platforms do:

- **Equativ** (formerly Smart AdServer) for display ad delivery and consent.
- **Epsilon Retail Media** (formerly CitrusAd) for sponsored products.

Then we make three things better for small shops:

1. **Faster.** No live ad call on the page in v1; decisions are pre-computed and served from the CDN.
2. **More reliable.** Content shows even when our servers are down.
3. **Far easier to use.** Fewer knobs, safe defaults, and the reference platforms' documented pitfalls turned into guardrails.

Every rule below cites where it comes from. Where we simplify, we say how.

---

## 1. How an ad is chosen (from Equativ)

Equativ selects an ad in three steps:

1. Find every insertion that could serve for the request (site, page, format, targeting).
2. Remove the ones whose targeting doesn't match.
3. Pick by **priority** and **pacing**.

**We use exactly this pipeline**, with our names: *line item* = insertion, *placement* = page + format.

### Priority tiers: Equativ's 15 levels become our 4

Equativ has Exclusive 1–4, High 1–4, Normal 1–4, Low 1–4, eCPM and Very low. Higher groups always deliver before lower ones, except when a higher item is briefly paused by pacing. Small shops don't need 15 levels, so we keep the same logic in 4 tiers:

| Our tier | Equativ equivalent | Delivery | Typical use |
|---|---|---|---|
| **1. Takeover** | Exclusive | As fast as possible (no pacing). **Weights** split traffic between items in the same tier | A brand sponsors the homepage hero for a week |
| **2. Guaranteed** | High / Normal | **Paced** evenly to an impression or click goal over the flight, with optional daily caps | "50,000 viewable impressions in March" |
| **3. Performance** | eCPM (display) / auction (sponsored products, section 3) | Ranked by expected value | Sponsored products, CPC campaigns |
| **4. House** | Very low | Always available, as fast as possible | The shop's own promos and product carousels |

**Guardrails copied from Equativ's documentation:**

- **A House item is required for every placement.** Equativ "strongly recommends" one Very low insertion, or it serves an empty 1×1 pixel. We go further: a placement can't be published without a fallback. With no fallback, it collapses to 0 px, never an empty box.
- **Warn on overall goal + daily goal together.** Equativ warns that delivery then follows whichever goal is furthest behind, which can finish the overall goal early. The UI shows the same warning.
- **A daily goal alone must use "as fast as possible".** With pacing, Equativ says it won't deliver at all. We block that combination.
- **Takeover items with a volume stop when the volume is reached; daily volumes restart at 00:00** in the campaign's time zone, as Equativ does.

### Pacing

- Equativ spreads a goal evenly over the lifetime by **briefly pausing delivery**. We do the same with a **throttle rate**.
- Every minute, the `workers` service compares each line item's delivery with its schedule. It computes a serve probability between 0 and 1 and **publishes it into the setup file on the CDN** (60 s cache).
- The SDK applies the probability when it picks an ad. There's no live ad call, and pacing still works.
- **Known side effect: small over-delivery** (up to about 1–2% at the end of a flight, because of CDN cache and late events). Documented and shown in the UI. Guaranteed goals stop at 100%. Budgets never exceed the sponsor's cap on the invoice: anything delivered above it is free.

### Scheduling

Start/end date and time, **time zone per campaign**, and **time frames** (weekdays and hours), as in Equativ's "Add time frame". Finished campaigns are archived after 180 days (Equativ's default), and their reports are kept.

### Frequency capping

Equativ's options, unchanged:

- impressions per X minutes / hours / days
- per **session** (session = 30 minutes from the first impression)
- per **lifetime** of the line item
- **shared caps** across several line items (e.g. "2 per hour" for a whole brand)
- at most one per-time cap plus one shared cap per line item

**Users we can't recognize:** a frequency cap only works when we can recognize a returning visitor, which needs consent (section 2).

- Equativ's default is **strict**: an item with a cap is *not* shown to visitors who can't be identified.
- For small shops with many visitors declining consent, strict mode can halve their inventory. So our default is **non-strict** (show it, but without the cap) for House and Guaranteed items. Strict is available per line item, e.g. for a sponsor who insists.

---

## 2. Consent and identifiers (from Equativ, applied first-party)

### Reading consent signals

The order of precedence is Equativ's "waterfall":

1. **IAB GPP** string (read the TCF EU v2 section)
2. Otherwise a standalone **IAB TCF v2.2** string
3. Otherwise **Google Consent Mode v2** state
4. Otherwise our **CMP adapters**: Shoptet's own cookie bar, Cookiebot, CookieYes, OneTrust, Didomi
5. **No CMP, no answer, or an unreadable string = negative consent.** This is Equativ's rule for GDPR traffic.

If several jurisdictions apply, consent counts as given only if it is given for **all** of them (Equativ's rule).

### TCF purposes, mapped to what we do

Equativ registers for TCF Purposes 1, 2, 4, 7 and 10, plus Special Purposes 1 and 2. Our equivalent, for the shop's CMP configuration and our documentation:

| What we do | TCF purpose | Needs consent? |
|---|---|---|
| Store / read our first-party ID | Purpose 1 | Yes |
| Choose an ad from context (page, category, cart) | Purpose 2 (basic ads) | Per legal advice |
| Choose using visitor history (frequency caps, audiences) | Purpose 4 (personalized ads) | Yes |
| Measure ad performance (views, clicks, attribution) | Purpose 7 | Yes (aggregate mode per legal advice; `ARCHITECTURE.md` §6) |
| Fraud prevention, technical delivery | Special Purposes 1–2 | No (legitimate interest / necessary) |

### When consent is negative or withdrawn (Equativ's list, adopted word for word)

- **We store no cookies or identifiers** on the device, and use no visitor or session ID.
- **The IP address is used only to deliver content technically** (and in memory for rate limits and country). It's never stored.
- **Not available:** audience targeting, frequency caps, unique-visitor reporting, view-through attribution.
- **Still available:** contextual targeting (page type, category, search term, cart contents, device class), plus counting impressions and clicks in aggregate mode where legal advice allows.

### Consent-based targeting (from Equativ)

- A line item flag **"Uses visitor data"**, like Equativ's *Personalized Ad* option: serve only to visitors with positive consent. Any line item using a frequency cap or audience is automatically treated this way.
- Targeting **"visitors without consent"** (Equativ's `consent=rejected` keyword), so a shop can run a contextual-only campaign for that traffic.

### Consent reporting dimensions (from Equativ)

Every event carries: **GDPR applies** (unknown / no / yes), **consent string status** (none / valid / malformed), **CMP ID**, **personal data allowed** (0/1). Shops see their consent rate and know how much of their data is measured vs modelled.

### IAB TCF vendor registration

Equativ is a registered TCF vendor (ID 45), because it serves many sites as a third party. We run **first-party, as each shop's processor**, so registration isn't required to start. Reconsider it once agencies and TCF-based CMPs ask for it; check IAB Europe's current fees and requirements first.

---

## 3. Sponsored products (from Epsilon Retail Media / CitrusAd)

### The ad request contains the page context

Following CitrusAd's request fields:

- `placement`: home, category, category cross-sell, search, product page, basket, thank-you
- `maxNumberOfAds`: how many tiles the slot can show
- context:
  - **search term** for search pages
  - **the lowest category level only** on category pages (CitrusAd best practice: send L3, not L1+L2+L3)
  - nothing on broad pages (home, basket, checkout)
- **the shopper's active filters**, passed through as product filters, so a sponsored tile always matches the filter the shopper chose
- `sessionId` / `customerId` only with consent (section 2)

**Our speed-up:** in v1 this "request" is answered **in the browser from the pre-computed setup file**. Workers rank the eligible sponsored products for every category, the search-term buckets and the broad placements every minute, and publish the result to the CDN. No live call; the decision service can take over later for real-time auctions.

### The ad response, and what we honour

- **A unique ad ID per served ad** (CitrusAd's `id`). Every following event (viewable, click, add to cart, purchase) references it. This is our `impression_id`.
- **The `position` field is honoured exactly** (CitrusAd: needed for fixed-tenancy placements).
- **`expiry`**: an ad decision is valid for a limited time. We use 30 minutes; after that the SDK re-decides.
- **`memoryToken`** (CitrusAd pagination): excludes ads already served in the same context, so page 2 doesn't repeat page 1's sponsored products. We keep it **in page memory only** (and across single-page-app navigation), never in device storage.
- **Organic vs cross-sell:** when a slot merges both, show **organic-category sponsored products first, cross-sell after** (CitrusAd's advice).

### Catalog

CitrusAd syncs the retailer catalog by API or daily file, and accepts a delay before new products appear. We do better through platform webhooks (Shoptet, Shopify) and feed refreshes every 1–4 hours (custom sites). **Out-of-stock products are never served.** The ranking job re-runs after every stock change it hears about.

### Events (CitrusAd's reporting rules)

- **Fire-and-forget** with `sendBeacon` (an image request as fallback), so events survive the page closing. **The UI never waits for the response.**
- **Never retry a 400** (the request is malformed and will fail again). Retry 5xx once, from memory only.
- **One tracking ID for the whole ad session**, and the same ad ID across all events of one served ad.
- **CitrusAd's interaction types adopted:** `productImpression`, `productClick`, `creativeClick` and `cart`, plus **video events** (`videoCreativeView`, `videoPlay`, quartiles, `videoComplete`, controls) for when we add video.

### Attribution

CitrusAd applies a **look-back window that depends on the ad type**, and counts purchases within it as conversions. We do the same, with defaults the shop can change:

| Format | Click look-back | View look-back (consent only) |
|---|---|---|
| Sponsored products (grid, product page, basket) | 7 days | 1 day |
| Banners, skyscrapers, carousels | 7 days | 1 day |
| Thank-you offers | 1 day | — |

Same-product and halo conversions are reported separately. Safari limits script-written storage to 7 days, so longer windows would mostly be modelled, not measured.

### Auction for sponsored products

CitrusAd reportedly uses a **second-price auction combined with relevance** (from a third-party comparison; not confirmed in CitrusAd's public docs). It is the standard model in retail media, so we use it:

- **Rank = bid × relevance.** Relevance = predicted click rate for this context, starting from simple rules (category match, product popularity, in stock), learned later.
- **The winner pays** just enough to keep its rank (generalized second price), plus a minimum step, never above its bid.
- **Reserve price per placement**, set by the shop.
- **Relevance floor:** a sponsored product that doesn't fit the context is never shown, whatever the bid. That protects the shop's conversion rate and the shopper's trust.
- **For small shops, flat-fee sponsorships** ("this brand gets slot 1 in Dog Food for March") will be more common than auctions. Both use the same engine: flat fee is the Takeover tier.

### Transparency (CitrusAd's DSA support)

Every sponsor stores **advertiser name** and **ad financer** ("on behalf of", the legal entity that pays), as CitrusAd does for the EU Digital Services Act.

- The SDK shows a **"Sponsored"** label on every paid placement, with an **ⓘ** that shows "Advertiser: X · Paid for by: Y".
- Our reason: EU consumer law (paid placement must be disclosed) applies to every shop. The DSA's extra ad-transparency duties apply to online platforms such as marketplaces, and supporting them costs us little.

---

## 4. Measurement standards (industry, as used by both)

- **Viewable display impression:** 50% of pixels in view for 1 continuous second. **Large display** (≥ 242,500 px²): 30% for 1 second. **Video:** 50% for 2 continuous seconds. These are the IAB/MRC rules.
- **Invalid traffic:** general IVT filtered with known-bot lists and data-centre detection. Sophisticated IVT detected with behaviour and timing rules. IVT is always labelled and excluded from billing.

---

## 5. Where we deliberately beat them on simplicity

| Their way | Our way |
|---|---|
| 15 priority levels, weights, eCPM, many delivery modes | 4 tiers with defaults chosen by the campaign's goal ("Sponsorship", "Guaranteed views", "Pay per click", "Our own promo") |
| Ad tags, ad calls, header bidding, integration work by the retailer | One script line, or our platform addon/app. Placements chosen from presets |
| Consent integration left to the publisher | Consent adapters built in, detected automatically |
| Pitfalls documented in long help articles | The same pitfalls blocked or warned about in the UI |
| Live ad call on every page | Pre-computed decisions on the CDN; nothing on the page waits for us |
| Reports in their own UI | Reports in ours, **and** in the shop's GA4 (standard promotion events), **and** CSV for everything |

---

## Sources

- Equativ: [Insertion priorities](https://help.smartadserver.com/articles/Knowledge/Insertion-priorities); [Insertions: general settings and delivery (frequency capping, Personalized Ad)](https://help.smartadserver.com/articles/Knowledge/Insertions-General-settings); [Global Privacy Platform, TCF, consent targeting](https://help.smartadserver.com/articles/Knowledge/Global-Privacy-Platform-GPP)
- Epsilon Retail Media / CitrusAd: [Requesting product ads](https://help.citrusad.com/retail-media-interface/integration/generating-ads/product-ads/requesting-product-ads-1); [Ad interaction events reporting](https://help.citrusad.com/retail-media-interface/integration/data-api/api-overview/ad-interaction-events-reporting.md); [Digital Services Act](https://help.citrusad.com/retail-media-interface/integration/feature-integrations/digital-services-act.md); [Direct platform attribution](https://developers.citrusad.com/integration/docs/direct-platform-attribution)
- Auction model (third-party, unverified): [rfp.wiki: Topsort vs CitrusAd](https://www.rfp.wiki/marketing/retail-media-networks/topsort/citrusad)

*Re-check these pages before implementing each part; vendors change their docs.*
