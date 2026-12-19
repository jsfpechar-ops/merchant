// `<sc-placement>`: open ShadowRoot with four CSS custom properties, so the theme's look is
// inherited without CSS leaking either way.

import { el } from "./safe-dom.js";

export const PLACEMENT_ELEMENT_NAME = "sc-placement";

export const PLACEMENT_SHADOW_CSS =
  ":host{display:block;contain:layout style;container-type:inline-size;font-family:var(--sc-font,inherit);" +
  "color:var(--sc-fg,inherit);--sc-accent:var(--sc-accent,#0b6bcb);" +
  "--sc-radius:var(--sc-radius,10px);--sc-gap:var(--sc-gap,12px)}" +
  "[data-sc-placement]{container-type:inline-size}" +
  ".sc-hero,.sc-strip{position:relative;display:block;width:100%;overflow:hidden;" +
  "border-radius:var(--sc-radius)}" +
  "@container(min-width:900px){.sc-hero{max-height:min(640px,70vh)}}" +
  ".sc-corner{margin-bottom:env(safe-area-inset-bottom);margin-right:env(safe-area-inset-right)}" +
  ".sc-track{position:absolute;inset:0;display:flex;height:100%;width:100%}" +
  ".sc-slide{display:flex;height:100%;width:100%;align-items:center;justify-content:center}" +
  ".sc-slide-img{max-height:100%;max-width:100%;display:block;object-fit:cover}" +
  ".sc-pause{position:absolute;right:var(--sc-gap);bottom:var(--sc-gap);z-index:2;border:0;" +
  "border-radius:999px;padding:6px 12px;cursor:pointer;background:#000000b3;color:#fff;font:inherit}" +
  ".sc-link{display:flex;flex-direction:column;gap:var(--sc-gap);text-decoration:none;color:inherit}" +
  ".sc-tile-basket .sc-link{flex-direction:row;align-items:center}" +
  ".sc-img{width:100%;height:auto;aspect-ratio:16 / 9;object-fit:cover;display:block;" +
  "border-radius:var(--sc-radius)}" +
  ".sc-title{margin:0;font-weight:600}" +
  ".sc-prices{display:flex;gap:8px;align-items:baseline}" +
  ".sc-was{opacity:.7;text-decoration:line-through}" +
  ".sc-stock,.sc-dsa,.sc-tooltip{font-size:12px;opacity:.85}" +
  ".sc-dsa{display:flex;gap:6px;align-items:center}" +
  ".sc-info{border:0;background:none;cursor:pointer;font:inherit;color:inherit}" +
  ".sc-atc{border:0;border-radius:var(--sc-radius);padding:8px 12px;cursor:pointer;" +
  "background:var(--sc-accent);color:#fff;font:inherit}" +
  // Pre-sized product list: the box is reserved before the network answers, so swapping a
  // sold-out item for a backup never shifts the page (CLS 0.00).
  ".sc-tile-list{display:grid;grid-template-columns:repeat(auto-fill,minmax(180px,1fr));" +
  "gap:var(--sc-gap);width:100%;height:100%;overflow:hidden;contain:layout}" +
  ".sc-slot{display:flex;min-width:0}";

/// The same rules, addressed at the light-DOM wrapper `[data-sc-placement]` instead of `:host`.
/// Without this, a creative appended into the theme's wrapper is unstyled: its track is not
/// absolutely positioned and its pause button sits in normal flow, which shifts the page by the
/// height of the image (a real CLS regression, caught by the `04g` matrix).
export const PLACEMENT_DOCUMENT_CSS = PLACEMENT_SHADOW_CSS.replace(/:host/g, "sc-placement");

/// Injects the document-level rules once per page.
export function ensurePlacementStyles(win, doc) {
  if (!doc || typeof doc.createElement !== "function" || !doc.head) {
    return false;
  }
  if (typeof doc.querySelector === "function" && doc.querySelector("style[data-sc-styles]")) {
    return true;
  }
  const style = el(doc, "style", { "data-sc-styles": "1", text: PLACEMENT_DOCUMENT_CSS });
  doc.head.appendChild(style);
  return true;
}

export function definePlacementElement(win, doc, render, options) {
  const settings = options || {};
  const registry = win && win.customElements;
  if (!registry || typeof win.HTMLElement !== "function") {
    return false;
  }
  if (typeof registry.get === "function" && registry.get(PLACEMENT_ELEMENT_NAME)) {
    return true;
  }

  class ScPlacement extends win.HTMLElement {
    connectedCallback() {
      if (this.__scMounted) {
        return;
      }
      this.__scMounted = true;
      const shadow = this.attachShadow({ mode: "open" });
      shadow.appendChild(el(doc, "style", { text: PLACEMENT_SHADOW_CSS }));
      const host = el(doc, "div", { class: "sc-host" });
      shadow.appendChild(host);
      if (settings.stockShield) {
        this.__scStockShield = settings.stockShield;
      }
      if (typeof render === "function") {
        render(this, host);
      }
    }
  }

  registry.define(PLACEMENT_ELEMENT_NAME, ScPlacement);
  return true;
}
