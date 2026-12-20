// Loopback fixture server for the Shoptet E2E matrix (`04g`).
//
// It plays three roles at once, exactly as a real shop does:
//   * the Shoptet storefront, rendering one fixture per template with the `{include}` payload
//     injected where Shoptet would inject it,
//   * the CDN, serving `/dist/sc.js`, the hashed SDK build and `/v/<shop>.json`,
//   * the collector, accepting `POST /v1/e` and remembering what arrived.
//
// Everything binds to 127.0.0.1: nothing here is ever reachable from off the machine, and the
// __control routes are a test affordance with no production counterpart.

import { createServer } from "node:http";
import { readFileSync, existsSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = join(HERE, "..");
const REPO = join(ROOT, "..");
const DIST = join(REPO, "sdk", "dist");
const FIXTURES = join(ROOT, "fixtures");
// The same preset table the shoptet connector compiles into the binary
// (crates/shoptet/src/presets.rs). Reading it here keeps the E2E matrix and the shipped
// anchors on one source of truth, so the two can never drift apart.
const PRESETS_JSON = join(REPO, "crates", "shoptet", "presets", "templates.json");

export const PORT = Number(process.env.E2E_PORT || 4173);
export const SHOP_ID = 42;
export const TENANT_ID = 7;

const FIXTURE_TYPES = new Map([
  ["step-home", { path: "/", pageType: "home", title: "Shoptet 3rd gen — home" }],
  [
    "step-category",
    { path: "/kategorie/obuv", pageType: "category", title: "Shoptet 3rd gen — category" },
  ],
  [
    "classic-product",
    { path: "/produkt/xyz", pageType: "product", title: "Shoptet 3rd gen — product" },
  ],
  ["techno-cart", { path: "/kosik", pageType: "cart", title: "Shoptet 3rd gen — cart" }],
  [
    "checkout-payment",
    { path: "/objednavka/platba", pageType: "checkout_payment", title: "Shoptet 3rd gen — payment" },
  ]
]);

// Space reserved *before* the SDK renders, per placement and breakpoint. This is the whole CLS
// story: the theme owns the space, so a late-arriving creative cannot shift the page.
const RESERVED_HEIGHT = { 1: { m: 320, d: 500 }, 2: { m: 120, d: 150 }, 3: { m: 320, d: 340 }, 4: { m: 320, d: 340 } };

let state = { kill: false, events: [], posts: 0 };

function media(name) {
  return `<svg xmlns="http://www.w3.org/2000/svg" width="640" height="360" viewBox="0 0 640 360"><rect width="640" height="360" fill="#0b6bcb"/><text x="24" y="196" fill="#ffffff" font-family="sans-serif" font-size="42">${name}</text></svg>`;
}

function setup(version) {
  const sponsor = { advertiser: "Brand X s.r.o.", paid_by: "Brand X s.r.o." };
  const creative = (id, href) => ({
    id,
    hash: `hash-${id}`,
    p: 1,
    img: { d: "/media/hero-d.svg", m: "/media/hero-m.svg" },
    href,
    alt: "Sponsored promotion",
    rel: "sponsored"
  });
  const product = {
    product_id: "sku-A",
    title: "Sample boot",
    href: "/produkt/xyz",
    image: "/media/product.svg",
    price_formatted: "1299,00 CZK",
    was_price_compliant: false,
    was_price_formatted: null,
    in_stock: true
  };
  return {
    schema: 3,
    shop: `shp_${SHOP_ID}`,
    shop_id: SHOP_ID,
    tenant_id: TENANT_ID,
    version,
    published_at: new Date().toISOString(),
    valid_until: new Date(Date.now() + 24 * 60 * 60 * 1000).toISOString(),
    server_time: new Date().toISOString(),
    kill: state.kill,
    consent: { mode: "aggregate", adapters: ["shoptet", "gpp", "tcf", "gcm"] },
    collector: "/v1/e",
    placements: [
      {
        id: 1,
        format: "hero_carousel",
        page_types: ["home"],
        anchor: { preset: "shoptet.step.home.top" },
        aspect: { d: "21:9", m: "4:5" },
        fallback: 900,
        collapsed: false,
        candidates: [
          {
            li: 101,
            campaign_id: 11,
            sponsor_id: 55,
            tier: 3,
            weight: 100,
            pacing: 1,
            start: null,
            end: null,
            exhausted: false,
            requires_consent: false,
            freq_cap: null,
            sponsor,
            creatives: [creative(1001, "/produkt/xyz")]
          },
          {
            li: 900,
            campaign_id: 90,
            sponsor_id: 0,
            tier: 4,
            weight: 100,
            pacing: 1,
            start: null,
            end: null,
            exhausted: false,
            requires_consent: false,
            freq_cap: null,
            sponsor: null,
            creatives: [creative(1900, "/kategorie/obuv")]
          }
        ]
      },
      {
        id: 2,
        format: "strip",
        page_types: ["category", "product"],
        anchor: { preset: "shoptet.step.category.top" },
        aspect: { d: "8:1", m: "3:1" },
        fallback: 900,
        collapsed: false,
        candidates: [
          {
            li: 102,
            campaign_id: 12,
            sponsor_id: 55,
            tier: 3,
            weight: 100,
            pacing: 1,
            start: null,
            end: null,
            exhausted: false,
            requires_consent: false,
            freq_cap: null,
            sponsor,
            creatives: [creative(1002, "/produkt/xyz")]
          },
          {
            li: 900,
            campaign_id: 90,
            sponsor_id: 0,
            tier: 4,
            weight: 100,
            pacing: 1,
            start: null,
            end: null,
            exhausted: false,
            requires_consent: false,
            freq_cap: null,
            sponsor: null,
            creatives: [creative(1901, "/kategorie/obuv")]
          }
        ]
      },
      {
        id: 3,
        format: "in_grid_sponsored",
        page_types: ["category"],
        anchor: { preset: "shoptet.step.category.grid" },
        aspect: { d: "1:1", m: "1:1" },
        fallback: 900,
        collapsed: false,
        candidates: [
          {
            li: 103,
            campaign_id: 13,
            sponsor_id: 55,
            tier: 3,
            weight: 100,
            pacing: 1,
            start: null,
            end: null,
            exhausted: false,
            requires_consent: false,
            freq_cap: null,
            sponsor,
            primary_count: 1,
            items: [product],
            creatives: [creative(1003, "")]
          },
          {
            li: 900,
            campaign_id: 90,
            sponsor_id: 0,
            tier: 4,
            weight: 100,
            pacing: 1,
            start: null,
            end: null,
            exhausted: false,
            requires_consent: false,
            freq_cap: null,
            sponsor: null,
            primary_count: 1,
            items: [Object.assign({}, product, { title: "House pick", image: "/media/product-house.svg" })],
            creatives: [creative(1902, "")]
          }
        ]
      },
      {
        id: 4,
        format: "basket_sponsored",
        page_types: ["cart"],
        anchor: { preset: "shoptet.step.cart.bottom" },
        aspect: { d: "1:1", m: "1:1" },
        fallback: 900,
        collapsed: false,
        candidates: [
          {
            li: 104,
            campaign_id: 14,
            sponsor_id: 55,
            tier: 3,
            weight: 100,
            pacing: 1,
            start: null,
            end: null,
            exhausted: false,
            requires_consent: false,
            freq_cap: null,
            sponsor,
            primary_count: 1,
            items: [product],
            creatives: [creative(1004, "")]
          },
          {
            li: 900,
            campaign_id: 90,
            sponsor_id: 0,
            tier: 4,
            weight: 100,
            pacing: 1,
            start: null,
            end: null,
            exhausted: false,
            requires_consent: false,
            freq_cap: null,
            sponsor: null,
            primary_count: 1,
            items: [Object.assign({}, product, { title: "House pick" })],
            creatives: [creative(1903, "")]
          }
        ]
      }
    ],
    sponsored_products: {}
  };
}

function manifest() {
  const file = join(DIST, "manifest.json");
  return existsSync(file) ? JSON.parse(readFileSync(file, "utf8")) : null;
}

// The exact `{include}` payload Shoptet renders: one script, one stylesheet, one JSON blob.
function templateInclude(version) {
  const reserved = Object.entries(RESERVED_HEIGHT)
    .map(([id, height]) => {
      const mobile = `[data-sc-placement="${id}"]{height:${height.m}px;contain:layout style;overflow:hidden}`;
      const desktop = `@media (min-width:768px){[data-sc-placement="${id}"]{height:${height.d}px}}`;
      return mobile + desktop;
    })
    .join("");
  return (
    `<link rel="stylesheet" href="/static/sc-placements.css">` +
    `<script src="/dist/sc.js" defer></script>` +
    `<style>${reserved}</style>` +
    `<script type="application/json" id="sc-setup">${JSON.stringify(setup(version))}</script>`
  );
}

function page(name, options) {
  const meta = FIXTURE_TYPES.get(name);
  if (!meta) {
    return null;
  }
  const file = join(FIXTURES, `${name}.html`);
  if (!existsSync(file)) {
    return null;
  }
  let html = readFileSync(file, "utf8");
  html = html.replaceAll("{{TITLE}}", meta.title).replaceAll("{{PAGE_PATH}}", meta.path);
  if (options.includeSdk) {
    html = html.replace("<!-- sc:include -->", templateInclude(options.version));
  } else {
    html = html.replace("<!-- sc:include -->", "");
  }
  return html;
}

// Shoptet writes `after_begin` & friends in the preset table; the SDK inserts with the DOM
// `insertAdjacentElement` positions, so the fixture setup carries the mapped name.
const DOM_INSERT_POSITIONS = {
  before_begin: "beforebegin",
  after_begin: "afterbegin",
  before_end: "beforeend",
  after_end: "afterend"
};

function loadTemplatePresets() {
  return JSON.parse(readFileSync(PRESETS_JSON, "utf8"));
}

/// The setup document for one template home page: the launch hero carousel anchored through the
/// preset's own selector list, so the SDK exercises the exact anchor a shop would ship.
function templateSetup(rule) {
  const base = setup(3);
  const hero = base.placements[0];
  return Object.assign({}, base, {
    placements: [
      Object.assign({}, hero, {
        anchor: {
          selector: rule.selector,
          insert_position: DOM_INSERT_POSITIONS[rule.insert_position] || "beforeend"
        }
      })
    ]
  });
}

/// One structural home page per Shoptet 3rd-generation template (`11d`). The anchor DOM matches
/// the preset selector (`#content.template-<name> .homepage-banner`), and the `<style id="sc-cls">`
/// block reserves the preset's exact heights the way the production `/template-include` does: on
/// the anchor's `::before` until the SDK mounts (guarded so it collapses the moment the wrapper
/// exists), and on the `[data-sc-placement]` wrapper itself.
function templatePage(name) {
  const presets = loadTemplatePresets();
  const template = presets.templates[name];
  const rule = template && template.home && template.home.hero_carousel;
  if (!rule) {
    return null;
  }
  const mobile = rule.min_height_mobile_px;
  const desktop = rule.min_height_desktop_px;
  // Production guards the placeholder with `:not(:has(> sc-placement))`; this fixture mounts the
  // SDK's `div[data-sc-placement]` wrapper, so the guard watches for that instead.
  const guard = ":not(:has(> [data-sc-placement]))";
  const anchorReservations = rule.selector
    .split(",")
    .map((selector) => selector.trim())
    .filter((selector) => selector.length > 0)
    .map(
      (selector) =>
        `@media (max-width:767px){${selector}${guard}::before{content:"";display:block;height:${mobile}px}}` +
        `@media (min-width:768px){${selector}${guard}::before{content:"";display:block;height:${desktop}px}}`
    )
    .join("\n");
  const clsStyle =
    `<style id="sc-cls">\n` +
    `[data-sc-placement="1"]{display:block;height:${mobile}px;contain:layout style;overflow:hidden}\n` +
    `@media (min-width:768px){[data-sc-placement="1"]{height:${desktop}px}}\n` +
    anchorReservations +
    `\n</style>`;
  return `<!doctype html>
<html lang="cs">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Shoptet 3rd gen — ${name} home</title>
<style>
  body { margin: 0; font-family: system-ui, sans-serif; color: #14161a; background: #fff; }
  header.site { display: flex; gap: 16px; align-items: center; padding: 12px 24px; border-bottom: 1px solid #e6e8ec; }
  header.site nav { display: flex; gap: 16px; font-size: 14px; }
  main { max-width: 1120px; margin: 0 auto; padding: 16px 24px 64px; }
  h1 { font-size: 24px; margin: 16px 0; }
  .grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(220px, 1fr)); gap: 16px; }
  .card { border: 1px solid #e6e8ec; border-radius: 12px; padding: 12px; }
  .card img { width: 100%; height: 160px; object-fit: cover; border-radius: 8px; }
  footer { padding: 24px; border-top: 1px solid #e6e8ec; font-size: 13px; color: #5b6169; }
</style>
${clsStyle}
<script src="/dist/sc.js" defer></script>
<script type="application/json" id="sc-setup">${JSON.stringify(templateSetup(rule))}</script>
</head>
<body data-sc-page-type="home">
<header class="site">
  <strong>Fixture shop</strong>
  <nav><a href="/">Home</a><a href="/kategorie/obuv">Category</a><a href="/kosik">Cart</a></nav>
</header>
<main>
  <div id="content" class="template-${name}">
    <div class="homepage-banner"></div>
    <h1>Novinky</h1>
    <div class="grid">
      <div class="card"><img src="/media/product.svg" alt="Sample boot"><p>Sample boot</p><p>1299,00 CZK</p></div>
      <div class="card"><img src="/media/product.svg" alt="Sample jacket"><p>Sample jacket</p><p>2490,00 CZK</p></div>
      <div class="card"><img src="/media/product.svg" alt="Sample cap"><p>Sample cap</p><p>390,00 CZK</p></div>
    </div>
  </div>
</main>
<footer>Fixture storefront for the merchant Playwright matrix.</footer>
</body>
</html>`;
}

function json(response, status, payload) {
  const body = JSON.stringify(payload);
  response.writeHead(status, { "content-type": "application/json", "cache-control": "no-store" });
  response.end(body);
}

function text(response, status, body, type = "text/html; charset=utf-8") {
  response.writeHead(status, { "content-type": type, "cache-control": "no-store" });
  response.end(body);
}

async function body(request, limit = 64 * 1024) {
  const chunks = [];
  let size = 0;
  for await (const chunk of request) {
    size += chunk.length;
    if (size > limit) {
      return null;
    }
    chunks.push(chunk);
  }
  return Buffer.concat(chunks).toString("utf8");
}

const server = createServer(async (request, response) => {
  const url = new URL(request.url || "/", `http://127.0.0.1:${PORT}`);
  const path = url.pathname;

  if (path === "/healthz") {
    return json(response, 200, { ok: true, kill: state.kill, events: state.events.length });
  }

  if (path === "/v1/e" && request.method === "POST") {
    const raw = await body(request);
    if (raw === null) {
      return json(response, 413, { error: "batch too large" });
    }
    let parsed;
    try {
      parsed = JSON.parse(raw);
    } catch (error) {
      return json(response, 400, { error: "invalid JSON" });
    }
    state.posts += 1;
    for (const event of parsed.events || []) {
      state.events.push(Object.assign({}, event, { _seq: parsed.seq }));
    }
    return json(response, 202, { accepted: (parsed.events || []).length });
  }

  if (path === "/__control/events") {
    return json(response, 200, { posts: state.posts, events: state.events });
  }

  if (path === "/__control/kill") {
    state.kill = url.searchParams.get("on") === "1";
    return json(response, 200, { kill: state.kill });
  }

  if (path === "/__control/reset") {
    state = { kill: false, events: [], posts: 0 };
    return json(response, 200, { reset: true });
  }

  if (path === "/template-include") {
    return text(response, 200, templateInclude(Number(url.searchParams.get("version") || 3)));
  }

  if (path === "/v/42.json" || /^\/v\/\d+\.json$/.test(path)) {
    return json(response, 200, {
      shop_id: SHOP_ID,
      version: 3,
      kill: state.kill,
      server_time: new Date().toISOString()
    });
  }

  if (path === "/static/sc-placements.css") {
    return text(response, 200, "sc-placement{display:block}", "text/css; charset=utf-8");
  }

  if (path.startsWith("/media/")) {
    return text(response, 200, media(path.replace("/media/", "")), "image/svg+xml");
  }

  const built = manifest();
  if (path === "/dist/sc.js" && built) {
    return text(response, 200, readFileSync(join(DIST, built.loaderFile), "utf8"), "text/javascript; charset=utf-8");
  }
  if (path.startsWith("/dist/") && existsSync(join(DIST, path.replace("/dist/", "")))) {
    return text(
      response,
      200,
      readFileSync(join(DIST, path.replace("/dist/", "")), "utf8"),
      "text/javascript; charset=utf-8"
    );
  }

  // Parameterized Shoptet 3rd-gen template homes (`11d`): /tpl/<name> for every key in
  // crates/shoptet/presets/templates.json.
  if (path.startsWith("/tpl/")) {
    const html = templatePage(decodeURIComponent(path.slice("/tpl/".length)));
    if (html !== null) {
      return text(response, 200, html);
    }
    return text(response, 404, "<!doctype html><title>404</title><h1>unknown template</h1>");
  }

  const baseline = path.startsWith("/baseline/");
  const name = baseline ? path.replace("/baseline/", "") : path === "/" ? "step-home" : null;
  if (name !== null || baseline) {
    const html = page(name, { includeSdk: !baseline, version: 3 });
    if (html !== null) {
      return text(response, 200, html);
    }
  }

  for (const [fixture, meta] of FIXTURE_TYPES) {
    if (path === meta.path) {
      const html = page(fixture, { includeSdk: true, version: 3 });
      if (html !== null) {
        return text(response, 200, html);
      }
    }
  }

  if (path.startsWith("/dist/")) {
    return json(response, 404, { error: "build the SDK first: cd sdk && npm run build" });
  }
  return text(response, 404, "<!doctype html><title>404</title><h1>404</h1>");
});

export function start(port = PORT) {
  return new Promise((resolve) => {
    server.listen(port, "127.0.0.1", () => resolve(server));
  });
}

export { server };

const isMain = process.argv[1] && process.argv[1].endsWith("server.mjs");
if (isMain) {
  start().then(() => {
    process.stdout.write(`e2e fixture server on http://127.0.0.1:${PORT}\n`);
  });
}
