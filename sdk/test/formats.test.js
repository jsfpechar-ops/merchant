// The five remaining formats. Every one is XSS-safe by construction (text nodes, safe hrefs), pays
// the visible "Sponsored" marker, and refuses the pages it must never appear on.

import test from "node:test";
import assert from "node:assert/strict";

import { renderSkyscraper } from "../src/renderers/skyscraper.js";
import { renderPdpSponsored } from "../src/renderers/pdp-sponsored.js";
import { renderThankYouOffer } from "../src/renderers/thank-you-offer.js";
import { renderCornerCard } from "../src/renderers/corner-card.js";
import { renderNativeTile } from "../src/renderers/native-tile.js";
import { formatAllowed, forbiddenPage } from "../src/renderers/format-rules.js";

const IMPRESSION_ID = "0193c1e0-0000-7000-8000-000000000003";

function node(tag) {
  return {
    tag,
    nodeType: 1,
    attributes: {},
    children: [],
    parentNode: null,
    textContent: "",
    listeners: {},
    setAttribute(name, value) {
      this.attributes[name] = String(value);
    },
    getAttribute(name) {
      return Object.prototype.hasOwnProperty.call(this.attributes, name)
        ? this.attributes[name]
        : null;
    },
    removeAttribute(name) {
      delete this.attributes[name];
    },
    appendChild(child) {
      child.parentNode = this;
      this.children.push(child);
      return child;
    },
    removeChild(child) {
      this.children = this.children.filter((item) => item !== child);
      child.parentNode = null;
      return child;
    },
    addEventListener(type, fn) {
      this.listeners[type] = this.listeners[type] || [];
      this.listeners[type].push(fn);
    },
    dispatch(type, event) {
      (this.listeners[type] || []).slice().forEach((fn) => fn(event));
    },
    get childNodes() {
      return this.children;
    }
  };
}

function fakeDoc() {
  return {
    createElement: (tag) => node(tag),
    createTextNode: (text) => ({ nodeType: 3, textContent: String(text), children: [] })
  };
}

function texts(root) {
  const out = [];
  const walk = (current) => {
    if (!current || typeof current !== "object") {
      return;
    }
    if (typeof current.textContent === "string" && current.textContent.length > 0) {
      out.push(current.textContent);
    }
    (current.children || []).forEach(walk);
  };
  walk(root);
  return out;
}

function collect(root, predicate) {
  const out = [];
  const walk = (current) => {
    if (!current || typeof current !== "object") {
      return;
    }
    if (predicate(current)) {
      out.push(current);
    }
    (current.children || []).forEach(walk);
  };
  walk(root);
  return out;
}

function creative(overrides) {
  return Object.assign(
    {
      id: 40,
      hash: "ab12cd34",
      img: { d: "https://cdn.example/d.webp", m: "https://cdn.example/m.webp" },
      href: "/kategorie/x/",
      alt: "Sponsored offer",
      title: "Winter deal"
    },
    overrides || {}
  );
}

function base(overrides) {
  return Object.assign(
    {
      doc: fakeDoc(),
      win: { innerWidth: 1440 },
      origin: "https://shop.example.cz",
      impressionId: IMPRESSION_ID,
      creative: creative(),
      sponsor: { advertiser: "Acme", paid_by: "Acme" }
    },
    overrides || {}
  );
}

test("skyscraper renders on desktop and refuses a narrow viewport", () => {
  const desktop = renderSkyscraper(base());
  assert.ok(desktop && desktop.element);
  assert.equal(desktop.element.tag, "a");
  assert.equal(desktop.element.getAttribute("data-sc-format"), "skyscraper");
  assert.equal(desktop.element.getAttribute("tabindex"), "0");
  assert.equal(desktop.element.getAttribute("rel"), "sponsored noopener");
  assert.ok(texts(desktop.element).includes("Sponsored"));

  assert.equal(formatAllowed("skyscraper", "home", 390), false);
  assert.equal(formatAllowed("skyscraper", "home", 1440), true);
});

test("skyscraper never links a javascript: target and keeps an aspect box", () => {
  const rendered = renderSkyscraper(
    base({ creative: creative({ href: "javascript:alert(1)" }) })
  );
  assert.equal(rendered.element.tag, "div");
  assert.equal(rendered.element.getAttribute("href"), null);
  assert.match(rendered.element.getAttribute("style"), /aspect-ratio:300 \/ 600/);
});

test("pdp_sponsored renders the stock-filtered items with a sponsored label", () => {
  const rendered = renderPdpSponsored(
    base({
      selection: {
        items: [
          { product_id: "sku-1", title: "Shoe", href: "/p/shoe", price_formatted: "1 290 Kč" },
          { product_id: "sku-2", title: "Sock", href: "/p/sock", price_formatted: "190 Kč" }
        ]
      }
    })
  );
  assert.ok(rendered && rendered.element);
  assert.equal(rendered.element.getAttribute("data-sc-format"), "pdp_sponsored");
  const all = texts(rendered.element);
  assert.ok(all.includes("Sponsored"));
  assert.ok(all.includes("Shoe"));
  assert.ok(all.includes("1 290 Kč"));
  const links = collect(rendered.element, (item) => item.tag === "a");
  assert.ok(links.length >= 2);
  links.forEach((link) => assert.equal(link.getAttribute("rel"), "sponsored noopener"));
});

test("pdp_sponsored renders nothing without in-stock items", () => {
  assert.equal(renderPdpSponsored(base({ selection: { items: [] } })), null);
});

test("thank_you_offer is non-blocking and marks itself sponsored", () => {
  const rendered = renderThankYouOffer(base());
  assert.ok(rendered && rendered.element);
  assert.equal(rendered.element.getAttribute("role"), "complementary");
  assert.equal(rendered.element.getAttribute("data-sc-format"), "thank_you_offer");
  assert.ok(texts(rendered.element).includes("Sponsored"));
  assert.equal(formatAllowed("thank_you_offer", "thank_you", 390), true);
  assert.equal(formatAllowed("thank_you_offer", "home", 390), false);
});

test("corner_card dismisses itself and reports the event", () => {
  let dismissed = 0;
  const rendered = renderCornerCard(base({ onDismiss: () => (dismissed += 1) }));
  const host = node("div");
  host.appendChild(rendered.element);
  assert.equal(host.children.length, 1);

  const close = collect(rendered.element, (item) => item.tag === "button")[0];
  assert.ok(close, "the card has a real dismiss button");
  assert.equal(close.getAttribute("aria-label"), "Dismiss this offer");
  close.dispatch("click", { preventDefault() {}, stopPropagation() {} });

  assert.equal(dismissed, 1);
  assert.equal(host.children.length, 0, "the card is removed from the page");

  assert.equal(renderCornerCard(base({ suppressed: true })), null);
});

test("corner_card is never allowed on checkout or payment", () => {
  assert.equal(forbiddenPage("checkout"), true);
  assert.equal(forbiddenPage("payment"), true);
  assert.equal(formatAllowed("corner_card", "checkout", 1440), false);
  assert.equal(formatAllowed("corner_card", "payment", 1440), false);
  assert.equal(formatAllowed("corner_card", "home", 1440), true);
});

test("native_tile uses neutral classes and pays the sponsored marker", () => {
  const rendered = renderNativeTile(base({ sponsorId: 500 }));
  assert.ok(rendered && rendered.element);
  assert.equal(rendered.element.getAttribute("data-sc-format"), "native_tile");
  assert.match(rendered.element.getAttribute("class"), /sc-card/);
  const all = texts(rendered.element);
  assert.ok(all.includes("Sponsored"));
  assert.ok(all.some((value) => value.indexOf("Advertiser: Acme") === 0));
  assert.equal(formatAllowed("native_tile", "content", 1440), true);
  assert.equal(formatAllowed("native_tile", "home", 1440), false);
});

test("every renderer escapes a script tag in merchant and sponsor strings", () => {
  const evil = "<script>alert(1)</script>";
  const rendered = [
    renderSkyscraper(base({ creative: creative({ title: evil, alt: evil }) })),
    renderThankYouOffer(base({ creative: creative({ title: evil }) })),
    renderCornerCard(base({ creative: creative({ title: evil }) })),
    renderNativeTile(base({ creative: creative({ title: evil, teaser: evil }), sponsorId: 500 })),
    renderPdpSponsored(
      base({ selection: { items: [{ title: evil, href: "javascript:alert(1)" }] } })
    )
  ];

  for (const item of rendered) {
    assert.ok(item && item.element);
    assert.equal(
      collect(item.element, (candidate) => candidate.tag === "script").length,
      0,
      "no markup element is ever created from a merchant string"
    );
    const asText = collect(
      item.element,
      (candidate) => candidate.nodeType === 3 && String(candidate.textContent).indexOf("<script>") !== -1
    );
    const asAttribute = collect(
      item.element,
      (candidate) =>
        candidate.nodeType === 1 &&
        Object.keys(candidate.attributes || {}).some((name) =>
          String(candidate.attributes[name]).indexOf("<script>") !== -1
        )
    );
    assert.ok(
      asText.length + asAttribute.length > 0,
      "the malicious string survives as an inert text node or attribute value"
    );
  }

  const anchors = collect(rendered[4].element, (item) => item.tag === "a");
  anchors.forEach((link) => {
    assert.equal(
      /^javascript:/i.test(link.getAttribute("href") || ""),
      false,
      "a javascript: href renders as a plain div, not a link"
    );
  });
});
