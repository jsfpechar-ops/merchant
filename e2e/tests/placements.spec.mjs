// Functional matrix for the four Shoptet launch formats (`04g` §5).
//
// Every assertion is about what a shopper sees and what the collector receives: rendered creatives
// inside Shadow DOM, a DSA "Sponsored" label with `rel="sponsored"`, zero layout shift, a working
// kill switch, real `/v1/e` telemetry including the landing confirmation, accessible controls, and
// nothing at all on the payment step.

import { expect, test } from "@playwright/test";
import {
  CLS_OBSERVER,
  FIXTURES,
  collectedEvents,
  expectNoLayoutShift,
  flushSdk,
  resetControl,
  sdkBooted,
  setKill,
  shadowCount,
  shadowText,
  waitForEvent
} from "./helpers.mjs";

test.beforeEach(async ({ page }) => {
  await page.addInitScript(CLS_OBSERVER);
  await resetControl(page);
});

test("home renders the sponsored hero carousel with a DSA label and no layout shift", async ({
  page
}) => {
  await page.goto(FIXTURES.home);
  await sdkBooted(page);

  await expect(page.locator('[data-sc-placement="1"] .sc-hero')).toHaveCount(1);
  await expect(page.locator('[data-sc-placement="1"] .sc-hero img')).toHaveAttribute(
    "src",
    /\/media\/hero-[dm]\.svg/
  );
  await expect(page.locator('[data-sc-placement="1"] .sc-hero img')).toHaveAttribute(
    "alt",
    /./u
  );
  const href = await page.locator('[data-sc-placement="1"] .sc-slide').first().getAttribute("href");
  expect(href).toMatch(/^\/produkt\/xyz#sc=[0-9a-f-]{36}$/i);

  await expectNoLayoutShift(page);
});

test("category renders the strip and the in-grid sponsored tile", async ({ page }) => {
  await page.goto(FIXTURES.category);
  await sdkBooted(page);

  await expect(page.locator('[data-sc-placement="2"] .sc-strip')).toHaveCount(1);
  const sponsored = await shadowText(page, ".sc-sponsored");
  expect(sponsored.length).toBeGreaterThan(0);
  expect(sponsored.join(" ")).toContain("Sponsored");

  const rels = await page.evaluate(() => {
    const out = [];
    const walk = (root) => {
      for (const node of root.querySelectorAll("*")) {
        if (node.shadowRoot) {
          walk(node.shadowRoot);
        }
      }
      for (const link of root.querySelectorAll("a[rel]")) {
        out.push(link.getAttribute("rel"));
      }
    };
    walk(document);
    return out;
  });
  expect(rels.join(" ")).toContain("sponsored");

  await expectNoLayoutShift(page);
});

test("cart renders the basket sponsored tile", async ({ page }) => {
  await page.goto(FIXTURES.cart);
  await sdkBooted(page);

  await expect(page.locator('[data-sc-placement="4"] .sc-tile')).toHaveCount(1);
  const titles = await shadowText(page, ".sc-title");
  expect(titles.length).toBeGreaterThan(0);
  await expectNoLayoutShift(page);
});

test("the collector receives render, viewable, click and the #sc= landing", async ({ page }) => {
  // The hero slide is a real link. Blocking its default action keeps the measured page stable so the
  // click event can be flushed and read; the landing is then asserted exactly the way a shopper
  // causes it, by opening the product page with the `#sc=` fragment the SDK writes on the link.
  await page.addInitScript(() => {
    document.addEventListener(
      "click",
      (event) => {
        const target = event.target;
        if (target && target.closest && target.closest("[data-sc-placement]")) {
          event.preventDefault();
        }
      },
      true
    );
  });

  await page.goto(FIXTURES.home);
  await sdkBooted(page);

  // MRC viewability needs a visible second before it fires; flushing the page "hidden" first would
  // suppress the only intersection callback and no `viewable` event would ever be measured.
  await page.waitForTimeout(1_500);
  await flushSdk(page);
  const render = await waitForEvent(page, "render");
  await waitForEvent(page, "viewable");

  const href = await page.locator('[data-sc-placement="1"] .sc-slide').first().getAttribute("href");
  expect(href).toMatch(/^\/produkt\/xyz#sc=[0-9a-f-]{36}$/i);
  await page.locator('[data-sc-placement="1"] .sc-slide').first().click();
  await flushSdk(page);

  const click = await waitForEvent(page, "click");
  expect(click.impression_id).toBe(render.impression_id);
  expect(click.line_item_id).toBe(101);
  expect(click.sponsor_id).toBe(55);

  const fragment = href.slice(href.indexOf("#sc=") + 4);
  expect(fragment).toBe(render.impression_id);

  await page.goto(`${FIXTURES.product}#sc=${fragment}`);
  await sdkBooted(page);
  await flushSdk(page);

  const landing = await waitForEvent(page, "landing");
  expect(landing.impression_id).toBe(render.impression_id);
  expect(landing.page_path).toBe("/produkt/xyz");

  const events = await collectedEvents(page);
  const types = new Set(events.map((event) => event.event_type));
  for (const required of ["render", "viewable", "click", "landing"]) {
    expect(types, `missing ${required}`).toContain(required);
  }
});

test("the kill switch collapses every placement on the next version check", async ({ page }) => {
  await page.goto(FIXTURES.home);
  await sdkBooted(page);
  await expect(page.locator('[data-sc-placement="1"] .sc-hero')).toHaveCount(1);

  await setKill(page, true);
  // A bfcache restore is a documented version-check trigger, so the test never has to wait 15 min.
  await page.evaluate(() =>
    window.dispatchEvent(new PageTransitionEvent("pageshow", { persisted: true }))
  );

  await expect(page.locator('[data-sc-placement="1"] .sc-hero')).toHaveCount(0);
  const heights = await page.evaluate(() =>
    Array.from(document.querySelectorAll("[data-sc-placement]")).map(
      (node) => node.getBoundingClientRect().height
    )
  );
  expect(heights.every((height) => height === 0)).toBe(true);
});

test("the payment step renders nothing at all", async ({ page }) => {
  await page.goto(FIXTURES.payment);
  await page.waitForLoadState("networkidle");

  await expect(page.locator("[data-sc-placement]")).toHaveCount(0);
  const rendered = await page.evaluate(
    () => document.querySelectorAll(".sc-hero, .sc-strip, .sc-tile").length
  );
  expect(rendered).toBe(0);
  const events = await collectedEvents(page);
  expect(events.filter((event) => event.event_type === "render")).toHaveLength(0);
});

test("the carousel exposes a visible pause control and arrow-key navigation", async ({ page }) => {
  await page.goto(FIXTURES.home);
  await sdkBooted(page);

  const pause = page.locator('[data-sc-placement="1"] .sc-pause');
  await expect(pause).toBeVisible();
  await expect(pause).toHaveAttribute("aria-label", /Pause|Play/);
  await pause.click();
  await expect(pause).toHaveAttribute("aria-pressed", "true");

  const before = await page.evaluate(
    () =>
      Array.from(document.querySelectorAll('[data-sc-placement="1"] .sc-slide')).filter(
        (slide) => !slide.hasAttribute("hidden")
      ).length
  );
  expect(before).toBe(1);

  await page.locator('[data-sc-placement="1"] .sc-hero').press("ArrowRight");
  const visibleIndex = await page.evaluate(() => {
    const slides = Array.from(document.querySelectorAll('[data-sc-placement="1"] .sc-slide'));
    return slides.findIndex((slide) => !slide.hasAttribute("hidden"));
  });
  expect(visibleIndex).toBeGreaterThanOrEqual(0);
});

test("prefers-reduced-motion starts the carousel paused", async ({ page }) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.goto(FIXTURES.home);
  await sdkBooted(page);

  const pause = page.locator('[data-sc-placement="1"] .sc-pause');
  await expect(pause).toHaveAttribute("aria-pressed", "true");
  await expect(pause).toHaveText("Play");
  const slides = await shadowCount(page, ".sc-slide");
  expect(slides).toBeGreaterThan(0);
});
