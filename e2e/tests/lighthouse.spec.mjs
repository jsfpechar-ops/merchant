// Lighthouse budget gate (`04g` §2A): the SDK may cost a shop at most five performance points and
// must leave the page accessible (>= 95). Both are hard assertions: a flaky run fails the build
// rather than quietly lowering the budget.
//
// This spec runs on the desktop project only (see playwright.config.mjs): a Lighthouse run is a
// whole-page measurement, so repeating it per viewport would only double CI minutes.

import { expect, test } from "@playwright/test";
import { chromium } from "@playwright/test";
import lighthouse from "lighthouse";
import * as chromeLauncher from "chrome-launcher";

const PORT = Number(process.env.E2E_PORT || 4173);
const BASE_URL = `http://127.0.0.1:${PORT}`;

export const MAX_PERFORMANCE_DROP = 5;
export const MIN_ACCESSIBILITY_SCORE = 95;

/// Lighthouse needs a full Chrome/Chromium binary. Playwright already downloaded one, so the gate
/// reuses it instead of asking CI for a second browser.
function chromePath() {
  if (process.env.CHROME_PATH) {
    return process.env.CHROME_PATH;
  }
  try {
    return chromium.executablePath();
  } catch (error) {
    return undefined;
  }
}

async function audit(url) {
  const chrome = await chromeLauncher.launch({
    chromePath: chromePath(),
    chromeFlags: [
      "--headless=new",
      "--no-sandbox",
      "--disable-dev-shm-usage",
      "--disable-gpu",
      "--window-size=390,844"
    ]
  });
  try {
    const result = await lighthouse(
      url,
      { port: chrome.port, output: "json", logLevel: "error" },
      undefined
    );
    if (!result || !result.lhr) {
      throw new Error(`Lighthouse returned no report for ${url}`);
    }
    const categories = result.lhr.categories || {};
    const performance = categories.performance && categories.performance.score;
    const accessibility = categories.accessibility && categories.accessibility.score;
    return {
      performance: Math.round((performance || 0) * 100),
      accessibility: Math.round((accessibility || 0) * 100)
    };
  } finally {
    await chrome.kill();
  }
}

test("the SDK costs at most 5 performance points and stays accessible", async () => {
  test.skip(process.platform !== "linux", "the CI e2e job runs Lighthouse on Ubuntu only");

  const baseline = await audit(`${BASE_URL}/baseline/step-home`);
  const withSdk = await audit(`${BASE_URL}/`);

  test.info().annotations.push(
    { type: "lighthouse-baseline", description: JSON.stringify(baseline) },
    { type: "lighthouse-sdk", description: JSON.stringify(withSdk) }
  );

  expect(
    baseline.performance - withSdk.performance,
    `performance dropped from ${baseline.performance} to ${withSdk.performance}`
  ).toBeLessThanOrEqual(MAX_PERFORMANCE_DROP);
  expect(withSdk.accessibility, `accessibility score ${withSdk.accessibility}`).toBeGreaterThanOrEqual(
    MIN_ACCESSIBILITY_SCORE
  );
});
