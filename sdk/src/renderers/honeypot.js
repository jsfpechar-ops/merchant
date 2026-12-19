// Invisible honeypot: only bots see or click it, so any interaction labels the session GIVT.

import { el, setStyle } from "./safe-dom.js";

export function renderHoneypot(options) {
  const opts = options || {};
  const element = el(opts.doc, "div", {
    class: "sc-honeypot",
    "data-sc-format": "honeypot",
    "aria-hidden": "true",
    tabindex: "-1"
  });
  setStyle(element, {
    position: "absolute",
    left: "-9999px",
    width: "1px",
    height: "1px",
    overflow: "hidden",
    opacity: "0",
    "pointer-events": "none"
  });
  element.addEventListener("click", () => {
    if (typeof opts.onInteraction === "function") {
      opts.onInteraction("honeypot");
    }
  });
  return { element };
}
