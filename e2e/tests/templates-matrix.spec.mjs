// All 11 Shoptet 3rd-generation templates × desktop + mobile (`11d`).
//
// Template keys, anchor selectors and reservation heights are read straight from
// crates/shoptet/presets/templates.json — the same file the shoptet connector compiles into the
// binary (crates/shoptet/src/presets.rs) — so this matrix can never drift from the anchors a shop
// actually ships. Every template×viewport run asserts the hero mounts inside the preset anchor,
// keeps the exact reserved height, and never shifts the page (CLS 0.00).

import { expect, test } from "@playwright/test";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import {
  CLS_OBSERVER,
  expectNoLayoutShift,
  flushSdk,
  resetControl,
  sdkBooted,
  waitForEvent
} from "./helpers.mjs";

const REPO = join(dirname(fileURLToPath(import.meta.url)), "..", "..");
const PRESETS = JSON.parse(
  readFileSync(join(REPO, "crates", "shoptet", "presets", "templates.json"), "utf8")
);
const TEMPLATES = Object.keys(PRESETS.templates);

const SUPPORTED = [
  "step",
  "classic",
  "techno",
  "waltz",
  "tango",
  "samba",
  "disco",
  "soul",
  "rock",
  "pop",
  "echo"
];

test("the preset table covers exactly the 11 supported Shoptet 3rd-gen templates", () => {
  expect([...TEMPLATES].sort()).toEqual([...SUPPORTED].sort());
});

for (const name of TEMPLATES) {
  test(`${name}: home hero mounts on the preset anchor with CLS 0.00`, async ({ page }) => {
    await page.addInitScript(CLS_OBSERVER);
    await resetControl(page);
    await page.goto(`/tpl/${name}`);
    await sdkBooted(page);

    const rule = PRESETS.templates[name].home.hero_carousel;

    // The structural DOM matches the preset's anchor selector list, and the SDK mounted the
    // placement wrapper inside that anchor.
    const anchorState = await page.evaluate((selector) => {
      const anchor = document.querySelector(selector);
      const wrapper = document.querySelector('[data-sc-placement="1"]');
      return {
        anchorFound: !!anchor,
        wrapperInsideAnchor: !!(anchor && wrapper && anchor.contains(wrapper))
      };
    }, rule.selector);
    expect(anchorState.anchorFound, `preset selector must match: ${rule.selector}`).toBe(true);
    expect(anchorState.wrapperInsideAnchor).toBe(true);

    // The hero creative mounts cleanly with a required alt text and a safe image src.
    await expect(page.locator('[data-sc-placement="1"] .sc-hero')).toHaveCount(1);
    const img = page.locator('[data-sc-placement="1"] .sc-hero img').first();
    await expect(img).toHaveAttribute("alt", /./u);
    const src = await img.getAttribute("src");
    expect(src).toMatch(/^(https:\/\/|\/(?!\/))/);

    // The wrapper keeps exactly the height the preset reserves for this breakpoint.
    const viewport = page.viewportSize();
    const expected =
      viewport.width >= 768 ? rule.min_height_desktop_px : rule.min_height_mobile_px;
    const height = await page.evaluate(
      () => document.querySelector('[data-sc-placement="1"]').getBoundingClientRect().height
    );
    expect(height).toBe(expected);

    const result = await expectNoLayoutShift(page);
    expect(result.total).toBe(0);
  });
}

test("emitted events carry the 01d client_signals automation bitmask", async ({ page }) => {
  await page.addInitScript(CLS_OBSERVER);
  await resetControl(page);
  await page.goto("/tpl/step");
  await sdkBooted(page);
  await expect(page.locator('[data-sc-placement="1"] .sc-hero')).toHaveCount(1);

  await flushSdk(page);
  const render = await waitForEvent(page, "render");
  // Playwright sets navigator.webdriver, so the SDK reports bit 0 (WEBDRIVER) on the wire;
  // the collector labels it HEADLESS_SIGNAL without ever dropping the event.
  expect(render.client_signals).toBe(1);
});
