// `native-tile` renderer: an in-content tile for blog / magazine pages.
// It borrows the host page's rhythm with neutral classes (`.sc-card`, `.sc-badge`) but still
// carries the visible "Sponsored" marker and, when a sponsor paid, the advertiser/payer note.

import { el } from "./safe-dom.js";
import { FORMAT_RULES } from "./format-rules.js";
import { clickable, creativeImage, dsaNote, ratio, sponsoredLabel } from "./format-parts.js";

export function renderNativeTile(options) {
  const opts = options || {};
  const doc = opts.doc;
  const win = opts.win || {};
  const creative = opts.creative || {};
  const aspect = opts.aspect || FORMAT_RULES.native_tile.aspect;
  const wide = (win.innerWidth || 1024) >= 768;
  const image = creativeImage(doc, creative, wide, "sc-card-img");

  const head = el(doc, "div", { class: "sc-card-head" }, [
    sponsoredLabel(doc),
    el(doc, "span", {
      class: "sc-badge",
      text: typeof creative.kicker === "string" && creative.kicker.length > 0
        ? creative.kicker
        : "Partner content"
    })
  ]);

  const nodes = [head];
  if (image) {
    nodes.push(image);
  }
  nodes.push(
    el(doc, "div", { class: "sc-card-body" }, [
      el(doc, "p", {
        class: "sc-card-title",
        text: typeof creative.title === "string" ? creative.title : ""
      }),
      el(doc, "p", {
        class: "sc-card-teaser",
        text: typeof creative.teaser === "string" ? creative.teaser : ""
      })
    ])
  );

  // The advertiser note is mandatory whenever a sponsor paid for the placement.
  const paid = Number(opts.sponsorId) > 0;
  const note = dsaNote(doc, opts.sponsor);
  if (note) {
    nodes.push(note);
  } else if (paid) {
    nodes.push(el(doc, "div", { class: "sc-dsa" }, [sponsoredLabel(doc)]));
  }

  return {
    element: clickable(doc, opts, {
      class: "sc-card sc-native",
      "data-sc-format": "native_tile",
      role: "article",
      "aria-label": "Sponsored article",
      style: {
        "aspect-ratio": ratio(aspect.d, "16:9"),
        "--sc-aspect-d": ratio(aspect.d, "16:9"),
        "--sc-aspect-m": ratio(aspect.m, "16:9")
      }
    }, nodes)
  };
}
