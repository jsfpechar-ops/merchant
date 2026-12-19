import test from "node:test";
import assert from "node:assert/strict";

import { renderHeroCarousel } from "../src/renderers/hero-carousel.js";
import { renderSponsoredTile } from "../src/renderers/sponsored-tile.js";
import { renderStrip } from "../src/renderers/strip.js";
import { renderHoneypot } from "../src/renderers/honeypot.js";
import { renderCornerCard } from "../src/renderers/corner-card.js";
import { pickResponsiveImage } from "../src/renderers/safe-dom.js";
import { PLACEMENT_SHADOW_CSS } from "../src/renderers/placement-element.js";

const IMPRESSION_ID = "0193c1e0-0000-7000-8000-000000000002";

function fakeDoc() {
  return {
    createElement(tag) {
      return {
        tag,
        attributes: {},
        children: [],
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
          this.children.push(child);
          return child;
        },
        removeChild(child) {
          this.children = this.children.filter((item) => item !== child);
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
        },
        get firstChild() {
          return this.children[0];
        }
      };
    },
    createTextNode(text) {
      return { nodeType: 3, textContent: String(text) };
    }
  };
}

function texts(node, out) {
  const collected = out || [];
  if (node && node.nodeType === 3) {
    collected.push(node.textContent);
    return collected;
  }
  if (node && typeof node.textContent === "string" && node.textContent.length > 0) {
    collected.push(node.textContent);
  }
  (node && node.children ? node.children : []).forEach((child) => texts(child, collected));
  return collected;
}

function find(node, predicate) {
  if (!node) {
    return null;
  }
  if (predicate(node)) {
    return node;
  }
  for (const child of node.children || []) {
    const hit = find(child, predicate);
    if (hit) {
      return hit;
    }
  }
  return null;
}

function every(node, predicate) {
  if (!predicate(node)) {
    return false;
  }
  return (node.children || []).every((child) => every(child, predicate));
}

function creative(overrides) {
  return Object.assign(
    {
      id: 40,
      p: 0.62,
      hash: "ab12cd34",
      img: { d: "https://cdn.example/d.webp", m: "https://cdn.example/m.webp" },
      href: "/kategorie/x/",
      alt: "Spring hero"
    },
    overrides || {}
  );
}

test("XSS payloads in a title stay text and never become markup", () => {
  const doc = fakeDoc();
  const payload = '<img src=x onerror=alert(1)>';
  const tile = renderSponsoredTile({
    doc,
    product: { title: payload, alt: "Krmivo", price_formatted: "199 Kč", href: "/p/1", in_stock: true },
    impressionId: IMPRESSION_ID
  });
  assert.ok(texts(tile.element).includes(payload));
  assert.equal(every(tile.element, (node) => Object.keys(node.attributes || {}).indexOf("onerror") === -1), true);
  assert.equal(
    every(tile.element, (node) => Object.values(node.attributes || {}).every((value) => !String(value).includes("<img"))),
    true
  );
});

test("sponsor tiles carry rel, a Sponsored label and DSA details", () => {
  const doc = fakeDoc();
  const tile = renderSponsoredTile({
    doc,
    product: { title: "Krmivo", price_formatted: "199 Kč", href: "/p/1", in_stock: true },
    sponsor: { advertiser: "Brand X s.r.o.", paid_by: "Brand X s.r.o." },
    impressionId: IMPRESSION_ID
  });
  const link = find(tile.element, (node) => node.tag === "a");
  assert.equal(link.getAttribute("rel"), "sponsored noopener");
  assert.equal(link.getAttribute("href"), "/p/1#sc=" + IMPRESSION_ID);

  const copy = texts(tile.element);
  assert.ok(copy.includes("Sponsored"));
  assert.ok(copy.some((line) => line.includes("Advertiser: Brand X s.r.o.")));
  assert.ok(copy.some((line) => line.includes("Paid for by: Brand X s.r.o.")));
});

test("house tiles omit the sponsored label", () => {
  const doc = fakeDoc();
  const tile = renderSponsoredTile({
    doc,
    product: { title: "House", price_formatted: "19 Kč", href: "/p/2" },
    impressionId: IMPRESSION_ID
  });
  assert.equal(texts(tile.element).includes("Sponsored"), false);
  assert.equal(find(tile.element, (node) => node.tag === "a").getAttribute("rel"), null);
});

test("was prices render only when compliant", () => {
  const doc = fakeDoc();
  const withoutFlag = renderSponsoredTile({
    doc,
    product: { title: "A", was_price_formatted: "299 Kč", price_formatted: "199 Kč" }
  });
  assert.equal(texts(withoutFlag.element).includes("299 Kč"), false);

  const nonCompliant = renderSponsoredTile({
    doc,
    product: { title: "A", was_price_compliant: false, was_price_formatted: "299 Kč" }
  });
  assert.equal(texts(nonCompliant.element).includes("299 Kč"), false);

  const compliant = renderSponsoredTile({
    doc,
    product: { title: "A", was_price_compliant: true, was_price_formatted: "299 Kč" }
  });
  assert.ok(texts(compliant.element).includes("299 Kč"));
});

test("unsafe hrefs never become links", () => {
  const doc = fakeDoc();
  const tile = renderSponsoredTile({
    doc,
    product: { title: "A", href: "javascript:alert(1)" }
  });
  assert.equal(find(tile.element, (node) => node.tag === "a"), null);
});

test("hero carousel renders a pause button and eager first slide", () => {
  const doc = fakeDoc();
  const carousel = renderHeroCarousel({
    doc,
    win: { innerWidth: 1440, matchMedia: () => ({ matches: false }) },
    creatives: [creative(), creative({ id: 41, img: { d: "https://cdn.example/2.webp" } })],
    impressionId: IMPRESSION_ID,
    aspect: { d: "21:9", m: "4:5" }
  });

  const button = find(carousel.element, (node) => node.tag === "button");
  assert.ok(button);
  assert.equal(button.getAttribute("aria-pressed"), "false");
  assert.equal(carousel.isPlaying(), true);

  const images = [];
  const walk = (node) => {
    if (node.tag === "img") {
      images.push(node);
    }
    (node.children || []).forEach(walk);
  };
  walk(carousel.element);
  assert.equal(images.length, 2);
  assert.equal(images[0].getAttribute("loading"), "eager");
  assert.equal(images[0].getAttribute("fetchpriority"), "high");
  assert.equal(images[1].getAttribute("loading"), "lazy");
  assert.ok(images.every((image) => image.getAttribute("alt").length > 0));
});

test("reduced motion disables autoplay", () => {
  const doc = fakeDoc();
  const carousel = renderHeroCarousel({
    doc,
    win: { innerWidth: 1440, matchMedia: () => ({ matches: true }) },
    creatives: [creative()]
  });
  assert.equal(carousel.isPlaying(), false);
  const button = find(carousel.element, (node) => node.tag === "button");
  assert.equal(button.getAttribute("aria-pressed"), "true");
  assert.ok(texts(button).includes("Play"));
});

test("the pause button toggles playback state", () => {
  const doc = fakeDoc();
  const carousel = renderHeroCarousel({
    doc,
    win: { innerWidth: 1440, matchMedia: () => ({ matches: false }) },
    creatives: [creative()]
  });
  carousel.pauseButton.dispatch("click", {});
  assert.equal(carousel.isPlaying(), false);
  carousel.pauseButton.dispatch("click", {});
  assert.equal(carousel.isPlaying(), true);
});

test("keyboard arrows move between slides", () => {
  const doc = fakeDoc();
  const seen = [];
  const carousel = renderHeroCarousel({
    doc,
    win: { innerWidth: 1440, matchMedia: () => ({ matches: false }) },
    creatives: [creative(), creative({ id: 41 })],
    onSlideChange: (index) => seen.push(index)
  });
  carousel.element.dispatch("keydown", { key: "ArrowRight", preventDefault() {} });
  carousel.element.dispatch("keydown", { key: "ArrowLeft", preventDefault() {} });
  assert.deepEqual(seen, [1, 0]);
});

test("the hero reserves an aspect ratio for zero layout shift", () => {
  const doc = fakeDoc();
  const carousel = renderHeroCarousel({
    doc,
    win: { innerWidth: 1440, matchMedia: () => ({ matches: false }) },
    creatives: [creative()],
    aspect: { d: "21:9", m: "4:5" }
  });
  assert.equal(carousel.element.attributes.style.includes("aspect-ratio:21 / 9"), true);
});

test("strip renders a lazy responsive image", () => {
  const doc = fakeDoc();
  const strip = renderStrip({
    doc,
    win: { innerWidth: 400 },
    creative: creative({ img: { d: "https://cdn.example/d.webp", m: "https://cdn.example/m.webp" } }),
    impressionId: IMPRESSION_ID
  });
  const image = find(strip.element, (node) => node.tag === "img");
  assert.equal(image.getAttribute("src"), "https://cdn.example/m.webp");
  assert.equal(image.getAttribute("loading"), "lazy");
});

test("honeypot is invisible and off screen", () => {
  const doc = fakeDoc();
  const seen = [];
  const trap = renderHoneypot({ doc, onInteraction: (kind) => seen.push(kind) });
  assert.equal(trap.element.getAttribute("aria-hidden"), "true");
  assert.equal(trap.element.attributes.style.includes("left:-9999px"), true);
  trap.element.dispatch("click", {});
  assert.deepEqual(seen, ["honeypot"]);
});

test("a product list renders the pre-sized slots and keeps CLS at zero", () => {
  const tile = renderSponsoredTile({
    doc: fakeDoc(),
    impressionId: IMPRESSION_ID,
    items: [
      { product_id: "sku-B", title: "Boots", price_formatted: "1 299 Kč", href: "/p/b", in_stock: true },
      { product_id: "sku-C", title: "Leash", price_formatted: "199 Kč", href: "/p/c", in_stock: true }
    ],
    primaryCount: 2
  });

  assert.equal(tile.element.getAttribute("data-sc-primary-count"), "2");
  assert.equal(tile.element.getAttribute("class").includes("sc-tile-list"), true);
  const copy = texts(tile.element);
  assert.ok(copy.includes("Boots"));
  assert.ok(copy.includes("Leash"));
  const links = [];
  const collect = (node) => {
    if (node && node.tag === "a") {
      links.push(node);
    }
    (node && node.children ? node.children : []).forEach(collect);
  };
  collect(tile.element);
  assert.equal(links.length, 2);
  assert.equal(links[0].getAttribute("href"), "/p/b#sc=" + IMPRESSION_ID);
  assert.equal(tile.element.children.length, 2, "one pre-sized slot per item");
});

// ---------------------------------------------------------------------------
// `09f`: compiled creative copy (`headline` / `cta`) as an accessible text
// overlay — text nodes only, and image-only creatives keep their exact DOM.
// ---------------------------------------------------------------------------

function slideChildren(carousel) {
  const track = carousel.element.children.filter((node) => node.tag === "div")[0];
  return track.children;
}

test("the hero carousel renders a compiled headline and CTA as text", () => {
  const doc = fakeDoc();
  const carousel = renderHeroCarousel({
    doc,
    win: { innerWidth: 1440, matchMedia: () => ({ matches: false }) },
    creatives: [creative({ headline: "Spring sale", cta: "Shop now" })],
    impressionId: IMPRESSION_ID
  });

  const copy = texts(slideChildren(carousel)[0]);
  assert.ok(copy.includes("Spring sale"));
  assert.ok(copy.includes("Shop now"));

  const spans = [];
  const walk = (node) => {
    if (node.tag === "span") {
      spans.push(node);
    }
    (node.children || []).forEach(walk);
  };
  walk(carousel.element);
  assert.deepEqual(
    spans.map((node) => node.getAttribute("class")),
    ["sc-headline", "sc-cta"]
  );
});

test("a hostile headline stays a text node in the hero and the strip", () => {
  const payload = "<img src=x onerror=alert(1)>";
  const doc = fakeDoc();
  const carousel = renderHeroCarousel({
    doc,
    win: { innerWidth: 1440, matchMedia: () => ({ matches: false }) },
    creatives: [creative({ headline: payload, cta: payload })]
  });
  const strip = renderStrip({
    doc,
    win: { innerWidth: 1440 },
    creative: creative({ headline: payload })
  });

  for (const rendered of [carousel.element, strip.element]) {
    assert.ok(texts(rendered).includes(payload), "the payload survives as inert text");
    assert.equal(find(rendered, (node) => node.tag === "img" && node.getAttribute("src") === "x"), null);
    assert.equal(
      every(rendered, (node) => Object.keys(node.attributes || {}).indexOf("onerror") === -1),
      true
    );
  }
});

test("an image-only creative keeps the exact image-only DOM in both renderers", () => {
  const doc = fakeDoc();
  const carousel = renderHeroCarousel({
    doc,
    win: { innerWidth: 1440, matchMedia: () => ({ matches: false }) },
    creatives: [creative()]
  });
  assert.equal(slideChildren(carousel)[0].children.length, 1, "hero slide holds only the image");

  const strip = renderStrip({ doc, win: { innerWidth: 1440 }, creative: creative() });
  assert.equal(strip.element.children.length, 1, "strip holds only the image");
});

// ---------------------------------------------------------------------------
// `10b`: container-query responsive images — 3 tiers by slot width, not window
// width, so tablets, split-screen, foldables and narrow sidebars pick the
// right crop. Safe-area insets keep phone notches and gesture bars clear.
// ---------------------------------------------------------------------------

test("10b: pickResponsiveImage selects the mobile tier below 480px", () => {
  const img = { d: "d.webp", t: "t.webp", m: "m.webp" };
  assert.equal(pickResponsiveImage(img, 360), "m.webp");
  assert.equal(pickResponsiveImage(img, 479), "m.webp");
});

test("10b: pickResponsiveImage selects the tablet tier at 480–899px", () => {
  const img = { d: "d.webp", t: "t.webp", m: "m.webp" };
  assert.equal(pickResponsiveImage(img, 480), "t.webp");
  assert.equal(pickResponsiveImage(img, 768), "t.webp");
  assert.equal(pickResponsiveImage(img, 899), "t.webp");
});

test("10b: pickResponsiveImage selects the desktop tier at 900px and above", () => {
  const img = { d: "d.webp", t: "t.webp", m: "m.webp" };
  assert.equal(pickResponsiveImage(img, 900), "d.webp");
  assert.equal(pickResponsiveImage(img, 1440), "d.webp");
  assert.equal(pickResponsiveImage(img, 2560), "d.webp");
});

test("10b: legacy 2-variant creative falls back gracefully at every tier", () => {
  const img = { d: "d.webp", m: "m.webp" };
  assert.equal(pickResponsiveImage(img, 360), "m.webp", "mobile picks m");
  assert.equal(pickResponsiveImage(img, 768), "d.webp", "tablet falls back to d when t is missing");
  assert.equal(pickResponsiveImage(img, 1440), "d.webp", "desktop picks d");
});

test("10b: pickResponsiveImage handles missing and hostile input", () => {
  assert.equal(pickResponsiveImage(null, 768), "");
  assert.equal(pickResponsiveImage({}, 768), "");
  assert.equal(pickResponsiveImage({ d: "d.webp" }, 0), "d.webp", "zero width falls back to 1024");
  assert.equal(pickResponsiveImage({ d: "d.webp" }, undefined), "d.webp");
  assert.equal(pickResponsiveImage({ d: "d.webp" }, "abc"), "d.webp");
});

test("10b: tablet slot width picks img.t and sets --sc-aspect-t on the hero", () => {
  const doc = fakeDoc();
  const carousel = renderHeroCarousel({
    doc,
    win: { innerWidth: 1440, matchMedia: () => ({ matches: false }) },
    slotWidth: 768,
    creatives: [creative({ img: { d: "https://cdn.example/d.webp", t: "https://cdn.example/t.webp", m: "https://cdn.example/m.webp" } })],
    aspect: { d: "21:9", t: "16:9", m: "4:5" },
    impressionId: IMPRESSION_ID
  });
  const image = find(carousel.element, (node) => node.tag === "img");
  assert.equal(image.getAttribute("src"), "https://cdn.example/t.webp", "tablet tier picks img.t");
  assert.ok(
    carousel.element.attributes.style.includes("--sc-aspect-t:16 / 9"),
    "the tablet aspect custom property is set"
  );
});

test("10b: narrow sidebar on a desktop window picks img.m (container width wins)", () => {
  const doc = fakeDoc();
  const carousel = renderHeroCarousel({
    doc,
    win: { innerWidth: 1440, matchMedia: () => ({ matches: false }) },
    slotWidth: 320,
    creatives: [creative({ img: { d: "https://cdn.example/d.webp", t: "https://cdn.example/t.webp", m: "https://cdn.example/m.webp" } })],
    impressionId: IMPRESSION_ID
  });
  const image = find(carousel.element, (node) => node.tag === "img");
  assert.equal(image.getAttribute("src"), "https://cdn.example/m.webp", "320px slot picks img.m even on a 1440px window");
});

test("10b: strip picks the responsive image for the slot width", () => {
  const doc = fakeDoc();
  const img = { d: "https://cdn.example/d.webp", t: "https://cdn.example/t.webp", m: "https://cdn.example/m.webp" };

  const mobile = renderStrip({ doc, win: { innerWidth: 1440 }, slotWidth: 360, creative: creative({ img }) });
  assert.equal(find(mobile.element, (node) => node.tag === "img").getAttribute("src"), "https://cdn.example/m.webp");

  const tablet = renderStrip({ doc, win: { innerWidth: 1440 }, slotWidth: 768, creative: creative({ img }) });
  assert.equal(find(tablet.element, (node) => node.tag === "img").getAttribute("src"), "https://cdn.example/t.webp");

  const desktop = renderStrip({ doc, win: { innerWidth: 1440 }, slotWidth: 1440, creative: creative({ img }) });
  assert.equal(find(desktop.element, (node) => node.tag === "img").getAttribute("src"), "https://cdn.example/d.webp");
});

test("10b: corner card picks the responsive image for the slot width", () => {
  const doc = fakeDoc();
  const img = { d: "https://cdn.example/d.webp", t: "https://cdn.example/t.webp", m: "https://cdn.example/m.webp" };
  const card = renderCornerCard({
    doc,
    win: { innerWidth: 1440 },
    slotWidth: 360,
    creative: creative({ img }),
    impressionId: IMPRESSION_ID
  });
  assert.equal(find(card.element, (node) => node.tag === "img").getAttribute("src"), "https://cdn.example/m.webp");
});

test("10b: placement CSS carries container-type, @container, safe-area and ultrawide max-height", () => {
  assert.ok(PLACEMENT_SHADOW_CSS.includes("container-type:inline-size"), "container-type is set");
  assert.ok(PLACEMENT_SHADOW_CSS.includes("@container"), "@container query is present");
  assert.ok(PLACEMENT_SHADOW_CSS.includes("env(safe-area-inset-bottom"), "bottom safe-area inset is applied");
  assert.ok(PLACEMENT_SHADOW_CSS.includes("env(safe-area-inset-right"), "right safe-area inset is applied");
  assert.ok(PLACEMENT_SHADOW_CSS.includes("max-height:min(640px,70vh)"), "ultrawide height cap is present");
});

test("10b: corner card renders with the safe-area CSS class", () => {
  const doc = fakeDoc();
  const card = renderCornerCard({
    doc,
    win: { innerWidth: 390 },
    creative: creative(),
    impressionId: IMPRESSION_ID
  });
  assert.equal(card.element.getAttribute("class"), "sc-corner");
});
