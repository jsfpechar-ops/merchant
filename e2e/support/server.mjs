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
