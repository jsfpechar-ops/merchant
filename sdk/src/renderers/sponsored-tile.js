// Sponsored product tile (in-grid and basket). Our own Shadow DOM card, never a theme clone.
// Renders the shared `04b` candidate payload `{ primary_count, items: [...] }` inside a
// pre-sized container so a sold-out swap never shifts layout (CLS 0.00), with the legacy
// single `product` shape kept working.

import { el, isSafeHref, isSafeImageUrl } from "./safe-dom.js";
import { decorateClickHref } from "../traffic.js";

function prices(doc, product) {
  const nodes = [];
  if (typeof product.price_formatted === "string" && product.price_formatted.length > 0) {
    nodes.push(el(doc, "span", { class: "sc-price", text: product.price_formatted }));
  }
  // EU Omnibus: a "was" price only when the platform supplied a compliant one.
  if (
    product.was_price_compliant === true &&
    typeof product.was_price_formatted === "string" &&
    product.was_price_formatted.length > 0
  ) {
    nodes.push(el(doc, "span", { class: "sc-was", text: product.was_price_formatted }));
  }
  return nodes;
}

function dsa(doc, sponsor) {
  const info = el(doc, "button", {
    type: "button",
    class: "sc-info",
    "aria-label": "Advertiser information",
    "aria-expanded": "false",
    text: "ⓘ"
  });
  const tip = el(doc, "span", {
    class: "sc-tooltip",
    role: "note",
    hidden: true,
    text: "Advertiser: " + String(sponsor.advertiser || "") + " · Paid for by: " + String(sponsor.paid_by || "")
  });
  info.addEventListener("click", () => {
    const open = info.getAttribute("aria-expanded") === "true";
    info.setAttribute("aria-expanded", open ? "false" : "true");
    if (open) {
      tip.setAttribute("hidden", "");
    } else {
      tip.removeAttribute("hidden");
    }
  });
  return el(doc, "div", { class: "sc-dsa" }, [
    el(doc, "span", { class: "sc-sponsored", text: "Sponsored" }),
    info,
    tip
  ]);
}

function card(doc, product, sponsor, opts) {
  const href = isSafeHref(product.href) ? decorateClickHref(product.href, opts.impressionId, opts.origin) : null;

  const body = el(doc, "div", { class: "sc-body" }, [
    el(doc, "p", { class: "sc-title", text: product.title || "" }),
    el(doc, "div", { class: "sc-prices" }, prices(doc, product))
  ]);
  if (product.in_stock !== false) {
    body.appendChild(el(doc, "span", { class: "sc-stock", text: "In stock" }));
  }
  if (sponsor) {
    body.appendChild(dsa(doc, sponsor));
  }

  const nodes = [
    el(doc, "div", { class: "sc-media" }, [
      el(doc, "img", {
        class: "sc-img",
        src: isSafeImageUrl(product.image) ? product.image : "",
        alt: typeof product.alt === "string" ? product.alt : String(product.title || ""),
        loading: "lazy",
        decoding: "async"
      })
    ]),
    body
  ];

  if (opts.variant === "basket" && typeof opts.onAddToCart === "function") {
    const atc = el(doc, "button", { type: "button", class: "sc-atc", text: "Add to cart" });
    atc.addEventListener("click", () => opts.onAddToCart(product));
    nodes.push(atc);
  }

  const attrs = { class: "sc-link" };
  if (href) {
    attrs.href = href;
    if (sponsor) {
      attrs.rel = "sponsored noopener";
    }
  }
  return el(doc, href ? "a" : "div", attrs, nodes);
}

export function renderSponsoredTile(options) {
  const opts = options || {};
  const doc = opts.doc;
  const sponsor = opts.sponsor && Object.keys(opts.sponsor).length > 0 ? opts.sponsor : null;
  const variant = opts.variant === "basket" ? "basket" : "grid";
  const attrs = {
    class: "sc-tile sc-tile-" + variant,
    "data-sc-format": variant === "basket" ? "basket_sponsored" : "in_grid_sponsored"
  };

  if (Array.isArray(opts.items) && opts.items.length > 0) {
    attrs.class += " sc-tile-list";
    attrs["data-sc-primary-count"] = String(opts.primaryCount > 0 ? opts.primaryCount : opts.items.length);
    const slots = opts.items.map((item) =>
      el(doc, "div", { class: "sc-slot" }, [card(doc, item || {}, sponsor, opts)])
    );
    return { element: el(doc, "div", attrs, slots) };
  }

  return { element: el(doc, "div", attrs, [card(doc, opts.product || {}, sponsor, opts)]) };
}
