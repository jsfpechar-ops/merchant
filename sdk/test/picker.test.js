// The merchant-only visual anchor picker: it activates only under the explicit preview flag, turns a
// click into a safe CSS selector, and never leaks into the shopper bundle.
//
// v2 (brief 10c) adds the Smart Auto-Page Recognizer: detectPlatform() names the CMS and
// scanRecommendedSlots() ranks banner slots. These tests run against a lightweight fake DOM (no
// browser), so every geometric/DOM read in the picker is guarded and exercised here.

import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import {
  INSERT_POSITIONS,
  PICKER_HASH_FLAG,
  PICKER_QUERY_FLAG,
  activate,
  describeTarget,
  detectPageType,
  detectPlatform,
  insertPositionFor,
  isPickerRequested,
  scanRecommendedSlots
} from "../src/picker.js";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");

// --- Lightweight fake DOM -------------------------------------------------------
// Supports exactly what the picker reads: tagName, attributes, class, parentElement chains,
// getBoundingClientRect, and querySelector/querySelectorAll over a small selector subset
// (tag, .class, tag.class, #id, [attr="v"], [attr*="v"], comma lists).

function makeElement(tag, attrs = {}, rect = null) {
  const node = {
    tagName: String(tag).toUpperCase(),
    attributes: {},
    children: [],
    parentElement: null,
    parentNode: null,
    className: "",
    textContent: "",
    listeners: {},
    style: {
      values: {},
      setProperty(name, value) {
        node.style.values[name] = value;
      },
      removeProperty(name) {
        delete node.style.values[name];
      }
    },
    setAttribute(name, value) {
      node.attributes[name] = String(value);
      if (name === "class") {
        node.className = String(value);
      }
    },
    getAttribute(name) {
      return Object.prototype.hasOwnProperty.call(node.attributes, name)
        ? node.attributes[name]
        : null;
    },
    appendChild(child) {
      child.parentElement = node;
      child.parentNode = node;
      node.children.push(child);
      return child;
    },
    removeChild(child) {
      node.children = node.children.filter((item) => item !== child);
      child.parentElement = null;
      child.parentNode = null;
      return child;
    },
    contains(other) {
      return node.children.indexOf(other) !== -1;
    },
    addEventListener(type, fn) {
      (node.listeners[type] = node.listeners[type] || []).push(fn);
    },
    removeEventListener(type, fn) {
      node.listeners[type] = (node.listeners[type] || []).filter((item) => item !== fn);
    },
    dispatch(type, event) {
      (node.listeners[type] || []).slice().forEach((fn) => fn(event));
    },
    getBoundingClientRect() {
      return rect || { width: 0, height: 0, top: 0, left: 0 };
    }
  };
  for (const [name, value] of Object.entries(attrs)) {
    node.setAttribute(name, value);
  }
  return node;
}

function classList(node) {
  return (node.getAttribute("class") || "").split(/\s+/).filter(Boolean);
}

function matchesSimple(node, selector) {
  let m = selector.match(/^\[([a-zA-Z-]+)\*="([^"]*)"\]$/);
  if (m) {
    const value = node.getAttribute(m[1]);
    return typeof value === "string" && value.indexOf(m[2]) !== -1;
  }
  m = selector.match(/^\[([a-zA-Z-]+)="([^"]*)"\]$/);
  if (m) {
    return node.getAttribute(m[1]) === m[2];
  }
  m = selector.match(/^#([a-zA-Z0-9_-]+)$/);
  if (m) {
    return node.getAttribute("id") === m[1];
  }
  m = selector.match(/^([a-zA-Z][a-zA-Z0-9-]*)\.([a-zA-Z0-9_-]+)$/);
  if (m) {
    return (
      node.tagName.toLowerCase() === m[1].toLowerCase() && classList(node).indexOf(m[2]) !== -1
    );
  }
  m = selector.match(/^\.([a-zA-Z0-9_-]+)$/);
  if (m) {
    return classList(node).indexOf(m[1]) !== -1;
  }
  m = selector.match(/^([a-zA-Z][a-zA-Z0-9-]*)$/);
  if (m) {
    return node.tagName.toLowerCase() === m[1].toLowerCase();
  }
  return false;
}

function matchesSelector(node, selectorList) {
  return selectorList.split(",").some((part) => matchesSimple(node, part.trim()));
}

function walk(node, visit) {
  visit(node);
  for (const child of node.children) {
    if (child && typeof child.tagName === "string") {
      walk(child, visit);
    }
  }
}

function makeDoc(body) {
  const doc = {
    body,
    documentElement: makeElement("html"),
    listeners: {},
    createElement: (tag) => makeElement(tag),
    createTextNode: (text) => ({ nodeType: 3, textContent: String(text), children: [] }),
    addEventListener(type, fn) {
      (doc.listeners[type] = doc.listeners[type] || []).push(fn);
    },
    removeEventListener(type, fn) {
      doc.listeners[type] = (doc.listeners[type] || []).filter((item) => item !== fn);
    },
    dispatch(type, event) {
      (doc.listeners[type] || []).slice().forEach((fn) => fn(event));
    },
    querySelectorAll(selector) {
      const out = [];
      walk(body, (node) => {
        if (matchesSelector(node, selector)) {
          out.push(node);
        }
      });
      return out;
    },
    querySelector(selector) {
      let found = null;
      walk(body, (node) => {
        if (!found && matchesSelector(node, selector)) {
          found = node;
        }
      });
      return found;
    }
  };
  return doc;
}

function makeWin({ pathname = "/", search = "", hash = "", ...rest } = {}) {
  return { location: { pathname, search, hash }, ...rest };
}

function rect(width, height, top, left = 0) {
  return { width, height, top, left };
}

// --- Activation flag ------------------------------------------------------------

test("the picker only activates for an explicit merchant preview", () => {
  assert.equal(isPickerRequested(makeWin()), false);
  assert.equal(isPickerRequested(makeWin({ search: "?utm_source=x" })), false);
  assert.equal(isPickerRequested(makeWin({ search: "?sc_picker=1" })), true);
  assert.equal(isPickerRequested(makeWin({ hash: PICKER_HASH_FLAG })), true);
  assert.equal(isPickerRequested(makeWin({ hash: "#sc-picker=0" })), false);
  assert.equal(isPickerRequested(undefined), false);
  assert.equal(PICKER_QUERY_FLAG, "sc_picker=1");

  const doc = makeDoc(makeElement("body"));
  const inactive = activate(makeWin(), doc);
  assert.equal(inactive.active, false);
  assert.equal(doc.body.children.length, 0, "no overlay without the flag");
});

// --- Platform detection (Mandatory Test Matrix row 1) ---------------------------

test("detectPlatform identifies all six storefront platforms", () => {
  const emptyDoc = () => makeDoc(makeElement("body"));

  assert.equal(detectPlatform(emptyDoc(), makeWin({ shoptet: {} })), "shoptet");
  assert.equal(detectPlatform(emptyDoc(), makeWin({ Shopify: {} })), "shopify");
  assert.equal(detectPlatform(emptyDoc(), makeWin({ prestashop: {} })), "prestashop");

  const wooBody = makeElement("body", { class: "woocommerce page-template" });
  assert.equal(detectPlatform(makeDoc(wooBody), makeWin()), "woocommerce");

  const shoptetCdn = makeElement("body");
  shoptetCdn.appendChild(makeElement("script", { src: "https://cdn.myshoptet.com/x.js" }));
  assert.equal(detectPlatform(makeDoc(shoptetCdn), makeWin()), "shoptet");

  const wpBody = makeElement("body");
  wpBody.appendChild(makeElement("link", { href: "https://shop.example/wp-content/theme/a.css" }));
  assert.equal(detectPlatform(makeDoc(wpBody), makeWin()), "wordpress");

  assert.equal(detectPlatform(emptyDoc(), makeWin()), "web_embed");
  assert.equal(detectPlatform(undefined, undefined), "web_embed");
});

test("detectPlatform lets the WooCommerce body class win over generic wp-content", () => {
  const body = makeElement("body", { class: "woocommerce" });
  body.appendChild(makeElement("link", { href: "https://shop.example/wp-content/a.css" }));
  assert.equal(detectPlatform(makeDoc(body), makeWin()), "woocommerce");
});

// --- Slot ranking (Mandatory Test Matrix row 2) ---------------------------------

function rankingFixture() {
  const body = makeElement("body");
  body.appendChild(makeElement("header", {}, rect(1200, 80, 0)));
  body.appendChild(makeElement("nav", {}, rect(1200, 50, 80)));
  body.appendChild(makeElement("main", {}, rect(1200, 400, 120)));
  body.appendChild(makeElement("ul", { class: "products" }, rect(1200, 800, 600)));
  body.appendChild(makeElement("aside", {}, rect(300, 600, 200, 900)));
  return makeDoc(body);
}

test("scanRecommendedSlots ranks hero, grid and sidebar and excludes header/nav", () => {
  const slots = scanRecommendedSlots(rankingFixture(), makeWin());
  const formats = slots.map((slot) => slot.recommended_format);

  assert.equal(slots.some((slot) => slot.selector === "header"), false, "header excluded");
  assert.equal(slots.some((slot) => slot.selector === "nav"), false, "nav excluded");

  assert.deepEqual(formats, ["hero_carousel", "in_grid_sponsored", "skyscraper"]);

  const [hero, grid, sidebar] = slots;
  assert.equal(hero.label, "Hero Carousel");
  assert.equal(hero.width, 1200);
  assert.equal(hero.height, 400);
  assert.equal(hero.above_fold, true);
  assert.equal(hero.insert_position, "afterbegin");
  assert.ok(hero.score > grid.score && grid.score > sidebar.score, "deterministic ranking");

  assert.equal(grid.recommended_format, "in_grid_sponsored");
  assert.equal(sidebar.recommended_format, "skyscraper");
  assert.equal(sidebar.width, 300);
  assert.equal(sidebar.height, 600);
});

test("scanRecommendedSlots honors the limit and returns the contract shape", () => {
  const slots = scanRecommendedSlots(rankingFixture(), makeWin(), 2);
  assert.equal(slots.length, 2);
  for (const slot of slots) {
    assert.deepEqual(
      Object.keys(slot).sort(),
      [
        "above_fold",
        "height",
        "insert_position",
        "label",
        "recommended_format",
        "score",
        "selector",
        "width"
      ]
    );
  }
  assert.equal(scanRecommendedSlots(rankingFixture(), makeWin()).length, 3);
});

// --- Hard exclusions ------------------------------------------------------------

test("scanRecommendedSlots excludes headers, forms, hidden and zero-size candidates", () => {
  const body = makeElement("body");
  // A header that matches the hero query via .homepage-banner must still be excluded.
  body.appendChild(makeElement("header", { class: "homepage-banner" }, rect(1200, 400, 100)));
  // A section inside a checkout <form> matches the strip query but is off-limits.
  const form = body.appendChild(makeElement("form", {}, rect(1200, 600, 100)));
  form.appendChild(makeElement("section", {}, rect(1200, 300, 120)));
  // A hidden main and a zero-size grid are excluded.
  body.appendChild(makeElement("main", { hidden: "" }, rect(1200, 400, 100)));
  body.appendChild(makeElement("ul", { class: "products" }, rect(0, 0, 0)));
  // One legitimate hero so the scan is not empty.
  body.appendChild(makeElement("main", { id: "content" }, rect(1200, 400, 100)));

  const slots = scanRecommendedSlots(makeDoc(body), makeWin());
  const selectors = slots.map((slot) => slot.selector);
  assert.equal(slots.length, 1, "only the legitimate hero survives");
  assert.equal(selectors[0].indexOf("header") === -1, true);
  assert.equal(slots[0].recommended_format, "hero_carousel");
});

test("scanRecommendedSlots excludes elements hidden via aria-hidden or computed style", () => {
  const body = makeElement("body");
  body.appendChild(makeElement("main", { "aria-hidden": "true" }, rect(1200, 400, 100)));
  const doc = makeDoc(body);
  assert.deepEqual(scanRecommendedSlots(doc, makeWin()), []);

  const body2 = makeElement("body");
  body2.appendChild(makeElement("main", {}, rect(1200, 400, 100)));
  const win = makeWin();
  win.getComputedStyle = () => ({ display: "none", visibility: "visible" });
  assert.deepEqual(scanRecommendedSlots(makeDoc(body2), win), []);
});

// --- Checkout exclusion (Mandatory Test Matrix row 3) ---------------------------

test("scanRecommendedSlots returns [] on checkout and payment steps", () => {
  const doc = rankingFixture();
  for (const pathname of ["/checkout", "/platba", "/payment", "/pokladna/krok-3", "/en/checkout/step-2"]) {
    assert.deepEqual(
      scanRecommendedSlots(doc, makeWin({ pathname })),
      [],
      pathname + " must yield no recommendations"
    );
  }
  assert.ok(scanRecommendedSlots(doc, makeWin({ pathname: "/" })).length > 0, "home still scans");
});

// --- Hostile / partial DOM guards ------------------------------------------------

test("scanRecommendedSlots degrades cleanly without a real DOM", () => {
  assert.deepEqual(scanRecommendedSlots(undefined, undefined), []);
  assert.deepEqual(scanRecommendedSlots({}, {}), []);
  assert.deepEqual(scanRecommendedSlots({ querySelectorAll: null }, makeWin()), []);
  const noRect = makeDoc(makeElement("body"));
  noRect.body.appendChild(makeElement("main"));
  noRect.body.children[0].getBoundingClientRect = undefined;
  assert.deepEqual(scanRecommendedSlots(noRect, makeWin()), [], "zero-size without rect");
});

// --- Selector stability (brief: no auto-generated class names) -------------------

test("recommended selectors prefer stable attributes and semantic classes", () => {
  const body = makeElement("body");
  const byId = body.appendChild(makeElement("main", { id: "content" }, rect(1200, 400, 100)));
  const doc = makeDoc(body);
  const slots = scanRecommendedSlots(doc, makeWin());
  assert.equal(slots[0].selector, '[id="content"]', "id wins over a bare tag");

  const body2 = makeElement("body");
  body2.appendChild(makeElement("ul", { class: "products" }, rect(1200, 800, 600)));
  const gridSlots = scanRecommendedSlots(makeDoc(body2), makeWin());
  assert.equal(gridSlots[0].selector, "ul.products", "a semantic class beats a bare tag");

  const body3 = makeElement("body");
  body3.appendChild(
    makeElement("ul", { class: "products sc-a8f92c x7" }, rect(1200, 800, 600))
  );
  const hashSlots = scanRecommendedSlots(makeDoc(body3), makeWin());
  assert.equal(
    hashSlots[0].selector.includes("sc-a8f92c"),
    false,
    "CSS-module hashes are never recommended"
  );
  assert.ok(byId);
});

test("describeTarget prefers stable attributes and never invents markup", () => {
  const byId = makeElement("div", { id: "main" });
  assert.equal(describeTarget(byId), '[id="main"]');

  const child = makeElement("span");
  const parent = makeElement("section", { "data-sc-preset": "shoptet.step.home.top" });
  parent.appendChild(child);
  assert.equal(describeTarget(child), '[data-sc-preset="shoptet.step.home.top"] > span');

  const bare = makeElement("article");
  assert.equal(describeTarget(bare), "article");
  assert.equal(describeTarget(null), null);

  const quoted = makeElement("div", { id: 'a"b' });
  assert.equal(describeTarget(quoted), '[id="a\\"b"]', "a quote is escaped, not dropped");
});

// --- Insert positions (aligned to entry.js INSERT_POSITIONS) ---------------------

test("insertPositionFor normalizes to the four DOM insert positions", () => {
  assert.deepEqual(INSERT_POSITIONS, ["beforebegin", "afterbegin", "beforeend", "afterend"]);
  for (const position of INSERT_POSITIONS) {
    assert.equal(insertPositionFor(position), position);
  }
  assert.equal(insertPositionFor("before"), "beforebegin");
  assert.equal(insertPositionFor("after"), "afterend");
  assert.equal(insertPositionFor("inside"), "beforeend");
  assert.equal(insertPositionFor("somewhere"), "beforeend");
});

// --- Overlay behavior ------------------------------------------------------------

test("a click prints a selector with the active insert position", () => {
  const doc = makeDoc(makeElement("body"));
  const instance = activate(makeWin({ search: "?sc_picker=1" }), doc);
  assert.equal(instance.active, true);
  assert.equal(doc.body.children.length, 1, "the status bar is mounted once");

  const bar = doc.body.children[0];
  const output = bar.children.filter((child) => child.tagName === "CODE")[0];
  assert.ok(output, "the status bar carries a printable output node");

  const target = makeElement("div", { "data-sc-placement": "home-bar" });
  doc.dispatch("click", { target, preventDefault() {}, stopPropagation() {} });
  assert.deepEqual(JSON.parse(output.textContent), {
    selector: '[data-sc-placement="home-bar"]',
    insert_position: "beforebegin"
  });

  instance.setMode("afterend");
  assert.deepEqual(JSON.parse(output.textContent), {
    selector: '[data-sc-placement="home-bar"]',
    insert_position: "afterend"
  });

  instance.stop();
  assert.equal(doc.body.children.length, 0, "stop() removes the bar");
});

test("the overlay surfaces the detected platform, page type, badges, live preview and copy actions", () => {
  const doc = rankingFixture();
  const copied = [];
  const win = makeWin({
    search: "?sc_picker=1",
    Shopify: {},
    navigator: {
      clipboard: {
        writeText: (text) => {
          copied.push(text);
          return Promise.resolve();
        }
      }
    }
  });
  const instance = activate(win, doc);
  assert.equal(instance.active, true);
  assert.equal(instance.platform, "shopify");
  assert.equal(instance.pageType, "home");
  assert.equal(instance.slots().length, 3, "the overlay exposes the ranked recommendations");
  assert.equal(instance.slots()[0].recommended_format, "hero_carousel");

  const badges = doc.body.children.filter(
    (child) => child.getAttribute && child.getAttribute("class") === "sc-picker-badge"
  );
  assert.equal(badges.length, 3, "one positioned pill badge per suggested slot");
  assert.equal(badges[0].getAttribute("data-sc-slot-index"), "1", "first badge is numbered #1");

  const bar = doc.body.children.filter(
    (child) => child.getAttribute && child.getAttribute("class") === "sc-picker-bar"
  )[0];
  assert.ok(bar, "the status bar is mounted");
  const summary = String(
    (bar.children[0].children && bar.children[0].children[0] && bar.children[0].children[0].textContent) ||
      bar.children[0].textContent
  );
  assert.ok(summary.includes("shopify"), "the detected platform is shown");
  assert.ok(summary.includes("home"), "the detected page type is shown");
  assert.ok(summary.includes("3"), "the recommendation count is shown");

  // Clicking a badge selects the slot, mounts a preview, and enables Copy JSON / Copy HTML.
  badges[0].listeners.click[0]({ preventDefault() {}, stopPropagation() {} });
  const actionRow = bar.children.filter(
    (child) => child.getAttribute && child.getAttribute("class") === "sc-picker-actions"
  )[0];
  actionRow.children[0].listeners.click[0]();
  actionRow.children[1].listeners.click[0]();
  assert.equal(copied.length, 2, "both Copy JSON and Copy HTML wrote to the clipboard");
  assert.ok(copied[0].includes('"selector"'));
  assert.ok(copied[1].includes('data-sc-preset="hero_carousel"'));

  instance.stop();
  assert.equal(
    doc.body.children.filter(
      (child) =>
        child.getAttribute &&
        (child.getAttribute("class") === "sc-picker-bar" ||
          child.getAttribute("class") === "sc-picker-badge")
    ).length,
    0,
    "stop() removes the bar and every badge"
  );
});

test("detectPageType infers common e-shop paths and declared attributes", () => {
  const emptyDoc = makeDoc(makeElement("body"));
  assert.equal(detectPageType(emptyDoc, makeWin({ pathname: "/" })), "home");
  assert.equal(detectPageType(emptyDoc, makeWin({ pathname: "/kategorie/boty" })), "category");
  assert.equal(detectPageType(emptyDoc, makeWin({ pathname: "/produkt/tenisky" })), "product");
  assert.equal(detectPageType(emptyDoc, makeWin({ pathname: "/kosik" })), "cart");
  const declared = makeDoc(makeElement("body", { "data-sc-page-type": "category" }));
  assert.equal(detectPageType(declared, makeWin({ pathname: "/" })), "category");
});

test("Escape exits and removes every listener", () => {
  const doc = makeDoc(makeElement("body"));
  const instance = activate(makeWin({ hash: PICKER_HASH_FLAG }), doc);
  doc.dispatch("keydown", { key: "Escape" });
  assert.equal(doc.body.children.length, 0);
  assert.equal((doc.listeners.click || []).length, 0, "click listener is removed");
  assert.equal((doc.listeners.keydown || []).length, 0);
  instance.stop();
});

// --- Source hygiene (Mandatory Test Matrix row 4 + review checklist) -------------

test("the picker module and template are readable and free of HTML-sink APIs", () => {
  const picker = readFileSync(join(ROOT, "src", "picker.js"), "utf8");
  for (const forbidden of ["innerHTML", "outerHTML", "insertAdjacentHTML", "eval(", "document.write"]) {
    assert.equal(picker.includes(forbidden), false, forbidden);
  }
  const template = readFileSync(join(ROOT, "gtm", "template.tpl"), "utf8");
  assert.ok(template.includes("___SANDBOXED_JS_FOR_WEB_TEMPLATE___"));
  assert.ok(template.includes("ad_storage"), "Consent Mode v2 is read before identifying anyone");
  assert.ok(template.includes("ad_user_data"));
  assert.equal(template.includes("innerHTML"), false);
});

test("detectPlatform and scanRecommendedSlots are exported from the picker module", () => {
  assert.equal(typeof detectPlatform, "function");
  assert.equal(typeof scanRecommendedSlots, "function");
  assert.equal(typeof activate, "function");
});
