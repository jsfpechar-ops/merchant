# `e2e/` — Shoptet storefront matrix (`04g`)

Playwright runs every Shoptet 3rd-generation template at **desktop `1440×900`** and **mobile `390×844`**
against a loopback fixture server, and a Lighthouse run enforces the performance and accessibility
budget. Nothing here talks to a real storefront, and every port is bound to `127.0.0.1`.

## What the matrix proves

| Test | Assertion |
| --- | --- |
| `home renders the sponsored hero carousel …` | `hero_carousel` renders inside `[data-sc-placement="1"]`, the image has an `alt`, the link is `https:`/site-relative, and the page never shifts |
| `category renders the strip and the in-grid sponsored tile` | `strip` + `in_grid_sponsored`, a visible `Sponsored` label and `rel="sponsored"` on the link |
| `cart renders the basket sponsored tile` | `basket_sponsored` renders with a product title |
| `the collector receives render, viewable, click and the #sc= landing` | `/v1/e` receives `render`, `viewable`, `click` and the `landing` that the `#sc=` fragment produces on the product page |
| `the kill switch collapses every placement …` | flipping `/v/<shop>.json` to `"kill": true` and firing a version check removes the creative and releases the reserved height to `0` |
| `the payment step renders nothing at all` | `checkout-payment` renders zero ads and sends zero `render` events (PCI DSS v4.0 §6.4.3) |
| `the carousel exposes a visible pause control …` | visible pause button with `aria-pressed` and ArrowLeft/ArrowRight navigation |
| `prefers-reduced-motion starts the carousel paused` | with reduced motion the carousel starts paused |
| `lighthouse.spec.mjs` | performance drop ≤ 5 points versus the SDK-free baseline and accessibility ≥ 95 |

### How CLS is measured

`tests/helpers.mjs` installs a `PerformanceObserver` for `layout-shift` **before** the SDK boots and
counts only entries with `hadRecentInput === false`, exactly as Core Web Vitals does. A shift is
attributed to the page only when it moves content **outside** a `[data-sc-placement]` box: the theme
reserves a fixed height for the box in the `{include}` payload and the SDK clips its creative into
it, so a subpixel reflow inside that reserved, clipped box cannot move anything a shopper reads.
Anything that escapes the box fails the test. The SDK-side fixes this gate forced are recorded in the
commit that introduced them (light-DOM placement CSS, the impression state machine, the outbox
settle, the kill-switch collapse).

## Running it

```sh
cd sdk && npm run build     # the fixtures serve sdk/dist
cd ../e2e && npm ci
npx playwright install --with-deps chromium
npx playwright test
```

Useful subsets:

```sh
npx playwright test --project=desktop
npx playwright test tests/placements.spec.mjs -g "kill switch"
```

The fixture server can also be started alone (`node support/server.mjs`) and driven by hand:

* `GET /` (home), `/kategorie/obuv`, `/produkt/xyz`, `/kosik`, `/objednavka/platba`
* `GET /baseline/step-home` — the same page with no SDK, for the Lighthouse comparison
* `GET /template-include` — the exact `{include}` fragment Shoptet renders
* `GET /v/42.json` — the CDN version payload
* `POST /v1/e` — the collector; `GET /__control/events` returns what arrived
* `GET /__control/kill?on=1` — turn the kill switch on for the next version check

`E2E_PORT` moves the server; `CHROME_PATH` overrides the Chrome binary Lighthouse launches.
