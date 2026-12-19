// Merchant-only visual anchor picker.
//
// It is never part of the shopper bundle: `sc.js` substitutes `sc.picker.js` for the SDK only when the
// page URL carries `sc_picker=1` (query) or `#sc-picker=1` (fragment). A merchant opens their own
// shop with that flag, clicks the element an ad should attach to, and copies the selector it prints
// into the dashboard. Nothing is sent anywhere; the selector is written to the clipboard or shown for
// manual copying.
//
// v2 (brief 10c) — Smart Auto-Page Recognizer. `detectPlatform` names the CMS from safe read-only
// signals and `scanRecommendedSlots` ranks the best banner slots with deterministic geometric +
// semantic scoring; the overlay shows the detected platform + recommendation count alongside the
// manual hover/click selector with an insert-position mode. Every node is built with `el()` from
// safe-dom.js; the file never injects markup as HTML strings (zero HTML-sink APIs).

import { el, isPaymentStep } from "./renderers/safe-dom.js";

export const PICKER_QUERY_FLAG = "sc_picker=1";
export const PICKER_HASH_FLAG = "#sc-picker=1";

// DOM insert positions, mirroring `INSERT_POSITIONS` in entry.js and the `insertAdjacentElement`
// positions findAnchor() passes through. The server preset table spells the same four in
// snake_case (`before_begin`, …); the picker emits the DOM spelling the SDK runtime accepts.
export const INSERT_POSITIONS = ["beforebegin", "afterbegin", "beforeend", "afterend"];

// Geometry guards for slot scoring. Picker-local: the shared protocol limits live in constants.js,
// which this brief's scope boundary does not allow editing.
const HERO_MIN_WIDTH = 600;
const FOLD_TOP = 900;
const STRIP_MIN_WIDTH = 600;
const SIDEBAR_MIN_WIDTH = 220;
const SIDEBAR_MAX_WIDTH = 360;
const SIDEBAR_MIN_HEIGHT = 400;
const DEFAULT_SLOT_LIMIT = 5;
const ABOVE_FOLD_BONUS = 15;

/// True only for an explicit merchant preview request.
export function isPickerRequested(win) {
  const scope = win || {};
  const search = scope.location && typeof scope.location.search === "string" ? scope.location.search : "";
  const hash = scope.location && typeof scope.location.hash === "string" ? scope.location.hash : "";
  return search.indexOf(PICKER_QUERY_FLAG) !== -1 || hash.indexOf(PICKER_HASH_FLAG) !== -1;
}

const IDENTIFYING_ATTRIBUTES = [
  "data-sc-placement",
  "data-sc-preset",
  "id",
  "data-testid",
  "itemprop",
  "role"
];

function esc(value) {
  // Escapes only what a CSS attribute selector needs; the value is never inserted as markup.
  return String(value).replace(/(["\\])/g, "\\$1");
}

function tagOf(element) {
  const tag = element && typeof element.tagName === "string" ? element.tagName.toLowerCase() : "";
  return /^[a-z][a-z0-9-]*$/.test(tag) ? tag : "div";
}

function attributeValue(element, name) {
  if (!element || typeof element.getAttribute !== "function") {
    return null;
  }
  const value = element.getAttribute(name);
  return typeof value === "string" && value.length > 0 ? value : null;
}

/// A stable, minimal CSS selector for `element`: the nearest identifying ancestor plus one step down.
///
/// Pure and total: a hostile or missing element yields `null` rather than a selector nobody can use.
export function describeTarget(element) {
  if (!element) {
    return null;
  }
  for (const name of IDENTIFYING_ATTRIBUTES) {
    const value = attributeValue(element, name);
    if (value !== null) {
      return "[" + name + '="' + esc(value) + '"]';
    }
  }
  const parent = element.parentElement;
  if (parent) {
    for (const name of IDENTIFYING_ATTRIBUTES) {
      const value = attributeValue(parent, name);
      if (value !== null) {
        return "[" + name + '="' + esc(value) + '"] > ' + tagOf(element);
      }
    }
  }
  return tagOf(element);
}

/// Where an ad should go relative to the target, normalized to a DOM insert position findAnchor()
/// accepts. Legacy dashboard modes map onto the four: before→beforebegin, after→afterend and
/// inside (or anything unrecognized)→beforeend, which is the runtime default.
export function insertPositionFor(mode) {
  if (INSERT_POSITIONS.indexOf(mode) !== -1) {
    return mode;
  }
  if (mode === "before") {
    return "beforebegin";
  }
  if (mode === "after") {
    return "afterend";
  }
  return "beforeend";
}

function domReferences(doc, marker) {
  if (!doc || typeof doc.querySelector !== "function") {
    return false;
  }
  return Boolean(doc.querySelector('[src*="' + marker + '"],[href*="' + marker + '"]'));
}

/// Detects the storefront platform from safe read-only DOM/window signals.
/// Returns one of: "shoptet" | "shopify" | "woocommerce" | "wordpress" | "prestashop" | "web_embed".
export function detectPlatform(doc, win) {
  const w = win || {};
  const d = doc || {};
  if (w.shoptet || domReferences(d, "cdn.myshoptet.com")) {
    return "shoptet";
  }
  if (w.Shopify) {
    return "shopify";
  }
  if (w.prestashop) {
    return "prestashop";
  }
  const body = d.body;
  const bodyClass = body && typeof body.className === "string" ? body.className : "";
  // WooCommerce runs on WordPress, so its body class must win over generic wp-content references.
  if (/(^|\s)woocommerce(\s|$)/.test(bodyClass)) {
    return "woocommerce";
  }
  if (domReferences(d, "wp-content")) {
    return "wordpress";
  }
  return "web_embed";
}

// Candidate slot kinds, in scanning order. `query` is the semantic signal; the numeric gates keep
// the geometry honest. `base` scores rank hero > grid > strip > sidebar before the fold bonus.
const SLOT_KINDS = [
  {
    format: "hero_carousel",
    label: "Hero Carousel",
    query: 'main, [role="main"], #content, .homepage-banner',
    insert: "afterbegin",
    base: 100,
    minWidth: HERO_MIN_WIDTH,
    maxTop: FOLD_TOP
  },
  {
    format: "in_grid_sponsored",
    label: "In-Grid Sponsored",
    query: '.products, .products-block, ul.products, .product-grid, [itemtype*="Product"]',
    insert: "afterbegin",
    base: 70
  },
  {
    format: "strip",
    label: "Strip",
    query: "section, .strip, .banner",
    insert: "afterend",
    base: 50,
    minWidth: STRIP_MIN_WIDTH
  },
  {
    format: "skyscraper",
    label: "Skyscraper",
    query: "aside, .sidebar",
    insert: "afterbegin",
    base: 40,
    minWidth: SIDEBAR_MIN_WIDTH,
    maxWidth: SIDEBAR_MAX_WIDTH,
    minHeight: SIDEBAR_MIN_HEIGHT
  }
];

// Hard-exclusion tags from the brief, plus script/style whose contents are never ad slots.
const EXCLUDED_TAGS = ["header", "nav", "footer", "form", "input", "script", "style"];

function rectOf(element) {
  const zero = { width: 0, height: 0, top: 0, left: 0 };
  if (!element || typeof element.getBoundingClientRect !== "function") {
    return zero;
  }
  const rect = element.getBoundingClientRect() || zero;
  return {
    width: Number(rect.width) || 0,
    height: Number(rect.height) || 0,
    top: Number(rect.top) || 0,
    left: Number(rect.left) || 0
  };
}

function isHidden(element, win) {
  if (!element || typeof element.getAttribute !== "function") {
    return false;
  }
  // `hidden` is a boolean attribute (present as an empty string), so test presence, not value.
  if (element.getAttribute("hidden") !== null) {
    return true;
  }
  if (attributeValue(element, "aria-hidden") === "true") {
    return true;
  }
  if (attributeValue(element, "type") === "hidden") {
    return true;
  }
  if (win && typeof win.getComputedStyle === "function") {
    const style = win.getComputedStyle(element);
    if (style && (style.display === "none" || style.visibility === "hidden")) {
      return true;
    }
  }
  return false;
}

/// Hard exclusion: nav/header/footer/form controls, hidden or zero-size nodes, and anything inside
/// an excluded ancestor (a `.products` grid nested in a checkout `<form>` is still off-limits).
function isExcluded(element, win) {
  let node = element;
  while (node) {
    if (EXCLUDED_TAGS.indexOf(tagOf(node)) !== -1) {
      return true;
    }
    node = node.parentElement;
  }
  return isHidden(element, win);
}

function fitsKind(kind, rect) {
  if (kind.minWidth && rect.width < kind.minWidth) {
    return false;
  }
  if (kind.maxWidth && rect.width > kind.maxWidth) {
    return false;
  }
  if (kind.minHeight && rect.height < kind.minHeight) {
    return false;
  }
  if (kind.maxTop && rect.top >= kind.maxTop) {
    return false;
  }
  return true;
}

const STABLE_CLASS = /^[a-z][a-z0-9_-]{1,40}$/;
const HASH_CLASS = /-[a-f0-9]{6,}$/;

/// The first semantic, human-meaningful class on the element, skipping CSS-module hashes and
/// utility soup so a recommendation never leans on an auto-generated name.
function stableClassOf(element) {
  const cls = attributeValue(element, "class");
  if (!cls) {
    return null;
  }
  const names = cls.split(/\s+/);
  for (const name of names) {
    if (STABLE_CLASS.test(name) && !HASH_CLASS.test(name)) {
      return name;
    }
  }
  return null;
}

/// A stable selector for a recommended slot: identifying attribute first, then a semantic class,
/// so a bare tag is never the only handle when a readable class exists.
function slotSelector(element) {
  const base = describeTarget(element);
  if (base && base.indexOf("[") === -1 && base.indexOf(">") === -1) {
    const cls = stableClassOf(element);
    if (cls) {
      return tagOf(element) + "." + cls;
    }
  }
  return base;
}

/// Scans visible DOM candidates and returns up to `limit` (default 5) ranked slot recommendations:
/// [{ selector, insert_position, recommended_format, label, width, height, above_fold, score }].
/// Never returns checkout/payment elements, hidden elements, nav/header/footer, or forms.
export function scanRecommendedSlots(doc, win, limit) {
  const w = win || {};
  const d = doc || {};
  const loc = w.location || {};
  const path = typeof loc.pathname === "string" ? loc.pathname : "";
  if (isPaymentStep(path) || typeof d.querySelectorAll !== "function") {
    return [];
  }
  const max = typeof limit === "number" && limit > 0 ? Math.floor(limit) : DEFAULT_SLOT_LIMIT;
  const seen = [];
  const candidates = [];
  for (const kind of SLOT_KINDS) {
    const nodes = d.querySelectorAll(kind.query);
    if (!nodes || typeof nodes.length !== "number") {
      continue;
    }
    for (let i = 0; i < nodes.length; i += 1) {
      const node = nodes[i];
      if (!node || seen.indexOf(node) !== -1 || isExcluded(node, w)) {
        continue;
      }
      const rect = rectOf(node);
      if (rect.width <= 0 || rect.height <= 0 || !fitsKind(kind, rect)) {
        continue;
      }
      seen.push(node);
      const aboveFold = rect.top < FOLD_TOP;
      candidates.push({
        node,
        kind,
        rect,
        aboveFold,
        score: kind.base + (aboveFold ? ABOVE_FOLD_BONUS : 0)
      });
    }
  }
  candidates.sort(
    (a, b) => b.score - a.score || a.rect.top - b.rect.top || b.rect.width - a.rect.width
  );
  return candidates.slice(0, max).map((candidate) => ({
    selector: slotSelector(candidate.node),
    insert_position: candidate.kind.insert,
    recommended_format: candidate.kind.format,
    label: candidate.kind.label,
    width: Math.round(candidate.rect.width),
    height: Math.round(candidate.rect.height),
    above_fold: candidate.aboveFold,
    score: candidate.score
  }));
}

const ASPECT_BY_FORMAT = {
  hero_carousel: "21 / 9",
  strip: "8 / 1",
  skyscraper: "1 / 2",
  in_grid_sponsored: "1 / 1"
};

/// Infers the coarse page type (`home`, `category`, `product`, `cart`, `other`) from safe signals.
export function detectPageType(doc, win) {
  const body = doc && doc.body;
  const declared = body && body.getAttribute ? body.getAttribute("data-sc-page-type") : null;
  if (declared && typeof declared === "string") {
    return declared.trim().toLowerCase();
  }
  const path =
    win && win.location && typeof win.location.pathname === "string"
      ? win.location.pathname.toLowerCase()
      : "/";
  if (path === "/" || path === "/index.html" || path === "/index.php") {
    return "home";
  }
  if (/\/(cart|kosik|basket|bag)\b/.test(path)) {
    return "cart";
  }
  if (/\/(product|produkt|p|item|zbozi)\b/.test(path)) {
    return "product";
  }
  if (/\/(category|kategorie|collections|collection|c|shop)\b/.test(path)) {
    return "category";
  }
  return "other";
}

function copyText(win, text, button, doneLabel) {
  const nav = win && win.navigator;
  if (nav && nav.clipboard && typeof nav.clipboard.writeText === "function") {
    try {
      Promise.resolve(nav.clipboard.writeText(text)).then(
        () => {
          button.textContent = doneLabel;
        },
        () => {
          button.textContent = "Select output to copy";
        }
      );
      return;
    } catch (error) {
      // Fall through to manual copy message.
    }
  }
  button.textContent = "Select output to copy";
}

/// Activates the interactive Smart Auto-Page Recognizer overlay.
/// Returns a `stop()` that removes every badge, preview, bar and listener it added.
export function activate(win, doc) {
  if (!win || !doc || !isPickerRequested(win)) {
    return { active: false, stop() {} };
  }

  const host = doc.body || doc.documentElement;
  const slots = scanRecommendedSlots(doc, win, DEFAULT_SLOT_LIMIT);
  const platform = detectPlatform(doc, win);
  const pageType = detectPageType(doc, win);
  let position = "beforebegin";
  let selected = null;
  let hovered = null;
  let previewNode = null;
  const badges = [];

  const bar = el(doc, "div", {
    class: "sc-picker-bar",
    role: "status",
    style: {
      position: "fixed",
      "z-index": "2147483647",
      left: "12px",
      bottom: "12px",
      background: "#0f172a",
      color: "#f8fafc",
      padding: "10px 12px",
      "border-radius": "8px",
      "font-family": "system-ui, sans-serif",
      "font-size": "13px",
      "max-width": "min(640px, calc(100vw - 24px))",
      "box-shadow": "0 8px 24px rgba(0,0,0,0.35)"
    }
  });

  const title = el(doc, "div", {
    class: "sc-picker-summary",
    text:
      platform +
      " · " +
      pageType +
      " · " +
      slots.length +
      " suggested slot(s) · click badge or any element · Esc exits"
  });
  const posRow = el(doc, "div", {
    class: "sc-picker-positions",
    style: { display: "flex", gap: "6px", "margin-top": "6px", "flex-wrap": "wrap" }
  });
  const output = el(doc, "code", {
    class: "sc-picker-output",
    style: {
      display: "block",
      "margin-top": "6px",
      background: "#1e293b",
      padding: "6px 8px",
      "border-radius": "4px",
      "word-break": "break-all"
    },
    text: slots.length > 0 ? "Click a numbered badge or any element on the page." : "Click any element on the page."
  });
  const actionRow = el(doc, "div", {
    class: "sc-picker-actions",
    style: { display: "flex", gap: "6px", "margin-top": "6px", "flex-wrap": "wrap" }
  });
  const copyJsonBtn = el(doc, "button", {
    type: "button",
    class: "sc-picker-copy-json",
    text: "Copy Selector JSON"
  });
  const copyHtmlBtn = el(doc, "button", {
    type: "button",
    class: "sc-picker-copy-html",
    text: "Copy HTML"
  });
  actionRow.appendChild(copyJsonBtn);
  actionRow.appendChild(copyHtmlBtn);

  function clearPreview() {
    if (previewNode && previewNode.parentNode) {
      previewNode.parentNode.removeChild(previewNode);
    }
    previewNode = null;
  }

  function renderPreview(target, format, label) {
    clearPreview();
    if (!target) {
      return;
    }
    const aspect = ASPECT_BY_FORMAT[format] || "21 / 9";
    previewNode = el(doc, "div", {
      class: "sc-picker-preview",
      style: {
        width: "100%",
        "aspect-ratio": aspect,
        border: "2px dashed #38bdf8",
        background: "rgba(56,189,248,0.14)",
        color: "#0f172a",
        display: "flex",
        "align-items": "center",
        "justify-content": "center",
        "font-weight": "600",
        "box-sizing": "border-box"
      },
      text: "Preview: " + (label || format || "Banner") + " (" + aspect + " · " + position + ")"
    });
    if (typeof target.insertAdjacentElement === "function") {
      target.insertAdjacentElement(position, previewNode);
    } else if (typeof target.appendChild === "function") {
      target.appendChild(previewNode);
    }
  }

  function selectSlot(selector, format, label, target) {
    if (!selector) {
      output.textContent = "no usable selector for this element";
      return;
    }
    selected = {
      selector,
      insert_position: position,
      format: format || "hero_carousel",
      label: label || "Banner",
      target
    };
    output.textContent = JSON.stringify({
      selector: selected.selector,
      insert_position: selected.insert_position
    });
    copyJsonBtn.textContent = "Copy Selector JSON";
    copyHtmlBtn.textContent = "Copy HTML";
    renderPreview(target, selected.format, selected.label);
  }

  for (const pos of INSERT_POSITIONS) {
    const btn = el(doc, "button", {
      type: "button",
      class: "sc-picker-pos",
      "data-sc-pos": pos,
      text: pos
    });
    btn.addEventListener("click", () => {
      position = pos;
      if (selected) {
        selectSlot(selected.selector, selected.format, selected.label, selected.target);
      }
    });
    posRow.appendChild(btn);
  }

  copyJsonBtn.addEventListener("click", () => {
    if (!selected) {
      return;
    }
    const json = JSON.stringify({
      selector: selected.selector,
      insert_position: selected.insert_position
    });
    copyText(win, json, copyJsonBtn, "Copied JSON");
  });

  copyHtmlBtn.addEventListener("click", () => {
    if (!selected) {
      return;
    }
    const aspect = ASPECT_BY_FORMAT[selected.format] || "21 / 9";
    const snippet =
      '<div data-sc-preset="' +
      selected.format +
      '" style="aspect-ratio:' +
      aspect +
      ';width:100%"></div>';
    copyText(win, snippet, copyHtmlBtn, "Copied HTML");
  });

  bar.appendChild(title);
  bar.appendChild(posRow);
  bar.appendChild(output);
  bar.appendChild(actionRow);

  // Position one numbered pill badge over each recommended slot on the page.
  slots.forEach((slot, index) => {
    const target = doc.querySelector ? doc.querySelector(slot.selector) : null;
    const rect =
      target && typeof target.getBoundingClientRect === "function"
        ? target.getBoundingClientRect()
        : null;
    const scrollX = (win && win.scrollX) || 0;
    const scrollY = (win && win.scrollY) || 0;
    const badge = el(doc, "button", {
      type: "button",
      class: "sc-picker-badge",
      "data-sc-slot-index": String(index + 1),
      style: {
        position: "absolute",
        "z-index": "2147483646",
        left: Math.max(4, Math.round(((rect && rect.left) || 8) + scrollX)) + "px",
        top: Math.max(4, Math.round(((rect && rect.top) || 8 + index * 32) + scrollY)) + "px",
        background: "#0284c7",
        color: "#fff",
        border: "0",
        "border-radius": "999px",
        padding: "4px 10px",
        "font-size": "12px",
        cursor: "pointer"
      },
      text:
        "#" +
        (index + 1) +
        " " +
        slot.label +
        " · " +
        slot.width +
        "×" +
        slot.height +
        (slot.above_fold ? " · Above fold" : "")
    });
    badge.addEventListener("click", (event) => {
      if (event && event.preventDefault) {
        event.preventDefault();
      }
      if (event && event.stopPropagation) {
        event.stopPropagation();
      }
      position = insertPositionFor(slot.insert_position);
      selectSlot(slot.selector, slot.recommended_format, slot.label, target);
    });
    badges.push(badge);
    if (host && host.appendChild) {
      host.appendChild(badge);
    }
  });

  function isOverlayNode(target) {
    if (!target) {
      return true;
    }
    if (target === bar || target === previewNode) {
      return true;
    }
    if (bar.contains && bar.contains(target)) {
      return true;
    }
    return badges.indexOf(target) !== -1;
  }

  const onOver = (event) => {
    const target = event && event.target;
    if (isOverlayNode(target)) {
      return;
    }
    if (target.style && typeof target.style.setProperty === "function") {
      if (hovered && hovered !== target && hovered.style && hovered.style.removeProperty) {
        hovered.style.removeProperty("outline");
      }
      hovered = target;
      target.style.setProperty("outline", "3px solid #0af");
    }
  };

  const onClick = (event) => {
    const target = event && event.target;
    if (isOverlayNode(target)) {
      return;
    }
    if (event.preventDefault) {
      event.preventDefault();
    }
    if (event.stopPropagation) {
      event.stopPropagation();
    }
    selectSlot(describeTarget(target), "hero_carousel", "Custom slot", target);
  };

  const onKey = (event) => {
    if (event && event.key === "Escape") {
      stop();
    }
  };

  doc.addEventListener("mouseover", onOver, true);
  doc.addEventListener("click", onClick, true);
  doc.addEventListener("keydown", onKey, true);
  if (host && host.appendChild) {
    host.appendChild(bar);
  }

  function stop() {
    doc.removeEventListener("mouseover", onOver, true);
    doc.removeEventListener("click", onClick, true);
    doc.removeEventListener("keydown", onKey, true);
    clearPreview();
    if (hovered && hovered.style && hovered.style.removeProperty) {
      hovered.style.removeProperty("outline");
    }
    for (const badge of badges) {
      if (badge.parentNode) {
        badge.parentNode.removeChild(badge);
      }
    }
    if (bar.parentNode) {
      bar.parentNode.removeChild(bar);
    }
  }

  return {
    active: true,
    platform,
    pageType,
    slots: () => slots.slice(),
    mode: () => position,
    setMode: (value) => {
      position = insertPositionFor(value);
      if (selected) {
        selectSlot(selected.selector, selected.format, selected.label, selected.target);
      }
    },
    stop
  };
}
