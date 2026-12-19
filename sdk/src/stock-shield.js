// Client-side stock self-healing (ARCHITECTURE §4, AD-SERVING): a sold-out PDP product is
// detected from the platform's own JSON-LD with zero API calls, suppressed for 30 minutes and
// replaced instantly by the `n + 2` backup items the setup compiler already packed, so no dead
// SKU is ever shown and the pre-sized slot never shifts (CLS 0.00).
// Only product catalog metadata is stored here: no visitor_id, no session_id.

import { OOS_SUPPRESSION_TTL_MS } from "./constants.js";

export const OOS_STORAGE_KEY = "_sc_oos";

export function isDeadAvailability(value) {
  const text = typeof value === "string" ? value.toLowerCase() : "";
  return ["/outofstock", "/soldout", "/discontinued"].some((end) => text.endsWith(end));
}

function scan(node, out) {
  if (!node || typeof node !== "object") {
    return out;
  }
  if (Array.isArray(node)) {
    node.forEach((item) => scan(item, out));
    return out;
  }
  if (node["@graph"]) {
    scan(node["@graph"], out);
  }
  const offers = [].concat(node.offers || []);
  if ((node["@type"] !== "Product" && node["@type"] != null) || !offers.some((o) => o && isDeadAvailability(o.availability))) {
    return out;
  }
  const id = [node.productID, node.sku, node["@id"]].find((v) => typeof v === "string" && v.length > 0);
  if (id && out.indexOf(id) === -1) {
    out.push(id);
  }
  return out;
}

/// Product ids the shop itself declares unavailable on this page.
export function detectSoldOutProductIds(doc) {
  const nodes = (doc && doc.querySelectorAll && doc.querySelectorAll('script[type="application/ld+json"]')) || [];
  const out = [];
  for (const node of nodes) {
    try {
      scan(JSON.parse(node.textContent || "{}"), out);
    } catch (error) {
      // A malformed JSON-LD block must never break the page.
    }
  }
  return out;
}

/// `sessionStorage` throws on access in private browsing, so it is probed safely.
export function safeSessionStorage(win) {
  try {
    return win && win.sessionStorage ? win.sessionStorage : null;
  } catch (error) {
    return null;
  }
}

/// Ephemeral sold-out set: in memory in every consent mode, mirrored to `sessionStorage` with a TTL
/// only when consent is granted (ePrivacy Art. 5(3): unconsented modes keep zero device storage).
export function createStockShield(options) {
  const opts = options || {};
  const storage = opts.personalDataAllowed === true ? opts.storage : null;
  const nowFn = opts.now || Date.now;
  const ttl = opts.ttlMs || OOS_SUPPRESSION_TTL_MS;
  let entries = {};
  try {
    const parsed = JSON.parse((storage && storage.getItem(OOS_STORAGE_KEY)) || "{}");
    entries = parsed && typeof parsed === "object" ? parsed : {};
  } catch (error) {
    entries = {};
  }

  function live() {
    const at = nowFn();
    for (const id of Object.keys(entries)) {
      if (!(entries[id] && entries[id].exp > at)) {
        delete entries[id];
      }
    }
    return entries;
  }

  function save() {
    try {
      if (storage && storage.setItem) {
        storage.setItem(OOS_STORAGE_KEY, JSON.stringify(entries));
      }
    } catch (error) {
      // Private browsing keeps the in-memory set for this page view only.
    }
  }

  return {
    isSuppressed: (id) => typeof id === "string" && Object.prototype.hasOwnProperty.call(live(), id),
    suppress(ids) {
      const set = live();
      let added = 0;
      for (const id of ids || []) {
        if (typeof id !== "string" || id.length === 0 || set[id]) {
          continue;
        }
        set[id] = { ext_id: id, exp: nowFn() + ttl };
        added += 1;
      }
      if (added > 0) {
        save();
      }
      return added;
    },
    count: () => Object.keys(live()).length
  };
}

/// Keeps the first `primary_count` in-stock, non-suppressed items. `candidate.product` is the
/// legacy single-item payload and keeps working.
export function selectInStockItems(candidate, isSuppressed) {
  const source = candidate || {};
  const want = source.primary_count > 0 ? source.primary_count : 1;
  const all = Array.isArray(source.items) && source.items.length > 0 ? source.items : source.product ? [source.product] : [];
  const usable = all.filter((item) => item && item.in_stock !== false && !(isSuppressed && isSuppressed(item.product_id)));
  return { primary_count: want, items: usable.slice(0, want) };
}
