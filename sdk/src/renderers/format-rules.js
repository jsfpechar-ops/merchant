// Where each remaining format may appear. Kept out of `entry.js` so the rules ship with the
// renderers that depend on them and the core bundle only carries the format → renderer wiring.

export const FORMAT_RULES = {
  skyscraper: { pages: null, min_viewport: 768, aspect: { d: "300:600", m: "300:600" } },
  pdp_sponsored: { pages: ["product"], min_viewport: 0, aspect: { d: "1:1", m: "1:1" } },
  thank_you_offer: { pages: ["thank_you"], min_viewport: 0, aspect: { d: "3:1", m: "4:1" } },
  corner_card: { pages: null, min_viewport: 0, aspect: { d: "4:3", m: "4:3" } },
  native_tile: { pages: ["content"], min_viewport: 0, aspect: { d: "16:9", m: "16:9" } }
};

/// Checkout/payment steps may never carry a placement, whatever the setup says.
export function forbiddenPage(pageType) {
  return pageType === "checkout" || pageType === "payment";
}

/// Whether `format` may render on this page at this viewport width.
export function formatAllowed(format, pageType, viewportW) {
  const rule = FORMAT_RULES[format];
  if (!rule || forbiddenPage(pageType)) {
    return false;
  }
  if (Array.isArray(rule.pages) && rule.pages.indexOf(pageType) === -1) {
    return false;
  }
  return (Number(viewportW) || 0) >= rule.min_viewport;
}
