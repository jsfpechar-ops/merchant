// `strip` renderer: responsive promo bar with a reserved aspect ratio (CLS 0.00).

import { el, isSafeHref, isSafeImageUrl, pickResponsiveImage } from "./safe-dom.js";
import { decorateClickHref } from "../traffic.js";

const ratio = (v, f) => String(v || f).replace(":", " / ");

const copyNodes = (doc, creative) =>
  ["headline", "cta"]
    .filter((k) => typeof creative[k] === "string" && creative[k].length > 0)
    .map((k) => el(doc, "span", { class: "sc-" + k, text: creative[k] }));

export function renderStrip(options) {
  const opts = options || {};
  const doc = opts.doc;
  const win = opts.win || {};
  const creative = opts.creative || {};
  const aspect = opts.aspect || {};
  const src = pickResponsiveImage(creative.img, opts.slotWidth || win.innerWidth || 1024);
  const href = isSafeHref(creative.href)
    ? decorateClickHref(creative.href, opts.impressionId, opts.origin)
    : null;

  const nodes = [
    el(doc, "img", {
      class: "sc-strip-img",
      src: isSafeImageUrl(src) ? src : "",
      alt: typeof creative.alt === "string" && creative.alt.length > 0 ? creative.alt : "Advertisement",
      loading: "lazy",
      decoding: "async"
    })
  ].concat(copyNodes(doc, creative));

  if (opts.sponsor && typeof opts.sponsor.advertiser === "string") {
    nodes.push(
      el(doc, "div", { class: "sc-dsa" }, [
        el(doc, "span", { class: "sc-sponsored", text: "Sponsored" }),
        el(doc, "span", {
          class: "sc-dsa-detail",
          text:
            "Advertiser: " +
            opts.sponsor.advertiser +
            " · Paid for by: " +
            String(opts.sponsor.paid_by || opts.sponsor.advertiser)
        })
      ])
    );
  }

  const attrs = {
    class: "sc-strip",
    "data-sc-format": "strip",
    style: {
      "aspect-ratio": ratio(aspect.d, "8:1"),
      "--sc-aspect-t": ratio(aspect.t, "6:1")
    }
  };
  if (href) {
    attrs.href = href;
    if (opts.sponsor) {
      attrs.rel = "sponsored noopener";
    }
  }
  return { element: el(doc, href ? "a" : "div", attrs, nodes) };
}
