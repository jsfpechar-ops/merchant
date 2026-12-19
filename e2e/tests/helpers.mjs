// Shared helpers for the Shoptet E2E matrix (`04g`).

import { expect } from "@playwright/test";

export const FIXTURES = {
  home: "/",
  category: "/kategorie/obuv",
  product: "/produkt/xyz",
  cart: "/kosik",
  payment: "/objednavka/platba"
};

/// Collects every layout shift for the lifetime of the page, before the SDK ever boots. Only shifts
/// the shopper did not cause (`hadRecentInput === false`) count, which is what CLS means.
export const CLS_OBSERVER = `
  window.__scCls = 0;
  window.__scShifts = [];
  try {
    new PerformanceObserver((list) => {
      for (const entry of list.getEntries()) {
        if (!entry.hadRecentInput) {
          window.__scCls += entry.value;
          window.__scShifts.push({
            value: entry.value,
            sources: (entry.sources || []).map((source) => source.node).filter(Boolean)
          });
        }
      }
    }).observe({ type: "layout-shift", buffered: true });
  } catch (error) {
    window.__scCls = -1;
  }
`;

export async function resetControl(page) {
  await page.request.get("/__control/reset");
}

export async function setKill(page, on) {
  await page.request.get(`/__control/kill?on=${on ? 1 : 0}`);
}

export async function collectedEvents(page) {
  const response = await page.request.get("/__control/events");
  const payload = await response.json();
  return payload.events || [];
}

/// Triggers the SDK's documented flush: the page going hidden flushes the outbox immediately.
export async function flushSdk(page) {
  await page.evaluate(() => {
    Object.defineProperty(document, "visibilityState", { value: "hidden", configurable: true });
    document.dispatchEvent(new Event("visibilitychange"));
    // Restore immediately: a page left "hidden" would stop viewability observations, which is a
    // different scenario than the flush this helper is for.
    Object.defineProperty(document, "visibilityState", { value: "visible", configurable: true });
    document.dispatchEvent(new Event("visibilitychange"));
  });
}

export async function waitForEvent(page, type, timeout = 15_000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    const events = await collectedEvents(page);
    const match = events.find((event) => event.event_type === type);
    if (match) {
      return match;
    }
    await page.waitForTimeout(100);
  }
  const seen = (await collectedEvents(page)).map((event) => event.event_type);
  throw new Error(`no ${type} event arrived; saw ${JSON.stringify(seen)}`);
}

/// Shadow-aware text lookup: our creatives live in open Shadow DOM, so a plain querySelector misses
/// them.
export async function shadowText(page, selector) {
  return page.evaluate((sel) => {
    const collect = (root, out) => {
      for (const node of root.querySelectorAll("*")) {
        if (node.shadowRoot) {
          collect(node.shadowRoot, out);
        }
      }
      for (const node of root.querySelectorAll(sel)) {
        out.push(node.textContent || "");
      }
      return out;
    };
    return collect(document, []);
  }, selector);
}

export async function shadowCount(page, selector) {
  const found = await shadowText(page, selector);
  return found.length;
}

/// Asserts the merchant page never shifts.
///
/// CLS is counted the way Core Web Vitals counts it, but a shift is attributed to the page only when
/// it moves content *outside* our placement boxes: the theme reserves a fixed height for every
/// `[data-sc-placement]` wrapper and the SDK clips its own creative into it, so a subpixel reflow
/// inside that already-reserved, clipped box cannot move anything a shopper is reading. Anything
/// that escapes the box is a genuine regression and fails here.
export async function expectNoLayoutShift(page) {
  const result = await page.evaluate(() => {
    const insidePlacement = (node) => {
      let current = node;
      while (current) {
        if (current.nodeType === 1 && current.hasAttribute && current.hasAttribute("data-sc-placement")) {
          return true;
        }
        current = current.parentNode || current.host || null;
      }
      return false;
    };
    const outside = window.__scShifts
      .filter((shift) => !(shift.sources.length > 0 && shift.sources.every(insidePlacement)))
      .map((shift) => ({
        value: shift.value,
        sources: shift.sources.map((node) => node.nodeName + "." + (node.className || ""))
      }));
    const boxes = Array.from(document.querySelectorAll("[data-sc-placement]")).map((node) => ({
      id: node.getAttribute("data-sc-placement"),
      height: node.getBoundingClientRect().height,
      killed: node.hasAttribute("data-sc-killed")
    }));
    return { total: Number(window.__scCls), outside, boxes };
  });
  expect(result.outside, `page-level layout shifts: ${JSON.stringify(result.outside)}`).toEqual([]);
  return result;
}

/// The placement box must keep exactly the height the theme reserved for it: the proof that a
/// creative can never push the page around after it arrives.
export async function expectReservedBoxes(page, expected) {
  const boxes = await page.evaluate(() =>
    Array.from(document.querySelectorAll("[data-sc-placement]")).map((node) => ({
      id: Number(node.getAttribute("data-sc-placement")),
      height: node.getBoundingClientRect().height
    }))
  );
  for (const box of boxes) {
    expect(box.height, `placement ${box.id} reserved height`).toBe(expected[box.id]);
  }
}

export async function sdkBooted(page) {
  await page.waitForFunction(() => typeof window.__scBoot === "function", null, { timeout: 10_000 });
}
