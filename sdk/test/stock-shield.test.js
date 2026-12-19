import test from "node:test";
import assert from "node:assert/strict";

import {
  OOS_STORAGE_KEY,
  createStockShield,
  detectSoldOutProductIds,
  isDeadAvailability,
  safeSessionStorage,
  selectInStockItems
} from "../src/stock-shield.js";
import { OOS_SUPPRESSION_TTL_MS } from "../src/constants.js";
import { boot } from "../src/entry.js";

function jsonLdDoc(nodes) {
  return {
    querySelectorAll(selector) {
      assert.equal(selector, 'script[type="application/ld+json"]');
      return nodes;
    }
  };
}

function memoryStorage(initial) {
  const store = Object.assign({}, initial || {});
  return {
    getItem: (key) => (Object.prototype.hasOwnProperty.call(store, key) ? store[key] : null),
    setItem: (key, value) => {
      store[key] = String(value);
    },
    dump: () => store
  };
}

const A = { product_id: "sku-A", title: "A", in_stock: true };
const B = { product_id: "sku-B", title: "B", in_stock: true };
const C = { product_id: "sku-C", title: "C", in_stock: true };
const D = { product_id: "sku-D", title: "D", in_stock: true };

test("isDeadAvailability matches every schema.org dead-stock suffix", () => {
  for (const value of [
    "http://schema.org/OutOfStock",
    "https://schema.org/SoldOut",
    "https://schema.org/Discontinued"
  ]) {
    assert.equal(isDeadAvailability(value), true, value);
  }
  for (const value of ["http://schema.org/InStock", "https://schema.org/PreOrder", "", null, 3]) {
    assert.equal(isDeadAvailability(value), false, String(value));
  }
});

test("detectSoldOutProductIds reads Product offers and @graph entries", () => {
  const doc = jsonLdDoc([
    {
      textContent: JSON.stringify({
        "@type": "Product",
        productID: "guid-123",
        offers: { availability: "http://schema.org/OutOfStock" }
      })
    },
    {
      textContent: JSON.stringify({
        "@graph": [
          { "@type": "Product", sku: "guid-456", offers: [{ availability: "https://schema.org/InStock" }] },
          { "@type": "Product", sku: "guid-789", offers: [{ availability: "https://schema.org/SoldOut" }] }
        ]
      })
    },
    { textContent: "{not json" },
    { textContent: "" }
  ]);

  assert.deepEqual(detectSoldOutProductIds(doc), ["guid-123", "guid-789"]);
  assert.deepEqual(detectSoldOutProductIds(null), []);
});

test("JSON-LD sold-out swap renders the first primary_count in-stock items", () => {
  const storage = memoryStorage();
  const shield = createStockShield({
    storage,
    now: () => 1_000,
    ttlMs: OOS_SUPPRESSION_TTL_MS,
    personalDataAllowed: true
  });
  const doc = jsonLdDoc([
    {
      textContent: JSON.stringify({
        "@type": "Product",
        productID: "sku-A",
        offers: { availability: "http://schema.org/OutOfStock" }
      })
    }
  ]);

  assert.deepEqual(detectSoldOutProductIds(doc), ["sku-A"]);
  assert.equal(shield.suppress(["sku-A"]), 1);
  assert.equal(shield.isSuppressed("sku-A"), true);

  const selection = selectInStockItems({ primary_count: 2, items: [A, B, C, D] }, (id) =>
    shield.isSuppressed(id)
  );
  assert.equal(selection.primary_count, 2);
  assert.deepEqual(
    selection.items.map((item) => item.product_id),
    ["sku-B", "sku-C"]
  );

  const persisted = JSON.parse(storage.dump()[OOS_STORAGE_KEY]);
  assert.equal(persisted["sku-A"].ext_id, "sku-A");
  assert.equal(persisted["sku-A"].exp, 1_000 + OOS_SUPPRESSION_TTL_MS);
  assert.equal(Object.keys(persisted).length, 1, "only catalog metadata is stored");
});

test("suppression survives a reload through sessionStorage and expires after the TTL", () => {
  const storage = memoryStorage();
  let now = 5_000;
  const first = createStockShield({ storage, now: () => now, personalDataAllowed: true });
  first.suppress(["sku-A"]);
  assert.equal(first.isSuppressed("sku-A"), true);

  const reloaded = createStockShield({ storage, now: () => now + 1, personalDataAllowed: true });
  assert.equal(reloaded.isSuppressed("sku-A"), true);

  now = 5_000 + OOS_SUPPRESSION_TTL_MS + 1;
  assert.equal(reloaded.isSuppressed("sku-A"), false);
  assert.equal(reloaded.count(), 0);
});

test("private browsing storage failures never break the shield", () => {
  const hostile = {
    getItem() {
      throw new Error("SecurityError");
    },
    setItem() {
      throw new Error("SecurityError");
    }
  };
  const shield = createStockShield({ storage: hostile, now: () => 1, personalDataAllowed: true });
  assert.equal(shield.suppress(["sku-A"]), 1);
  assert.equal(shield.isSuppressed("sku-A"), true);

  const throwingWindow = {
    get sessionStorage() {
      throw new Error("SecurityError");
    }
  };
  assert.equal(safeSessionStorage(throwingWindow), null);
  assert.equal(safeSessionStorage({ sessionStorage: { ok: true } }).ok, true);
});

test("the legacy single-product payload still selects exactly one item", () => {
  assert.deepEqual(selectInStockItems({ items: [A] }).items, [A]);
  assert.deepEqual(selectInStockItems({ product: A }).items, [A]);
  assert.deepEqual(selectInStockItems({ items: [], product: A }).items, [A]);
  assert.deepEqual(selectInStockItems({}).items, []);
  assert.deepEqual(selectInStockItems(null).items, []);
});

test("out-of-stock items and short lists degrade without shifting layout", () => {
  const selection = selectInStockItems({ primary_count: 2, items: [A, { product_id: "sku-X", in_stock: false }, B] });
  assert.deepEqual(
    selection.items.map((item) => item.product_id),
    ["sku-A", "sku-B"]
  );

  const empty = selectInStockItems({ primary_count: 2, items: [] });
  assert.deepEqual(empty, { primary_count: 2, items: [] });

  const legacy = selectInStockItems({ product: A });
  assert.equal(legacy.primary_count, 1);
  assert.deepEqual(legacy.items, [A]);
});

test("unconsented modes keep the in-memory shield and never touch sessionStorage", () => {
  let reads = 0;
  let writes = 0;
  const watched = {
    getItem() {
      reads += 1;
      return null;
    },
    setItem() {
      writes += 1;
    }
  };

  for (const mode of [{}, { personalDataAllowed: false }, { personalDataAllowed: "true" }]) {
    const shield = createStockShield(Object.assign({ storage: watched, now: () => 10 }, mode));
    assert.equal(shield.suppress(["sku-A"]), 1, "the in-memory set always works");
    assert.equal(shield.isSuppressed("sku-A"), true);
    assert.equal(shield.count(), 1);
  }
  assert.equal(reads, 0, "no sessionStorage read without granted consent");
  assert.equal(writes, 0, "no sessionStorage write without granted consent");
});

test("granted consent mirrors the sold-out set into sessionStorage", () => {
  let writes = 0;
  const watched = {
    getItem: () => null,
    setItem() {
      writes += 1;
    }
  };
  const shield = createStockShield({ storage: watched, now: () => 10, personalDataAllowed: true });
  shield.suppress(["sku-A"]);
  assert.equal(writes, 1);
});

test("direct #sc= landing onto a sold-out PDP emits a diagnostic error with product_id and impression_id", () => {
  const sent = [];
  const imp = "0193c8a4-b200-7000-8000-000000000099";
  const doc = {
    body: { getAttribute: () => "product" },
    querySelectorAll(selector) {
      if (selector === 'script[type="application/ld+json"]') {
        return [
          {
            textContent: JSON.stringify({
              "@type": "Product",
              sku: "sku-dead",
              offers: { availability: "https://schema.org/OutOfStock" }
            })
          }
        ];
      }
      return [];
    },
    addEventListener() {}
  };
  const win = {
    document: doc,
    location: {
      origin: "https://shop.cz",
      pathname: "/produkt/dead",
      search: "",
      hash: "#sc=" + imp
    },
    history: { replaceState() {} },
    innerWidth: 1280,
    name: "",
    navigator: {},
    localStorage: memoryStorage(),
    setInterval: () => 1,
    clearInterval() {},
    setTimeout: () => 1,
    addEventListener() {},
    removeEventListener() {}
  };
  const instance = boot({
    win,
    doc,
    setup: {
      tenant_id: 1,
      shop_id: 2,
      version: 5,
      kill: false,
      consent: { mode: "aggregate", adapters: [] },
      placements: []
    },
    fetchFn: async (_url, opts) => {
      if (opts && typeof opts.body === "string") {
        sent.push(JSON.parse(opts.body));
      }
      return { status: 204 };
    }
  });
  instance.flush();
  instance.stop();

  const events = sent.flatMap((batch) => batch.events);
  const landing = events.find((e) => e.event_type === "landing");
  const error = events.find((e) => e.event_type === "error");
  assert.ok(landing, "landing event emitted from #sc= fragment");
  assert.equal(landing.impression_id, imp);
  assert.ok(error, "dead-stock PDP landing emits diagnostic error even without __sc_clk:");
  assert.equal(error.impression_id, imp);
  assert.equal(error.product_id, "sku-dead");
});
