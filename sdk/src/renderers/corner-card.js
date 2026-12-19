// `corner-card` renderer: a small dismissible card in the viewport corner.
// It is never mounted on checkout/payment steps (`format-rules.js` gates the whole format), it
// respects the in-memory per-page dismissal, and its close button is a real, focusable button that
// reports the `dismiss` event.

import { el } from "./safe-dom.js";
import { FORMAT_RULES } from "./format-rules.js";
import { clickable, creativeImageAt, dsaNote, ratio, sponsoredLabel } from "./format-parts.js";

export function renderCornerCard(options) {
  const opts = options || {};
  const doc = opts.doc;
  const win = opts.win || {};
  const creative = opts.creative || {};
  const aspect = opts.aspect || FORMAT_RULES.corner_card.aspect;
  const slotWidth = opts.slotWidth || win.innerWidth || 1024;
  if (opts.suppressed === true) {
    return null;
  }

  const close = el(doc, "button", {
    type: "button",
    class: "sc-corner-close",
    "aria-label": "Dismiss this offer",
    text: "×"
  });
  close.addEventListener("click", (event) => {
    if (event && typeof event.preventDefault === "function") {
      event.preventDefault();
      event.stopPropagation();
    }
    const card = close.parentNode;
    if (card && card.parentNode) {
      card.parentNode.removeChild(card);
    }
    if (typeof opts.onDismiss === "function") {
      opts.onDismiss();
    }
  });

  const image = creativeImageAt(doc, creative, slotWidth, "sc-corner-img");
  const body = el(doc, "div", { class: "sc-corner-body" }, [
    sponsoredLabel(doc),
    el(doc, "p", {
      class: "sc-corner-title",
      text: typeof creative.title === "string" && creative.title.length > 0
        ? creative.title
        : "Offer"
    })
  ]);

  const nodes = [close];
  if (image) {
    nodes.push(image);
  }
  nodes.push(body);
  const note = dsaNote(doc, opts.sponsor);
  if (note) {
    nodes.push(note);
  }

  return {
    element: clickable(doc, opts, {
      class: "sc-corner",
      "data-sc-format": "corner_card",
      role: "complementary",
      "aria-label": "Sponsored offer, dismissible",
      style: {
        "--sc-aspect-d": ratio(aspect.d, "4:3"),
        "--sc-aspect-t": ratio(aspect.t, "4:3"),
        "--sc-aspect-m": ratio(aspect.m, "4:3")
      }
    }, nodes)
  };
}
