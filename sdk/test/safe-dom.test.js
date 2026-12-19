import test from "node:test";
import assert from "node:assert/strict";

import {
  el,
  isPaymentStep,
  isSafeHref,
  isSafeImageUrl,
  setStyle
} from "../src/renderers/safe-dom.js";

test("safe hrefs accept https and site-relative paths only", () => {
  assert.equal(isSafeHref("https://shop.cz/p"), true);
  assert.equal(isSafeHref("/p/1"), true);
  assert.equal(isSafeHref("javascript:alert(1)"), false);
  assert.equal(isSafeHref("http://evil.com"), false);
  assert.equal(isSafeHref("//evil.com"), false);
  assert.equal(isSafeHref("data:text/html,x"), false);
  assert.equal(isSafeHref(""), false);
  assert.equal(isSafeHref(null), false);
});

test("safe image urls reject data URIs and svg payloads", () => {
  assert.equal(isSafeImageUrl("https://cdn.example/a.webp"), true);
  assert.equal(isSafeImageUrl("/img/a.webp"), true);
  assert.equal(isSafeImageUrl("data:image/svg+xml,<svg/>"), false);
  assert.equal(isSafeImageUrl("http://cdn.example/a.png"), false);
  assert.equal(isSafeImageUrl(""), false);
});

test("payment steps are detected by page type and path", () => {
  assert.equal(isPaymentStep("/checkout/payment", "other"), true);
  assert.equal(isPaymentStep("/platba", "other"), true);
  assert.equal(isPaymentStep("/pokladna/krok-3", "other"), true);
  assert.equal(isPaymentStep("/anything", "payment"), true);
  assert.equal(isPaymentStep("/kategorie/psi", "category"), false);
});

test("el sets attributes and text nodes without HTML parsing", () => {
  const created = [];
  const doc = {
    createElement(tag) {
      const node = {
        tag,
        attributes: {},
        children: [],
        textContent: "",
        setAttribute(name, value) {
          this.attributes[name] = value;
        },
        appendChild(child) {
          this.children.push(child);
        }
      };
      created.push(node);
      return node;
    },
    createTextNode(text) {
      return { nodeType: 3, textContent: text };
    }
  };

  const payload = "<img src=x onerror=alert(1)>";
  const node = el(doc, "p", { class: "sc-title", text: payload }, null);
  assert.equal(node.tag, "p");
  assert.equal(node.attributes.class, "sc-title");
  assert.equal(node.children[0].textContent, payload);
  assert.equal(JSON.stringify(node.attributes).includes("<img"), false);
});

test("setStyle joins declarations and skips empty values", () => {
  const node = {
    attributes: {},
    setAttribute(name, value) {
      this.attributes[name] = value;
    }
  };
  setStyle(node, { position: "absolute", left: "-9999px", empty: "", nil: null });
  assert.equal(node.attributes.style, "position:absolute;left:-9999px");
});

test("pci payment guards stay strictly additive", () => {
  // Every pattern 02c shipped must still block, so no checkout sees a placement.
  for (const path of ["/checkout", "/checkout/step-2", "/payment", "/platba", "/pokladna/krok-3"]) {
    assert.equal(isPaymentStep(path, "other"), true, path);
  }
  assert.equal(isPaymentStep("/anything", "payment"), true);
  assert.equal(isPaymentStep("/", "home"), false);
  assert.equal(isPaymentStep("/kategorie/psi", "category"), false);
  // The basket page stays ad-eligible: `basket_sponsored` renders there by design.
  assert.equal(isPaymentStep("/kosik", "cart"), false);
});
