// Non-blocking version check, server-clock calibration and bfcache (TRAFFIC-QUALITY Part 1).
// A CDN outage must never break a shop page, so every failure here is silent.

import { VERSION_RECHECK_MS } from "./constants.js";

export function validSetup(payload, shopId, version, nowMs) {
  if (
    !payload ||
    !Number.isFinite(payload.version) ||
    (version != null && payload.version !== version) ||
    (Number.isFinite(shopId) && payload.shop_id !== shopId) ||
    payload.kill === true ||
    (payload.kill !== undefined && typeof payload.kill !== "boolean") ||
    !Array.isArray(payload.placements)
  ) {
    return false;
  }
  const until = Date.parse(payload.valid_until);
  return payload.valid_until == null || (Number.isFinite(until) && nowMs <= until);
}

export function createVersionWatcher(options) {
  const opts = options || {};
  const win = opts.win || globalThis;
  const doc = opts.doc || (win && win.document) || globalThis.document;
  const fetchFn = typeof opts.fetchFn === "function" ? opts.fetchFn : null;
  const nowFn = opts.nowFn || (() => Date.now());
  const every =
    opts.setIntervalFn || ((fn, ms) => (win.setInterval ? win.setInterval(fn, ms) : setInterval(fn, ms)));
  const clear =
    opts.clearIntervalFn || ((handle) => (win.clearInterval ? win.clearInterval(handle) : clearInterval(handle)));
  const url = opts.versionUrl;
  const setupUrl = opts.setupUrl;
  let current = Number.isFinite(opts.currentVersion) ? opts.currentVersion : 0;

  let stopped = false;
  let ticker = null;
  let hiddenAt = null;
  let killed = false;
  const attempted = new Set();

  const when = (value) => {
    const ms = typeof value === "string" ? Date.parse(value) : NaN;
    return Number.isFinite(ms) ? ms : null;
  };

  const validVersion = (payload) =>
    payload &&
    Number.isFinite(payload.version) &&
    (!Number.isFinite(opts.shopId) || payload.shop_id === opts.shopId) &&
    (payload.kill === undefined || typeof payload.kill === "boolean");

  async function fetchSetup() {
    try {
      const response = await fetchFn(setupUrl, { method: "GET", cache: "no-store" });
      if (!response || response.ok === false || typeof response.json !== "function") {
        return null;
      }
      const payload = await response.json();
      return payload && typeof payload === "object" ? payload : null;
    } catch (error) {
      return null;
    }
  }

  function stop() {
    if (stopped) {
      return;
    }
    stopped = true;
    if (ticker !== null) {
      clear(ticker);
      ticker = null;
    }
    if (win && win.removeEventListener) {
      win.removeEventListener("pageshow", onPageShow);
    }
    if (doc && doc.removeEventListener) {
      doc.removeEventListener("visibilitychange", onVisibility);
    }
  }

  function kill(offset) {
    if (killed || stopped) {
      return;
    }
    killed = true;
    if (typeof opts.onKill === "function") {
      opts.onKill(offset);
    }
    stop();
  }

  async function checkNow() {
    if (stopped || killed || !fetchFn || !url) {
      return null;
    }
    let attemptedVersion = null;
    try {
      let response;
      let payload;
      try {
        response = await fetchFn(url, { method: "GET", cache: "no-store" });
        if (!response || response.ok === false || typeof response.json !== "function") {
          return null;
        }
        payload = await response.json();
      } catch (error) {
        return null;
      }
      if (stopped || killed || !validVersion(payload)) {
        return null;
      }

      const header = response.headers && response.headers.get ? response.headers.get("date") : null;
      const serverMs = when(payload.server_time) || when(header);
      const offset = serverMs === null ? 0 : serverMs - nowFn();

      if (payload.kill === true) {
        kill(offset);
        return offset;
      }
      const version = payload.version;
      if (version <= current || attempted.has(version)) {
        return offset;
      }
      attempted.add(version);
      attemptedVersion = version;
      let next = null;
      if (setupUrl) {
        next = await fetchSetup();
        if (stopped || killed || version <= current) {
          return null;
        }
        if (next && next.kill === true) {
          kill(offset);
          return offset;
        }
        if (!validSetup(next, opts.shopId, version, nowFn() + offset)) {
          return offset;
        }
      }
      if (typeof opts.onNewVersion === "function") {
        const applied = await opts.onNewVersion(version, offset, next, payload);
        if (applied === false || version <= current) {
          return offset;
        }
      }
      current = version;
      return offset;
    } catch (error) {
      return null;
    } finally {
      if (attemptedVersion !== null && current !== attemptedVersion) {
        attempted.delete(attemptedVersion);
      }
    }
  }

  const onPageShow = (event) => {
    if (event && event.persisted === true) {
      if (typeof opts.onBfcacheRestore === "function") {
        opts.onBfcacheRestore();
      }
      checkNow();
    }
  };

  const onVisibility = () => {
    if (!doc) {
      return;
    }
    if (doc.visibilityState === "hidden") {
      hiddenAt = nowFn();
      return;
    }
    const since = hiddenAt;
    hiddenAt = null;
    if (since !== null && nowFn() - since > VERSION_RECHECK_MS) {
      checkNow();
    }
  };

  if (win && win.addEventListener) {
    win.addEventListener("pageshow", onPageShow);
  }
  if (doc && doc.addEventListener) {
    doc.addEventListener("visibilitychange", onVisibility);
  }
  ticker = every(() => {
    if (!doc || doc.visibilityState !== "hidden") {
      checkNow();
    }
  }, VERSION_RECHECK_MS);

  return { checkNow, stop };
}
