# Shoptet add-on review readiness

What the Shoptet reviewer needs to see: every call we make, how often we make it, what we put on the
shop's pages, and the guarantees we give about layout and pricing. Anything here that changes must be
updated in the same PR (`AGENTS.md` §7).

## 1. Shoptet API calls

Every call is plain HTTPS with explicit timeouts (3 s connect, 10 s request on the REST client; 3 s
connect, 5 s request on publishing), no call runs inside a Postgres transaction, `api.myshoptet.com`
calls authenticate via `Shoptet-Access-Token` with at most 3 concurrent connections per token, and
`423`/`429`/`503` responses honour `Retry-After` (capped at 30 s) or back off `250/500/1000 ms` for
at most `SHOPTET_MAX_RETRIES = 3`.

Two credentials exist per install and never mix (audit P0-04). The durable add-on OAuth token is
stored AEAD-encrypted and sent as `Authorization: Bearer` to exactly one origin: the shop's own
OAuth server (`https://<eshop>`, stored per install and validated as a bare `https` origin — never
the API host). The 30-minute API token it mints is what every `api.myshoptet.com` call carries in
`Shoptet-Access-Token`; it is cached encrypted next to the OAuth server URL and reused until near
expiry, renewed under a single flight, and renewed at most once on a `401`. A missing or rejected
durable credential surfaces an explicit reconnect request instead of a silent failure. No token is
ever written to a log line, a span or an error string.

| # | Method & path | Purpose | Trigger | Max frequency per shop |
|---|---|---|---|---|
| S1 | `GET /api/oauth/authorize` | Install consent screen (browser redirect) | Add-on install | Once per install (re-install resets it) |
| S2 | `POST /api/oauth/token` (`grant_type=authorization_code`) | Exchange the authorisation code for an OAuth token | OAuth callback | Once per install |
| S3 | `GET https://<eshop>/action/OAuthServer/getAccessToken` | Mint a 30-min `Shoptet-Access-Token` using the OAuth Bearer token | When the cached token is missing or near expiry, and once more when the API answers `401` | At most once per 30 min per shop; concurrent callers share one exchange (single flight) |
| S4 | `GET /api/eshop` | Shop metadata: `#TEMPLATE#` name, languages, currency, timezone, domains | Install / reinstall | Once per install |
| S5a | `POST /api/webhooks/renew-signature-key` | Provision per-shop HMAC-SHA1 webhook signing key (`signatureKey`, encrypted at rest) | Install / reinstall | Once per install |
| S5b | `POST /api/webhooks` | Batch-register `job:finished`, `product:create`/`update`/`massUpdate`/`delete`/`massDelete`, `stock:movement`/`massMovement`, `order:create`/`update`, `addon:uninstall` with `sendPayload: "full"` to `https://<api-origin>/v1/webhooks/shoptet` | Install / reinstall | Once per install |
| S6 | `GET /api/products/snapshot` → `GET /api/jobs/{jobId}` | Async JSONL initial catalog load + low-frequency fallback reconciliation (streaming `resultUrl`, capped at `MAX_CATALOG_FEED_BYTES` = 64 MiB) | Initial install + weekly reconciliation fallback | ≤ 1 request/week after initial sync |
| S7 | `POST /api/template-include` (`DELETE /api/template-include/common-header` on kill) | Push `{"data":{"snippets":[...]}}`: `<style>` reservations (`common-header`) + compact `#sc-boot` JSON (< 600 chars, pointing to EU R2 `/s/{shop}.json` & `/v/{shop}.json`) + optional Addon Repository loader (`common-footer`); strictly `<= 8,192` chars per location, deduplicated by SHA-256 snippet hash | Only when placement geometry or kill switch changes (ordinary campaign/pacing publishes update R2 JSON only) | Bounded by geometry changes (~0/day steady state) |

Inbound traffic (Shoptet → us) is one endpoint: `POST /v1/webhooks/shoptet`, verified in constant
time via Shoptet's 40-char hex **HMAC-SHA1** (`Shoptet-Webhook-Signature`) before any database
lookup, idempotent on duplicate deliveries, and answered with `200 OK` well within Shoptet's 4 s
webhook timeout (heavy work such as snapshot downloads or missing-detail fetches is enqueued to the
background worker).

Nothing else is called: no live ad decision call runs from the shop's page, no Shoptet API call is
made by the storefront, and no order or customer data is pulled — orders arrive only through
webhooks we registered.

## 2. Zero-cost delivery (no shopper blocks on our servers)

| Asset | URL | Cache |
|---|---|---|
| `sc.js` loader (readable, unminified) | Shoptet CDN (`SHOPTET_CDN_LOADER_URL`) | `max-age=300` |
| `sc.<hash>.js` SDK | same CDN | 1 year, immutable |
| `/s/{shop}.json` setup | `CDN_PUBLIC_BASE_URL/s/{shop}.json` | 60 s + stale-while-revalidate, purged on every publish |
| `/v/{shop}.json` version | `CDN_PUBLIC_BASE_URL/v/{shop}.json` | 30 s, purged on every publish |
| `/m/{hash}.webp` (`/img/...`) merchant creatives | `CDN_PUBLIC_BASE_URL/m/...` (own EU CDN, per `api@shoptet.cz` 2026-12-17 guidance; never partner e-shop FTP; addon JS/CSS stays on Shoptet CDN via Addon Repository) | 1 year, immutable |

Publishing order: write `/s/{shop}.json` → read it back and require the same `version` → write
`/v/{shop}.json` → push `/template-include` (strictly ≤ 8,192 characters per location; cache
propagation time is not guaranteed by Shoptet and must be verified on a partner e-shop) → purge the
two exact URLs and the `shop-{id}` cache tag (when `CLOUDFLARE_PURGE_TAGS=true`). A version file
therefore never points at a missing or older setup, and versions never regress.

## 3. What we inject into the shop's pages

1. One `<style id="sc-cls">` block in `common-header` (`<= 8,192` chars) reserving the exact
   placement height for the shop's template, page type and format (desktop ≥ 768 px, mobile
   ≤ 767 px), so our element mounts into already-reserved space: **CLS contribution `0.00`**.
2. One compact `<script type="application/json" id="sc-boot">` block (`< 600` chars, strictly
   `<= 8,192` chars) in `common-footer` carrying only the shop's EU R2 `setup_url`/`version_url`,
   collector URL, and Shoptet placeholders (`#PROJECT_ID#`, `#LANGUAGE#`, `#TEMPLATE#`). `<`, `>`,
   `&`, `U+2028` and `U+2029` are escaped (`\u003c`, `\u003e`, `\u0026`, …). Full campaign/product
   setup JSON is never inlined into `/api/template-include`, keeping live updates and kill-switches
   independent of Shoptet's HTML template cache.
3. One `<script async src="https://cdn.myshoptet.com/…/sc.js">` tag (omitted when Addon Repository
   auto-links `scripts.*.min.js`). No other script, no inline JavaScript of ours beyond the JSON
   boot block.

Never injected: merchant HTML, sponsor HTML, inline `on*` handlers, iframes, third-party scripts,
trackers, or anything at all on checkout/payment steps (PCI DSS v4.0 §6.4.3 / §11.6.1 — the preset
table contains no `checkout`, `payment` or `order_step*` anchor, and `resolve_preset` returns `None`
for them). With the shop's kill switch on, the `<style>` block is omitted entirely, so a shop that
turns ads off gets zero blank space while cached tabs still read `"kill":true` and stand down.

## 4. Storefront JavaScript policy

`sc.js` is shipped as **readable, unminified ES modules** (a Shoptet requirement) with no framework,
no build-time code generation beyond concatenation, loader ≤ 1.5 KB gzipped and SDK ≤ 22 KiB gzipped
per [`docs/adr/0004-sdk-base-guard-22kb.md`](adr/0004-sdk-base-guard-22kb.md) (which supersedes
ADR-0003's base guard). It is defensive by design: every fetch is optional, `POST /v1/e` failures are
swallowed, placements render from an inline `#sc-setup` document without any network round trip, and
the Shoptet `#sc-boot` bootstrap bounds its single setup request at 1,500 ms — a timeout boots
nothing rather than half a page.

## 5. Template coverage and layout guarantees

`crates/shoptet/presets/templates.json` (embedded, validated by `cargo test -p sc-shoptet`) covers
all 11 current 3rd-generation templates — `step`, `classic`, `techno`, `waltz`, `tango`, `samba`,
`disco`, `soul`, `rock`, `pop`, `echo` — × `home`, `category`, `product`, `cart` × `hero_carousel`,
`strip`, `in_grid_sponsored`, `basket_sponsored`, plus the zero-height `honeypot`. Each rule carries
a safe CSS selector, an insert position and desktop/mobile minimum heights; a missing template, page
type or format, an empty selector, a checkout anchor or a zero height on a visible format fails the
build.

Guarantees we assert in CI (brief `04g` owns the Playwright matrix): CLS `0.00` from our elements on
desktop `1440×900` and mobile `390×844`, Lighthouse performance drop ≤ 5 points and accessibility
≥ 95, kill switch effective within one version check (≤ 30–60 s).

Selectors are structural Shoptet markup, not merchant content. Each selector is a list — the
template-scoped hook first, the generic structural anchor second — so a renamed template class
degrades to the structural anchor instead of reserving nothing. They are re-verified per template by
the E2E matrix before each Shoptet release.

## 6. Pricing and product safety

- **EU Omnibus:** a "was" price is only shown when Shoptet supplies an audited 30-day-low value
  strictly above the current price. Merchant-editable RRP tags (`<STANDARD_PRICE>`,
  `<ORIGINAL_PRICE>`) are ignored, so we never fabricate a reference price.
- **Stock:** out-of-stock SKUs never enter a setup; each product slot ships `n + 2` in-stock
  backups, and a sold-out webhook triggers an immediate re-publish.
- **Sponsored transparency:** paid placements render the "Sponsored" label with advertiser and payer
  and mark links `rel="sponsored"`.
- **Money** is integer minor units throughout; no floats.
- **Privacy:** no IP addresses stored, no device fingerprinting, no cross-shop identifiers, consent
  read through GPP → TCF v2.2 → Consent Mode v2 → CMP adapters and defaulting to denied.

## 7. Configuration the reviewer may ask about

| Variable | Purpose |
|---|---|
| `SHOPTET_CLIENT_ID`, `SHOPTET_CLIENT_SECRET` | Add-on credentials |
| `SHOPTET_REDIRECT_URI` | Must be HTTPS; its origin serves `/v1/webhooks/shoptet` |
| `SHOPTET_API_BASE_URL`, `SHOPTET_OAUTH_BASE_URL` | Defaults `https://api.myshoptet.com`, `https://my.shoptet.com` |
| `SHOPTET_TEMPLATE_INCLUDE_URL` | HTTPS endpoint we push the `/template-include` payload to |
| `SHOPTET_CDN_LOADER_URL` | HTTPS URL of the unminified `sc.js` loader on the Shoptet CDN |
| `CDN_PUBLIC_BASE_URL` | Public origin of `/s/{shop}.json`, `/v/{shop}.json`, `/img/…` |
| `CLOUDFLARE_ZONE_ID`, `CLOUDFLARE_API_TOKEN` | Purge credentials; unset disables purging (never logged) |
