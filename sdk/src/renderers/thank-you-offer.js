// `thank_you_offer` renderer: a non-blocking offer tile on the order-confirmation page.
// It never covers the order summary, never asks for anything, and links only to `https:` or
// site-relative targets.

import { el } from "./safe-dom.js";
import { FORMAT_RULES } from "./format-rules.js";
import { clickable, creativeImage, dsaNote, ratio, sponsoredLabel } from "./format-parts.js";

export function renderThankYouOffer(options) {
  const opts = options || {};
  const doc = opts.doc;
  const creative = opts.creative || {};
  const aspect = opts.aspect || FORMAT_RULES.thank_you_offer.aspect;
  const image = creativeImage(doc, creative, false, "sc-offer-img");

  const nodes = [
    el(doc, "div", { class: "sc-offer-body" }, [
      sponsoredLabel(doc),
      el(doc, "p", {
        class: "sc-offer-title",
        text: typeof creative.title === "string" && creative.title.length > 0
          ? creative.title
          : "Your offer"
      })
    ])
  ];
  if (image) {
    nodes.unshift(image);
  }
  const note = dsaNote(doc, opts.sponsor);
  if (note) {
    nodes.push(note);
  }

  return {
    element: clickable(doc, opts, {
      class: "sc-offer",
      "data-sc-format": "thank_you_offer",
      role: "complementary",
      "aria-label": "Sponsored offer",
      style: {
        "aspect-ratio": ratio(aspect.d, "3:1"),
        "--sc-aspect-d": ratio(aspect.d, "3:1"),
        "--sc-aspect-m": ratio(aspect.m, "4:1")
      }
    }, nodes)
  };
}
