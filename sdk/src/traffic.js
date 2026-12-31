// Traffic-quality signals and CPC landing confirmation (TRAFFIC-QUALITY Part 2).
// Landing confirmation uses a URL fragment only: `utm_*` on internal links is forbidden.
// A same-tab `window.name` handoff survives server 301/302 redirects that strip `#sc=`.

import { LANDING_CONFIRMATION_WINDOW_MS } from "./constants.js";

const LANDING = /^#sc=([0-9a-f-]{36})$/i;

export const PENDING_LANDING_PREFIX = "__sc_clk:";

/// Exact origin comparison: `https://shop.cz.evil.com` must never satisfy `https://shop.cz`.
function sameOrigin(referrer, origin) {
  try {
    return new URL(referrer).origin === origin;
  } catch (error) {
    return false;
  }
}

export function collectAutomationSignals(win, doc) {
  const source = win || {};
  const doc2 = doc || source.document || {};
  const nav = source.navigator || {};
  return {
    webdriver: nav.webdriver === true,
    zeroViewport: (source.innerWidth || 0) === 0 || (source.innerHeight || 0) === 0,
    hiddenAtRender: doc2.visibilityState === "hidden"
  };
}

/// The `01d` client_signals bitmask (`crates/core/src/event.rs`): bit 0 webdriver, bit 1 zero
/// viewport, bit 2 hidden at render. The collector labels with it, never drops.
export function encodeAutomationSignals(win, doc) {
  const s = collectAutomationSignals(win, doc);
  return (s.webdriver ? 1 : 0) | (s.zeroViewport ? 2 : 0) | (s.hiddenAtRender ? 4 : 0);
}

export function isLandingSafeHref(href) {
  return typeof href === "string" && (/^https:\/\//i.test(href) || /^\/(?!\/)/.test(href));
}

/// Site-relative hrefs and `https:` hrefs on the shop's own origin only: a cross-origin sponsor URL
/// must never receive `#sc=` or a `__sc_clk:` handoff (no campaign-id leak off-site).
export function isSameOriginHref(href, origin) {
  if (!isLandingSafeHref(href)) {
    return false;
  }
  if (/^\/(?!\/)/.test(href)) {
    return true;
  }
  return typeof origin === "string" && origin.length > 0 && sameOrigin(href, origin);
}

export function decorateClickHref(href, impressionId, origin) {
  if (!isSameOriginHref(href, origin) || typeof impressionId !== "string" || impressionId.length === 0) {
    return href;
  }
  const cut = href.indexOf("#");
  return (cut === -1 ? href : href.slice(0, cut)) + "#sc=" + impressionId;
}

/// Writes the transient same-tab handoff before the browser navigates. `window.name` is the only
/// storage a cross-document redirect preserves without a cookie or a query parameter, so it is
/// written only for granted consent, same-origin targets and a `window.name` we may own.
export function captureClickPendingLanding(win, payload, options) {
  const opts = options || {};
  if (!win || !payload || typeof payload !== "object" || opts.personalDataAllowed !== true) {
    return false;
  }
  const location = win.location || {};
  if (!isSameOriginHref(opts.href, location.origin)) {
    return false;
  }
  const name = typeof win.name === "string" ? win.name : null;
  if (name === null || (name.length > 0 && name.indexOf(PENDING_LANDING_PREFIX) !== 0)) {
    return false;
  }
  const record = Object.assign({}, payload);
  if (typeof record.ts !== "number") {
    record.ts = Date.now();
  }
  try {
    win.name = PENDING_LANDING_PREFIX + JSON.stringify(record);
    return true;
  } catch (error) {
    return false;
  }
}

export function readPendingLanding(win) {
  const raw = win && typeof win.name === "string" ? win.name : "";
  if (raw.indexOf(PENDING_LANDING_PREFIX) !== 0) {
    return null;
  }
  try {
    return JSON.parse(raw.slice(PENDING_LANDING_PREFIX.length));
  } catch (error) {
    return null;
  }
}

/// Wipes the handoff so a reload or bfcache restore can never duplicate a landing event.
export function clearPendingLanding(win) {
  try {
    if (win && typeof win.name === "string" && win.name.indexOf(PENDING_LANDING_PREFIX) === 0) {
      win.name = "";
    }
    return true;
  } catch (error) {
    return false;
  }
}

/// Full landing context: the `#sc=` fragment, or the same-tab handoff when a redirect stripped it.
/// The handoff is read only with granted consent, an empty or same-origin referrer and inside the
/// 60 s window; the `__sc_clk:` value is cleared whether or not it is then trusted.
export function consumeLandingContext(win, options) {
  const opts = options || {};
  const source = win || {};
  const now = typeof opts.now === "function" ? opts.now() : Date.now();
  const location = source.location || {};
  const match = LANDING.exec(typeof location.hash === "string" ? location.hash : "");

  if (match) {
    const history = source.history;
    if (history && typeof history.replaceState === "function") {
      history.replaceState(null, "", (location.pathname || "/") + (typeof location.search === "string" ? location.search : ""));
    }
    clearPendingLanding(source);
    return { impression_id: match[1], recovered: false };
  }

  const pending = readPendingLanding(source);
  clearPendingLanding(source);
  if (!pending || typeof pending.imp !== "string" || pending.imp.length === 0 || opts.personalDataAllowed !== true) {
    return null;
  }

  const age = now - Number(pending.ts);
  const referrer = (source.document && source.document.referrer) || "";
  const origin = location.origin || "";
  const trusted = referrer === "" || (origin.length > 0 && sameOrigin(referrer, origin));
  if (!(age >= 0 && age <= LANDING_CONFIRMATION_WINDOW_MS) || !trusted) {
    return null;
  }

  return {
    impression_id: pending.imp,
    recovered: true,
    campaign_id: pending.cid,
    line_item_id: pending.lid,
    creative_id: pending.crid,
    sponsor_id: pending.spid,
    product_id: pending.pid,
    format: pending.fmt
  };
}

export function consumeLandingConfirmation(win, options) {
  const context = consumeLandingContext(win, options);
  return context ? context.impression_id : null;
}
