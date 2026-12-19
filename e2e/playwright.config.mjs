// Playwright matrix (`04g`): every Shoptet template on desktop and mobile, plus the Lighthouse gate.
// The fixture server runs on loopback only; no test ever reaches a real storefront.

import { defineConfig, devices } from "@playwright/test";

export const PORT = Number(process.env.E2E_PORT || 4173);
export const BASE_URL = `http://127.0.0.1:${PORT}`;

export default defineConfig({
  testDir: "./tests",
  fullyParallel: false,
  workers: 1,
  retries: process.env.CI ? 1 : 0,
  reporter: process.env.CI ? [["list"], ["github"]] : [["list"]],
  timeout: 60_000,
  expect: { timeout: 10_000 },
  use: {
    baseURL: BASE_URL,
    trace: "off",
    video: "off",
    screenshot: "off"
  },
  webServer: {
    command: "node support/server.mjs",
    url: `${BASE_URL}/healthz`,
    reuseExistingServer: !process.env.CI,
    timeout: 30_000,
    env: { E2E_PORT: String(PORT) }
  },
  projects: [
    {
      name: "desktop",
      use: { ...devices["Desktop Chrome"], viewport: { width: 1440, height: 900 } }
    },
    {
      name: "mobile",
      // Lighthouse is a per-page budget; running it twice would only double the CI minutes.
      testIgnore: /lighthouse\.spec\.mjs/,
      use: { ...devices["Pixel 7"], viewport: { width: 390, height: 844 } }
    }
  ]
});
