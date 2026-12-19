// SDK entrypoint. Lifecycle, placements, decisioning, rendering, measurement, consent, GA4,
// version checks and the outbox. Nothing here blocks the page.

import {
  ANCHOR_WAIT_MS,
  BOOT_FETCH_TIMEOUT_MS,
  EVENT_FLUSH_INTERVAL_MS,
  SDK_VERSION
} from "./constants.js";
import { LIFECYCLE_INITIAL, transition as step } from "./machines/sdk-lifecycle.js";
import { createPlacement, transition as place } from "./machines/placement.js";
import { createImpression, transition as impress } from "./machines/impression.js";
import { createOutbox, transition as queue } from "./machines/outbox.js";
import { canSendEvents, createConsent, transition as consenting } from "./machines/consent.js";
import { decidePlacement } from "./decision.js";
import { buildIncomingEvent, sendPayload, splitBatches, uuidV7 } from "./transport.js";
import { FirstPartyIdStore, readConsent } from "./consent.js";
import { observeViewability } from "./viewability.js";
import { createGaBridge } from "./ga-bridge.js";
import { captureClickPendingLanding, consumeLandingContext } from "./traffic.js";
import {
  createStockShield,
  detectSoldOutProductIds,
  safeSessionStorage,
  selectInStockItems
} from "./stock-shield.js";
import { createVersionWatcher, validSetup } from "./version-check.js";
import { definePlacementElement, ensurePlacementStyles } from "./renderers/placement-element.js";
import { renderHeroCarousel } from "./renderers/hero-carousel.js";
import { renderStrip } from "./renderers/strip.js";
import { renderSponsoredTile } from "./renderers/sponsored-tile.js";
import { renderHoneypot } from "./renderers/honeypot.js";
import { isPaymentStep } from "./renderers/safe-dom.js";

const PAGES = [
  [/^\/(kosik|cart|basket)\b/i, "cart"],
  [/^\/(dekujeme|thank-you|objednavka)\b/i, "thank_you"],
  [/^\/(kategorie|category|kolekce)\b/i, "category"],
  [/^\/(produkt|product|p)\b/i, "product"],
  [/^\/(hledani|search)\b/i, "search"],
  // Content pages carry `native_tile`; the platform may override this with
  // `<body data-sc-page-type="content">`, which always wins.
  [/^\/(blog|clanek|clanky|magazin|novinky|aktuality|article)\b/i, "content"]
];

function pageTypeOf(doc, path) {
  const declared = doc.body && doc.body.getAttribute("data-sc-page-type");
  if (declared) {
    return declared;
  }
  if (!path || path === "/") {
    return "home";
  }
  for (const [pattern, name] of PAGES) {
    if (pattern.test(path)) {
      return name;
    }
  }
  return "other";
}

function inlineSetup(doc) {
  const node = doc.getElementById ? doc.getElementById("sc-setup") : null;
  try {
    return node ? JSON.parse(node.textContent) : null;
  } catch (error) {
    return null;
  }
}

/// The compact `#sc-boot` config Shoptet injects. It carries no campaign data, only the CDN URLs,
/// so the setup document itself comes from `/s/{shop}.json`.
function bootConfig(doc) {
  const node = doc.getElementById ? doc.getElementById("sc-boot") : null;
  if (!node) {
    return null;
  }
  try {
    const parsed = JSON.parse(node.textContent);
    return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? parsed : {};
  } catch (error) {
    return {};
  }
}

function bootUrl(value) {
  if (typeof value !== "string" || !value.trim()) {
    return null;
  }
  const url = value.trim();
  try {
    const parsed = new URL(url);
    const loopback =
      parsed.protocol === "http:" &&
      /^(localhost|127(?:\.\d{1,3}){3}|\[::1\])$/.test(parsed.hostname);
    return (parsed.protocol === "https:" || loopback) && !parsed.username && !parsed.password
      ? url
      : null;
  } catch (error) {
    return null;
  }
}

const INSERT_POSITIONS = ["beforebegin", "afterbegin", "beforeend", "afterend"];

function findAnchor(doc, placement) {
  if (!doc.querySelector) {
    return null;
  }
  const anchor = placement.anchor || {};
  const existing =
    doc.querySelector('[data-sc-placement="' + placement.id + '"]') ||
    (anchor.preset ? doc.querySelector('[data-sc-preset="' + anchor.preset + '"]') : null);
  if (existing || typeof anchor.selector !== "string" || !anchor.selector) {
    return existing;
  }
  let target = null;
  try {
    target = doc.querySelector(anchor.selector);
  } catch (error) {
    return null;
  }
  if (!target || typeof doc.createElement !== "function") {
    return null;
  }
  const wrapper = doc.createElement("div");
  wrapper.setAttribute("data-sc-placement", String(placement.id));
  const pos =
    INSERT_POSITIONS.indexOf(anchor.insert_position) !== -1 ? anchor.insert_position : "beforeend";
  if (typeof target.insertAdjacentElement === "function") {
    target.insertAdjacentElement(pos, wrapper);
  } else if (typeof target.appendChild === "function") {
    target.appendChild(wrapper);
  }
  return wrapper;
}

/// Formats served by the lazily loaded `sc.formats.<hash>.js` chunk.
const LAZY_FORMATS = ["skyscraper", "pdp_sponsored", "thank_you_offer", "corner_card", "native_tile"];

/// The consented frequency-cap mirror. `sessionStorage` outlives a reload but dies with the tab,
/// which is the first-party scope ePrivacy allows for a v1 cap.
const CAP_KEY = "__sc_fc";
const CAP_TTL_MS = 24 * 60 * 60 * 1000;

/// A renderer the format chunk published on `globalThis.__scFormats`, if it has loaded yet.
function lazyRenderer(scope, format) {
  const registry = scope.__scFormats || {};
  return typeof registry[format] === "function" ? registry[format] : null;
}

function renderFor(format, shared, candidate, creative, fire) {
  if (format === "hero_carousel") {
    return renderHeroCarousel(
      Object.assign({}, shared, {
        creatives: candidate.creatives || [creative],
        onSlideChange: (index) => fire("slide_change", { slot_index: index })
      })
    );
  }
  if (format === "strip") {
    return renderStrip(Object.assign({}, shared, { creative }));
  }
  if (format === "honeypot") {
    return renderHoneypot({ doc: shared.doc, onInteraction: () => fire("error") });
  }
  const lazy = lazyRenderer(shared.win, format);
  if (lazy) {
    return lazy(shared);
  }
  return renderSponsoredTile(
    Object.assign({}, shared, {
      variant: format === "basket_sponsored" ? "basket" : "grid",
      product: (shared.selection.items || [])[0] || candidate.product || {},
      items: shared.selection.items,
      primaryCount: shared.selection.primary_count,
      onAddToCart: () => fire("add_to_cart")
    })
  );
}

export function boot(config) {
  const cfg = config || {};
  const win = cfg.win || (typeof window !== "undefined" ? window : undefined);
  const doc = cfg.doc || (win && win.document);
  const initialSetup = cfg.setup || (doc && inlineSetup(doc));
  if (!win || !doc || !initialSetup) {
    return null;
  }
  let setup = initialSetup;
  const hasBootUrls = !!cfg.bootConfig || cfg.setupUrl != null || cfg.versionUrl != null;
  const setupUrl =
    bootUrl(cfg.setupUrl) || (hasBootUrls ? null : "/s/" + setup.shop_id + ".json");
  const versionUrl =
    bootUrl(cfg.versionUrl) || (hasBootUrls ? null : "/v/" + setup.shop_id + ".json");
  let clockOffset = 0;
  let killed = setup.kill === true;
  let stopped = false;
  let generation = 0;
  const loc = win.location || {};
  let pageType = cfg.pageType || pageTypeOf(doc, loc.pathname);
  if (isPaymentStep(loc.pathname, pageType)) {
    return { stopped: true, reason: "payment_step" };
  }

  ensurePlacementStyles(win, doc);
  const consentCfg = setup.consent || {};
  const signal = readConsent(win, consentCfg.adapters);
  const mode = consentCfg.mode || "aggregate";
  const now = () => Date.now();
  function setupActive(candidate, offset = clockOffset) {
    return validSetup(candidate, setup.shop_id, null, now() + offset);
  }
  function renderable(token = generation) {
    return !stopped && !killed && token === generation && setupActive(setup);
  }
  const device = (win.innerWidth || 1024) < 768 ? "mobile" : "desktop";
  const ga = createGaBridge(win, setup.ga || {});
  const consent = consenting(createConsent(), signal.personal_data_allowed ? "GRANT" : "DENY").state;
  const sessionStorage = cfg.sessionStorage || safeSessionStorage(win);
  const ids = new FirstPartyIdStore(cfg.storage || win.localStorage, {
    nowFn: now,
    sessionStorage,
    win
  }).getOrCreateIds(consent.personalDataAllowed);
  const shield = createStockShield({
    storage: sessionStorage,
    now,
    personalDataAllowed: consent.personalDataAllowed
  });
  const soldOutHere = pageType === "product" ? detectSoldOutProductIds(doc) : [];
  if (soldOutHere.length > 0) {
    shield.suppress(soldOutHere);
  }

  let stage = LIFECYCLE_INITIAL;
  let watcher = null;
  let box = createOutbox();
  let seq = 0;
  const live = [];
  const shown = new Set();
  const counts = loadCapCounts();
  // Placements waiting for the on-demand format chunk, the anchor observers to disconnect on a
  // route change, and the corner cards this page view already dismissed.
  const deferred = [];
  const anchors = [];
  const dismissed = new Set();
  let chunkState = "idle";
  // One attempt per page view: a chunk that failed to load must not be re-fetched on every route.
  let liveTried = false;

  // `navigator.sendBeacon` must be called with `navigator` as its receiver: a detached reference
  // throws "Illegal invocation" in every browser and silently drops the batch.
  const beacon =
    win.navigator && typeof win.navigator.sendBeacon === "function"
      ? win.navigator.sendBeacon.bind(win.navigator)
      : undefined;
  const fetchFn = cfg.fetchFn || (typeof win.fetch === "function" ? win.fetch.bind(win) : undefined);

  /// Reads the consented cap mirror. Without consent the key is deleted, not merely ignored, so a
  /// withdrawn visitor keeps zero device storage and falls back to the in-page `counts`.
  function loadCapCounts() {
    const kept = {};
    try {
      if (!consent.personalDataAllowed) {
        if (sessionStorage) {
          sessionStorage.removeItem(CAP_KEY);
        }
        return kept;
      }
      const at = now();
      const stored = JSON.parse((sessionStorage && sessionStorage.getItem(CAP_KEY)) || "{}");
      for (const li of Object.keys(stored || {})) {
        const entry = stored[li];
        if (entry && entry.n > 0 && entry.exp > at) {
          kept[li] = entry.n;
        }
      }
    } catch (error) {
      return kept;
    }
    return kept;
  }

  /// Mirrors `counts` under the same consent gate; a blocked or full storage never breaks rendering.
  function saveCapCounts() {
    try {
      if (!sessionStorage) {
        return;
      }
      if (!consent.personalDataAllowed) {
        sessionStorage.removeItem(CAP_KEY);
        return;
      }
      const at = now();
      const stored = {};
      for (const li of Object.keys(counts)) {
        stored[li] = { n: counts[li], exp: at + CAP_TTL_MS };
      }
      sessionStorage.setItem(CAP_KEY, JSON.stringify(stored));
    } catch (error) {
      return;
    }
  }

  function flush() {
    const sent = queue(box, "FLUSH_TRIGGER");
    box = sent.state;
    for (const effect of sent.effects) {
      if (effect.type !== "send_batch") {
        continue;
      }
      seq += 1;
      const chunks = splitBatches({
        tenantId: setup.tenant_id,
        shopId: setup.shop_id,
        seqStart: seq,
        droppedN: box.droppedN,
        sdkVersion: SDK_VERSION,
        events: effect.events
      });
      for (const body of chunks) {
        sendPayload(setup.collector || "/v1/e", body, { sendBeacon: beacon, fetchFn });
      }
      // Settle as soon as the batch is dispatched. Leaving the outbox in `Flushing` would make the
      // very next `ENQUEUE` an illegal transition, so a click after the first interval flush would
      // never be measured.
      const settled = queue(box, "SEND_OK");
      if (settled.state) {
        box = settled.state;
      }
    }
  }

  function emit(fields) {
    if (stopped || killed || !setupActive(setup)) {
      return;
    }
    const allowed = consent.personalDataAllowed;
    if (!canSendEvents(mode, allowed ? "Granted" : "Denied")) {
      return;
    }
    const event = buildIncomingEvent(
      Object.assign(
        {
          event_id: uuidV7(now()),
          client_time: new Date().toISOString(),
          page_type: pageType,
          page_path: loc.pathname || "/",
          viewport_w: win.innerWidth | 0,
          traffic_source: "direct",
          consent_state: allowed ? "granted" : signal.consent_state,
          gdpr_applies: signal.gdpr_applies,
          consent_string_status: signal.consent_string_status,
          cmp_id: signal.cmp_id,
          personal_data_allowed: allowed,
          visitor_id: ids.visitor_id,
          session_id: ids.session_id,
          decision_source: "static",
          setup_version: setup.version
        },
        fields
      )
    );
    const enqueued = queue(box, { type: "ENQUEUE", payload: event });
    box = enqueued.state;
    if (enqueued.effects.length > 0) {
      flush();
    }
  }

  /// Decides one placement, taking the live path only when both the placement opted in and the
  /// setup points at an `https:` decision service. Every failure renders the static candidate.
  function start(anchor, placement, token = generation) {
    if (!renderable(token)) {
      return;
    }
    const picked = decidePlacement({
      setup,
      placement,
      context: { pageType, deviceClass: device, personalDataAllowed: consent.personalDataAllowed },
      serverNowMs: now() + clockOffset,
      rng: cfg.rng || Math.random,
      memoryShownIds: shown,
      freqCounts: counts
    });
    if (!picked) {
      return;
    }
    const registry = liveRegistry();
    // Before the chunk loads the opt-in test has to live here too, so a live placement knows to
    // fetch it; afterwards the chunk's own `wanted` is authoritative.
    const live = registry
      ? registry.wanted(setup, placement) === true
      : placement.live === true && /^https:\/\//.test(setup.decision_url || "");
    if (!live) {
      renderPicked(anchor, placement, picked, "static", token);
      return;
    }
    if (!registry) {
      if (!liveTried) {
        loadLive(anchor, placement, token);
        return;
      }
      renderPicked(anchor, placement, picked, "fallback", token);
      return;
    }
    registry.request(
      { win, fetchFn, url: setup.decision_url, body: liveBody(placement) },
      (answer) => {
        renderPicked(
          anchor,
          placement,
          answer ? registry.apply(placement, picked, answer) : picked,
          answer ? "decision" : "fallback",
          token
        );
      }
    );
  }

  /// Renders and measures one already-decided placement; `source` is what every emitted event
  /// reports as `decision_source`.
  function renderPicked(anchor, placement, picked, source, token = generation) {
    if (!renderable(token)) {
      return;
    }
    const impressionId = uuidV7(now());
    const candidate = picked.candidate || {};
    const creative = picked.creative || {};
    shown.add(candidate.li);
    counts[candidate.li] = (counts[candidate.li] || 0) + 1;
    saveCapCounts();

    const fire = (type, extra) =>
      emit(
        Object.assign(
          {
            event_type: type,
            impression_id: impressionId,
            placement_id: placement.id,
            format: placement.format,
            campaign_id: candidate.campaign_id,
            line_item_id: candidate.li,
            creative_id: creative.id,
            sponsor_id: candidate.sponsor_id,
            creative_hash: creative.hash || "",
            propensity: picked.propensity,
            decision_source: source
          },
          extra
        )
      );

    const selection = selectInStockItems(candidate, (productId) => shield.isSuppressed(productId));
    const primary = selection.items[0] || candidate.product || {};
    const shared = {
      doc,
      win,
      slotWidth: anchor.clientWidth || win.innerWidth || 1024,
      origin: loc.origin || "",
      impressionId,
      aspect: placement.aspect,
      sponsor: candidate.sponsor,
      sponsorId: candidate.sponsor_id,
      selection,
      pageType,
      candidate,
      creative,
      suppressed: dismissed.has(placement.id),
      onDismiss: () => {
        dismissed.add(placement.id);
        fire("dismiss");
      },
      isSuppressed: (productId) => shield.isSuppressed(productId)
    };
    const rendered = renderFor(placement.format, shared, candidate, creative, fire);
    if (!rendered || !rendered.element || !renderable(token)) {
      return;
    }
    anchor.appendChild(rendered.element);

    // `createImpression` returns `{ state, effects }`; the click and viewability transitions need
    // the state itself, otherwise every later transition is illegal and clicks are never measured.
    let impression = createImpression(impressionId).state;
    fire("render");
    ga.viewPromotion({
      impressionId,
      campaignId: candidate.campaign_id,
      promotionName: candidate.name || "",
      creativeName: creative.id,
      placementId: placement.id,
      slotIndex: 0
    });

    const stop = observeViewability(rendered.element, {
      impressionId,
      win,
      doc,
      onViewable: () => {
        impression = impress(impression, "VIEWABILITY_MET").state;
        fire("viewable");
      }
    });

    rendered.element.addEventListener("click", () => {
      // Same-tab handoff first: a server 301/302 may strip `#sc=` before the page boots. Both the
      // handoff and the consent gate live in `traffic.js`, so an unconsented or cross-origin click
      // leaves `window.name` untouched.
      captureClickPendingLanding(
        win,
        {
          imp: impressionId,
          cid: candidate.campaign_id,
          lid: candidate.li,
          crid: creative.id,
          spid: candidate.sponsor_id,
          pid: primary.product_id || "",
          slot: 0,
          fmt: placement.format,
          sv: SDK_VERSION
        },
        { href: creative.href || primary.href || "", personalDataAllowed: consent.personalDataAllowed }
      );
      const clicked = impress(impression, "CLICK");
      impression = clicked.state;
      if (clicked.effects.some((effect) => effect.eventType === "click")) {
        fire("click");
        ga.selectPromotion({
          impressionId,
          campaignId: candidate.campaign_id,
          creativeName: creative.id,
          placementId: placement.id,
          slotIndex: 0
        });
      }
    });

    live.push({ impressionId, stop, element: rendered.element });
  }

  // Killing a shop must reclaim the space the theme reserved, not just stop measuring: the wrapper
  // keeps its pre-rendered `min-height` from the `{include}` payload, so the creative is removed and
  // that height is released inline.
  function collapsePlacements() {
    teardown();
    if (typeof doc.querySelectorAll !== "function") {
      return;
    }
    for (const wrapper of doc.querySelectorAll("[data-sc-placement]")) {
      wrapper.style.minHeight = "0";
      wrapper.style.height = "0";
      wrapper.style.overflow = "hidden";
      wrapper.setAttribute("data-sc-killed", "");
    }
  }

  function kill() {
    if (killed || stopped) {
      return;
    }
    killed = true;
    stage = step(stage, "KILL").state;
    collapsePlacements();
  }

  function mount(placement, token = generation) {
    if (
      !renderable(token) ||
      pageType === "checkout" ||
      isPaymentStep((win.location && win.location.pathname) || "", pageType)
    ) {
      return;
    }
    if (LAZY_FORMATS.indexOf(placement.format) !== -1 && !lazyRenderer(win, placement.format)) {
      deferred.push({ placement, token });
      loadFormats(token);
      return;
    }
    const anchor = findAnchor(doc, placement);
    if (anchor) {
      start(anchor, placement, token);
      return;
    }
    const state = place(createPlacement(), "ANCHOR_MISSING").state;
    const observer =
      typeof win.MutationObserver === "function"
        ? new win.MutationObserver(() => {
            if (!renderable(token)) {
              observer.disconnect();
              return;
            }
            const found = findAnchor(doc, placement);
            if (found) {
              observer.disconnect();
              start(found, placement, token);
            }
          })
        : null;
    if (observer) {
      anchors.push(observer);
      observer.observe(doc.documentElement || doc.body, { childList: true, subtree: true });
    }
    win.setTimeout(() => {
      if (!renderable(token)) {
        return;
      }
      if (observer) {
        observer.disconnect();
      }
      if (state.status === "WaitingForAnchor") {
        place(state, "ANCHOR_TIMEOUT");
        emit({ event_type: "error", placement_id: placement.id, format: placement.format });
      }
    }, ANCHOR_WAIT_MS);
  }

  /// Appends one readable chunk once and reports whether it published its registry.
  function loadChunk(url, done) {
    const script = doc.createElement("script");
    script.async = true;
    script.src = url || "";
    script.addEventListener("load", () => done(true));
    script.addEventListener("error", () => done(false));
    (doc.head || doc.documentElement || doc.body).appendChild(script);
  }

  /// Fetches the readable format chunk once, then mounts everything that was waiting for it.
  /// A chunk that never arrives leaves the anchor empty and reports one `error` per waiting
  /// placement, so slot-health monitoring sees a broken chunk instead of silence.
  function loadFormats(token = generation) {
    if (chunkState !== "idle" || !renderable(token)) {
      return;
    }
    chunkState = "loading";
    loadChunk(win.__scFormatChunk, (ok) => {
      if (stopped || killed) {
        return;
      }
      chunkState = ok ? "loaded" : "failed";
      for (const item of deferred.splice(0)) {
        if (ok) {
          mount(item.placement, item.token);
        } else if (renderable(item.token)) {
          emit({
            event_type: "error",
            placement_id: item.placement.id,
            format: item.placement.format
          });
        }
      }
    });
  }

  /// Fetches the optional live-decision chunk once, then re-decides the waiting placement. The
  /// placement renders either way: without the chunk `liveTried` sends `start()` down the static
  /// path, so a failed fetch never leaves a permanently blank slot.
  function loadLive(anchor, placement, token = generation) {
    if (!renderable(token)) {
      return;
    }
    liveTried = true;
    loadChunk(win.__scDecisionChunk, () => {
      start(anchor, placement, token);
    });
  }

  /// The live-decision registry the chunk publishes, once it has loaded.
  function liveRegistry() {
    const registry = win.__scDecision || {};
    return typeof registry.request === "function" ? registry : null;
  }

  /// The `POST /v1/decide` body. `visitor_id` is omitted entirely unless consent permits it.
  function liveBody(placement) {
    const allowed = consent.personalDataAllowed;
    return {
      tenant_id: setup.tenant_id,
      shop_id: setup.shop_id,
      placement_id: placement.id,
      page_type: pageType,
      category: placement.category || null,
      search_term: null,
      device_class: device,
      consent_state: allowed ? "granted" : signal.consent_state,
      personal_data_allowed: allowed,
      visitor_id: allowed ? ids.visitor_id : null
    };
  }

  /// Disconnects every observer and removes every rendered node, so a client-side route change
  /// never leaves a stale placement or a leak behind. The setup document is reused as is.
  function teardown() {
    generation += 1;
    for (const item of live.splice(0)) {
      if (item.stop) {
        item.stop();
      }
      if (item.element && item.element.parentNode) {
        item.element.parentNode.removeChild(item.element);
      }
    }
    for (const observer of anchors.splice(0)) {
      observer.disconnect();
    }
    deferred.length = 0;
    shown.clear();
    // `counts` survives the route change: a v1 cap that forgot every render on the next navigation
    // would cap nothing at all. `saveCapCounts` wipes the mirror instead when consent is denied.
    saveCapCounts();
  }

  function remount() {
    teardown();
    if (stopped || killed || !setupActive(setup)) {
      return;
    }
    const pathname = (win.location && win.location.pathname) || "";
    pageType = pageTypeOf(doc, pathname);
    // PCI DSS v4.0: a client-side route into a payment step must leave zero placements behind,
    // whatever page type the URL resolves to.
    if (isPaymentStep(pathname, pageType)) {
      return;
    }
    for (const placement of setup.placements || []) {
      mount(placement, generation);
    }
  }

  function applySetup(next, version, offset) {
    if (
      stopped ||
      killed ||
      !next ||
      version <= setup.version ||
      next.version !== version
    ) {
      return false;
    }
    stage = step(stage, "VERSION_NEWER").state;
    teardown();
    setup = next;
    clockOffset = offset || 0;
    stage = step(stage, "SETUP_APPLIED").state;
    remount();
    return true;
  }

  /// Wraps `pushState`/`replaceState` once per window and listens to `popstate`, so a single-page
  /// store re-decides its placements on every route change without a reload.
  function watchNavigation() {
    if (win.__scNav) {
      return;
    }
    win.__scNav = true;
    const history = win.history || {};
    const wrap = (name) => {
      const original = history[name];
      if (typeof original === "function") {
        history[name] = function () {
          original.apply(this, arguments);
          remount();
        };
      }
    };
    wrap("pushState");
    wrap("replaceState");
    win.addEventListener("popstate", remount);
  }

  definePlacementElement(win, doc, (element, host) => {
    const id = element.getAttribute("data-placement");
    const match = (setup.placements || []).filter((item) => String(item.id) === String(id))[0];
    if (match) {
      start(host, match);
    }
  }, { stockShield: shield });

  watchNavigation();
  for (const placement of setup.placements || []) {
    mount(placement);
  }

  const landing = consumeLandingContext(win, {
    now,
    personalDataAllowed: consent.personalDataAllowed
  });
  if (landing) {
    const recovered = {
      impression_id: landing.impression_id,
      campaign_id: landing.campaign_id,
      line_item_id: landing.line_item_id,
      creative_id: landing.creative_id,
      sponsor_id: landing.sponsor_id,
      product_id: landing.product_id,
      format: landing.format
    };
    emit(Object.assign({ event_type: "landing" }, recovered));
    const deadProduct =
      landing.product_id && shield.isSuppressed(landing.product_id)
        ? landing.product_id
        : soldOutHere[0];
    if (deadProduct) {
      emit(Object.assign({ event_type: "error" }, recovered, { product_id: deadProduct }));
    }
  }

  stage = step(stage, "SCRIPT_LOADED").state;
  stage = step(stage, killed ? "KILL" : "SETUP_VALID").state;
  if (killed) {
    collapsePlacements();
  }

  watcher = createVersionWatcher({
    shopId: setup.shop_id,
    currentVersion: setup.version,
    versionUrl: killed ? null : versionUrl,
    setupUrl,
    win,
    doc,
    fetchFn,
    onKill: (offset) => {
      clockOffset = offset || 0;
      kill();
    },
    onNewVersion: (version, offset, next) => applySetup(next, version, offset),
    onBfcacheRestore: () => {
      stage = step(stage, "PAGE_SHOW_PERSISTED").state;
    }
  });

  win.setInterval(flush, EVENT_FLUSH_INTERVAL_MS);
  doc.addEventListener("visibilitychange", () => {
    if (doc.visibilityState === "hidden") {
      flush();
    }
  });
  win.addEventListener("pagehide", flush);

  return {
    lifecycle: () => stage,
    consent,
    flush,
    remount,
    stop: () => {
      if (stopped) {
        return;
      }
      stopped = true;
      if (watcher) {
        watcher.stop();
      }
      teardown();
    }
  };
}

/// Boots from a `#sc-boot` config: one bounded CDN request for the setup document, then the normal
/// boot. A slow, missing or malformed setup boots nothing, so the merchant's page is never blocked
/// and no placement is ever rendered from a half-known setup.
function bootFromConfig(scope, root, config, setupUrl, versionUrl) {
  const fetchFn = typeof scope.fetch === "function" ? scope.fetch.bind(scope) : null;
  let timer = 0;
  let stopped = false;
  let settled = false;
  let instance = null;
  const finish = (setup) => {
    if (settled) {
      return;
    }
    settled = true;
    if (timer) {
      scope.clearTimeout(timer);
    }
    if (!stopped && validSetup(setup, config.shop_id, null, Date.now())) {
      instance = boot({
        win: scope,
        doc: root,
        setup,
        setupUrl,
        versionUrl,
        bootConfig: true
      });
    }
  };
  timer = scope.setTimeout(() => finish(null), BOOT_FETCH_TIMEOUT_MS);
  if (fetchFn) {
    try {
      fetchFn(setupUrl)
        .then(
          (response) =>
            response && response.ok !== false && typeof response.json === "function"
              ? response.json()
              : null,
          () => null
        )
        .then(finish, () => finish(null));
    } catch (error) {
      finish(null);
    }
  } else {
    finish(null);
  }
  return {
    config,
    booted: () => instance,
    stop: () => {
      stopped = true;
      if (instance) {
        instance.stop();
      }
    }
  };
}

export function autoBoot(win, doc) {
  const scope = win || (typeof window !== "undefined" ? window : undefined);
  const root = doc || (scope && scope.document);
  if (!scope || !root) {
    return null;
  }
  scope.__scBoot = boot;
  const inline = inlineSetup(root);
  const config = bootConfig(root);
  if (inline) {
    return boot({
      win: scope,
      doc: root,
      setup: inline,
      bootConfig: !!config,
      setupUrl: config ? bootUrl(config.setup_url) : null,
      versionUrl: config ? bootUrl(config.version_url) : null
    });
  }
  if (!config) {
    return boot({ win: scope, doc: root });
  }
  const setupUrl = bootUrl(config.setup_url);
  if (!setupUrl) {
    return null;
  }
  return bootFromConfig(scope, root, config, setupUrl, bootUrl(config.version_url));
}
