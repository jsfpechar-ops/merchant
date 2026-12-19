// `pdp_sponsored` renderer: "you may also like" on a product-detail page.
// The items arrive already filtered by the JSON-LD stock shield (`n + 2` swap), so a sold-out
// product is never advertised here, and no "was" price is invented for EU Omnibus.

import { el } from "./safe-dom.js";
import { clickable, priceNodes, sponsoredLabel } from "./format-parts.js";
import { isSafeHref } from "./safe-dom.js";
import { decorateClickHref } from "../traffic.js";

function tile(doc, product, opts) {
  const item = product || {};
  const href = isSafeHref(item.href)
    ? decorateClickHref(item.href, opts.impressionId, opts.origin)
    : null;
  const thumb = isSafeHref(item.img) ? el(doc, "img", {
    class: "sc-pdp-thumb",
    src: item.img,
    alt: typeof item.title === "string" ? item.title : "Sponsored product",
    loading: "lazy",
    decoding: "async"
  }) : null;

  const body = el(doc, "div", { class: "sc-pdp-body" }, [
    el(doc, "p", { class: "sc-pdp-title", text: item.title || "" }),
    el(doc, "div", { class: "sc-prices" }, priceNodes(doc, item))
  ]);

  const attrs = { class: "sc-pdp-tile" };
  if (href) {
    attrs.href = href;
    attrs.rel = "sponsored noopener";
  }
  return el(doc, href ? "a" : "div", attrs, [thumb, body]);
}

export function renderPdpSponsored(options) {
  const opts = options || {};
  const doc = opts.doc;
  const selection = opts.selection || {};
  const items = Array.isArray(selection.items) ? selection.items : [];
  if (items.length === 0) {
    return null;
  }

  const tiles = items.slice(0, 3).map((item) => tile(doc, item, opts));
  return {
    element: clickable(doc, opts, {
      class: "sc-pdp",
      "data-sc-format": "pdp_sponsored",
      role: "complementary",
      "aria-label": "You may also like, sponsored"
    }, [
      el(doc, "div", { class: "sc-pdp-head" }, [
        sponsoredLabel(doc),
        el(doc, "span", { class: "sc-pdp-title-text", text: "You may also like" })
      ]),
      el(doc, "div", { class: "sc-pdp-grid" }, tiles)
    ])
  };
}
