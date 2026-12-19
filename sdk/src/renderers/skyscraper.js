// `skyscraper` renderer: 160×600 / 300×600 tower for the sidebar column, desktop only.
// A reserved aspect box keeps CLS at 0.00, and the whole card is one keyboard-reachable target.

import { el } from "./safe-dom.js";
import { FORMAT_RULES } from "./format-rules.js";
import { clickable, creativeImage, dsaNote, ratio, sponsoredLabel } from "./format-parts.js";

export function renderSkyscraper(options) {
  const opts = options || {};
  const doc = opts.doc;
  const win = opts.win || {};
  const creative = opts.creative || {};
  const aspect = opts.aspect || FORMAT_RULES.skyscraper.aspect;
  const wide = (win.innerWidth || 1024) >= 768;
  const image = creativeImage(doc, creative, wide, "sc-skyscraper-img");
  if (!image) {
    return null;
  }

  const nodes = [image, el(doc, "div", { class: "sc-skyscraper-body" }, [sponsoredLabel(doc)])];
  const note = dsaNote(doc, opts.sponsor);
  if (note) {
    nodes.push(note);
  }

  return {
    element: clickable(doc, opts, {
      class: "sc-skyscraper",
      "data-sc-format": "skyscraper",
      tabindex: "0",
      "aria-label": creative.alt || "Sponsored offer",
      style: {
        "aspect-ratio": ratio(aspect.d, "300:600"),
        "--sc-aspect-d": ratio(aspect.d, "300:600"),
        "--sc-aspect-m": ratio(aspect.m, "300:600")
      }
    }, nodes)
  };
}
