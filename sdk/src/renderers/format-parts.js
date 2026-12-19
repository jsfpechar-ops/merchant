// Small building blocks shared by the five format-chunk renderers. Nothing here is format
// specific, so the chunk ships this module once and every renderer imports it.

import { el, isSafeHref, isSafeImageUrl, pickResponsiveImage } from "./safe-dom.js";
import { decorateClickHref } from "../traffic.js";

/// The image for the current viewport, or `null` when the creative has no usable source.
export function creativeImage(doc, creative, wide, className) {
  const img = (creative && creative.img) || {};
  const src = wide ? img.d || img.m : img.m || img.d;
  if (!isSafeImageUrl(src)) {
    return null;
  }
  const alt = creative && typeof creative.alt === "string" && creative.alt.length > 0
    ? creative.alt
    : "Advertisement";
  return el(doc, "img", {
    class: className || "sc-img",
    src,
    alt,
    loading: "lazy",
    decoding: "async"
  });
}

/// A click-through target, decorated with the single-tab `#sc=` handoff. Never `javascript:`.
export function creativeHref(creative, opts) {
  const spec = opts || {};
  const raw = (creative && creative.href) || "";
  return isSafeHref(raw) ? decorateClickHref(raw, spec.impressionId, spec.origin) : null;
}

/// The mandatory "Sponsored" marker. Every paid item carries one, in every format.
export function sponsoredLabel(doc) {
  return el(doc, "span", { class: "sc-sponsored", text: "Sponsored" });
}

/// Advertiser / payer transparency (EU DSA). Renders nothing when the sponsor is incomplete.
export function dsaNote(doc, sponsor) {
  if (!sponsor || typeof sponsor.advertiser !== "string" || sponsor.advertiser.length === 0) {
    return null;
  }
  return el(doc, "div", { class: "sc-dsa" }, [
    sponsoredLabel(doc),
    el(doc, "span", {
      class: "sc-dsa-detail",
      text:
        "Advertiser: " +
        sponsor.advertiser +
        " · Paid for by: " +
        String(sponsor.paid_by || sponsor.advertiser)
    })
  ]);
}

/// Prices that the platform already certified. A "was" price is never inferred here: EU Omnibus
/// allows one only when the merchant supplied the compliant reference (`was_price_compliant`).
export function priceNodes(doc, product) {
  const nodes = [];
  const item = product || {};
  if (typeof item.price_formatted === "string" && item.price_formatted.length > 0) {
    nodes.push(el(doc, "span", { class: "sc-price", text: item.price_formatted }));
  }
  if (
    item.was_price_compliant === true &&
    typeof item.was_price_formatted === "string" &&
    item.was_price_formatted.length > 0
  ) {
    nodes.push(el(doc, "span", { class: "sc-was", text: item.was_price_formatted }));
  }
  return nodes;
}

/// Wraps `nodes` in an anchor when the creative has a safe target, and in a plain node otherwise.
export function clickable(doc, opts, attrs, nodes) {
  const href = creativeHref(opts.creative, opts);
  const spec = Object.assign({}, attrs);
  if (href) {
    spec.href = href;
    if (opts.sponsor) {
      spec.rel = "sponsored noopener";
    }
  }
  return el(doc, href ? "a" : "div", spec, nodes);
}

/// Responsive image for the slot's rendered width, or `null` when no source is usable.
export function creativeImageAt(doc, creative, slotWidth, className) {
  const src = pickResponsiveImage((creative && creative.img) || {}, slotWidth);
  if (!isSafeImageUrl(src)) {
    return null;
  }
  const alt = creative && typeof creative.alt === "string" && creative.alt.length > 0
    ? creative.alt
    : "Advertisement";
  return el(doc, "img", {
    class: className || "sc-img",
    src,
    alt,
    loading: "lazy",
    decoding: "async"
  });
}

/// `"16:9"` → `"16 / 9"`, so a reserved box never shifts layout while the image loads.
export function ratio(value, fallback) {
  return String(value || fallback).replace(":", " / ");
}
