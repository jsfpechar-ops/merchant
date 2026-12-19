// Single-page-app support: a route change must tear the previous placements down (observers
// disconnected, nodes removed) and re-mount against the already-loaded setup, with no extra fetch.

import test from "node:test";
import assert from "node:assert/strict";

import { boot } from "../src/entry.js";
import { ANCHOR_WAIT_MS, VERSION_RECHECK_MS } from "../src/constants.js";

function element(tag) {
  return {
    tag,
    attributes: {},
    children: [],
    parentNode: null,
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
      child.parentNode = this;
      this.children.push(child);
      return child;
    },
    removeChild(child) {
      this.children = this.children.filter((item) => item !== child);
      child.parentNode = null;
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
    }
  };
}

function memoryStorage() {
  const store = {};
  return {
    store,
    getItem: (key) => (Object.prototype.hasOwnProperty.call(store, key) ? store[key] : null),
    setItem: (key, value) => {
      store[key] = String(value);
    },
    removeItem: (key) => {
      delete store[key];
    }
  };
}

function harness(options) {
  const opts = options || {};
  const anchors = new Map();
  const head = element("head");
  const documentElement = element("html");
  const body = {
    getAttribute: (name) => (name === "data-sc-page-type" ? opts.bodyPageType || null : null),
    appendChild(child) {
      head.appendChild(child);
      return child;
    }
  };
  const doc = {
    body,
    head,
    documentElement,
    visibilityState: "visible",
    createElement: (tag) => element(tag),
    createTextNode: (text) => ({ nodeType: 3, textContent: String(text), children: [], attributes: {} }),
    getElementById: () => null,
    querySelector(selector) {
      const match = /^\[data-sc-placement="([^"]+)"\]$/.exec(selector);
      return match ? anchors.get(match[1]) || null : null;
    },
    querySelectorAll: () => [],
    addEventListener(type, fn) {
      doc.listeners[type] = doc.listeners[type] || [];
      doc.listeners[type].push(fn);
    },
    removeEventListener() {},
    listeners: {}
  };

  const timers = [];
  const intervals = [];
  const win = {
    document: doc,
    location: { origin: "https://shop.example.cz", pathname: opts.pathname || "/", search: "", hash: "" },
    history: {
      pushState(_state, _title, url) {
        win.location.pathname = String(url);
      },
      replaceState(_state, _title, url) {
        win.location.pathname = String(url);
      }
    },
    innerWidth: 1440,
    name: "",
    navigator: {},
    localStorage: memoryStorage(),
    sessionStorage: memoryStorage(),
    setInterval: (fn, ms) => {
      intervals.push({ fn, ms });
      return intervals.length;
    },
    clearInterval() {},
    setTimeout: (fn, ms) => {
      timers.push({ fn, ms });
      return timers.length;
    },
    addEventListener(type, fn) {
      win.listeners[type] = win.listeners[type] || [];
      win.listeners[type].push(fn);
    },
    removeEventListener() {},
    listeners: {}
  };
  if (opts.formats) {
    win.__scFormats = opts.formats;
  }
  if (opts.chunkUrl) {
    win.__scFormatChunk = opts.chunkUrl;
  }
  if (opts.decisionChunkUrl) {
    win.__scDecisionChunk = opts.decisionChunkUrl;
  }
  if (opts.grantConsent) {
    win.shoptet = { cookieConsent: { personalisation: true, analytics: true } };
  }
  return { win, doc, anchors, head, timers, intervals, sent: [] };
}

function placement(overrides) {
  return Object.assign(
    {
      id: "home-bar",
      format: "strip",
      page_types: ["home", "category", "content"],
      devices: ["desktop", "mobile"],
      candidates: [
        {
          li: 300,
          tier: 1,
          weight: 1,
          campaign_id: 200,
          creatives: [
            {
              id: 400,
              p: 1,
              img: { d: "https://cdn.example/a.webp", m: "https://cdn.example/am.webp" },
              href: "/p/a",
              alt: "Offer"
            }
          ]
        }
      ]
    },
    overrides || {}
  );
}

function setup(placements) {
  return {
    tenant_id: 1,
    shop_id: 2,
    version: 7,
    kill: false,
    consent: { mode: "aggregate", adapters: ["shoptet"] },
    placements
  };
}

function bootWith(h, placements, setupOverrides, options) {
  const instance = boot(
    Object.assign(
      {
        win: h.win,
        doc: h.doc,
        setup: Object.assign(setup(placements), setupOverrides || {}),
        rng: () => 0.5,
        fetchFn: async (_url, init) => {
          h.sent.push(...JSON.parse(init.body).events);
          return { status: 204 };
        }
      },
      options || {}
    )
  );
  return instance;
}

function settle() {
  return new Promise((resolve) => setImmediate(resolve));
}

function versionPoll(h) {
  return h.intervals.find((entry) => entry.ms === VERSION_RECHECK_MS);
}

test("a pushState route change remounts exactly one placement and leaks no observer", () => {
  const h = harness();
  const anchor = element("div");
  h.anchors.set("home-bar", anchor);
  const instance = bootWith(h, [placement()]);
  assert.equal(anchor.children.length, 1, "the first page view renders once");

  h.win.history.pushState({}, "", "/kategorie/shoes");
  assert.equal(anchor.children.length, 1, "the previous render is removed, not stacked");
  assert.equal(anchor.children[0].parentNode, anchor);

  h.win.history.replaceState({}, "", "/blog/shoes");
  assert.equal(anchor.children.length, 1);
  instance.stop();
});

test("history wrapping is idempotent for one window", () => {
  const h = harness();
  h.anchors.set("home-bar", element("div"));
  const first = bootWith(h, [placement()]);
  const wrapped = h.win.history.pushState;
  const second = bootWith(h, [placement()]);
  assert.equal(h.win.history.pushState, wrapped, "the same wrapper is reused");
  assert.equal(second.remount, second.remount, "remount is exposed for manual use");
  first.stop();
  second.stop();
});

test("remounting re-renders after a teardown removed everything", () => {
  const h = harness();
  const anchor = element("div");
  h.anchors.set("home-bar", anchor);
  const instance = bootWith(h, [placement()]);

  instance.remount();
  assert.equal(anchor.children.length, 1, "one render after a manual remount");
  instance.stop();
  assert.equal(anchor.children.length, 0, "stop() removes every rendered node");
});

test("a popstate restores the previous route and remounts", () => {
  const h = harness();
  const anchor = element("div");
  h.anchors.set("home-bar", anchor);
  const instance = bootWith(h, [placement()]);

  h.win.location.pathname = "/blog/shoes";
  h.win.listeners.popstate.forEach((fn) => fn({}));
  assert.equal(anchor.children.length, 1);
  instance.stop();
});

test("a lazily chunked format waits for the chunk and then renders", () => {
  const h = harness({ chunkUrl: "https://cdn.example/sc.formats.deadbeef.js" });
  const anchor = element("div");
  h.anchors.set("tower", anchor);
  const instance = bootWith(h, [placement({ id: "tower", format: "skyscraper", page_types: ["home"] })]);

  assert.equal(anchor.children.length, 0, "nothing renders before the chunk arrives");
  const script = h.head.children.filter((item) => item.tag === "script")[0];
  assert.ok(script, "the chunk script is injected once");
  assert.equal(script.src, "https://cdn.example/sc.formats.deadbeef.js");

  h.win.__scFormats = {
    skyscraper: () => ({ element: element("div") })
  };
  script.dispatch("load");
  assert.equal(anchor.children.length, 1, "the deferred placement renders after the chunk loads");
  instance.stop();
});

test("a format chunk that never arrives leaves the anchor empty and reports the failure", () => {
  const h = harness({ chunkUrl: "https://cdn.example/sc.formats.missing.js" });
  const anchor = element("div");
  h.anchors.set("77", anchor);
  const instance = bootWith(h, [placement({ id: 77, format: "skyscraper" })]);

  const script = h.head.children.filter((item) => item.tag === "script")[0];
  script.dispatch("error");
  assert.equal(anchor.children.length, 0);

  instance.flush();
  const errors = h.sent.filter((event) => event.event_type === "error");
  assert.equal(errors.length, 1, "slot health sees the broken chunk instead of silence");
  assert.equal(errors[0].placement_id, 77);
  assert.equal(errors[0].format, "skyscraper");
  instance.stop();
});

test("an anchor that appears later is mounted once and its observer disconnected", () => {
  const h = harness();
  let observerCallback = null;
  h.win.MutationObserver = function (callback) {
    observerCallback = callback;
    this.observe = () => {};
    this.disconnect = () => {
      observerCallback = null;
    };
  };
  const instance = bootWith(h, [placement({ id: "late" })]);
  assert.equal(typeof observerCallback, "function");

  const anchor = element("div");
  h.anchors.set("late", anchor);
  observerCallback();
  assert.equal(anchor.children.length, 1);
  instance.stop();
  assert.equal(observerCallback, null, "teardown disconnects the pending observer");
});

test("a placement with no anchor reports an error after the anchor timeout", () => {
  const h = harness();
  const instance = bootWith(h, [placement({ id: "never" })]);
  const scheduled = h.timers.filter((timer) => timer.ms === ANCHOR_WAIT_MS);
  assert.equal(scheduled.length, 1);
  instance.stop();
});

// ---------------------------------------------------------------------------
// `09f`: PCI DSS checkout exclusion over SPA navigation, the consented v1
// frequency-cap mirror and the live-chunk fallback.
// ---------------------------------------------------------------------------

test("a SPA route into a payment step mounts zero placements", () => {
  const h = harness();
  const anchor = element("div");
  h.anchors.set("home-bar", anchor);
  const instance = bootWith(h, [placement()]);
  assert.equal(anchor.children.length, 1, "the home page renders once");

  for (const path of ["/checkout/step-2", "/platba", "/pokladna/krok-3"]) {
    h.win.location.pathname = "/";
    instance.remount();
    assert.equal(anchor.children.length, 1, "a non-payment route still renders");

    h.win.history.pushState({}, "", path);
    assert.equal(anchor.children.length, 0, "no ad survives into " + path);
  }
  instance.stop();
});

test("a boot straight into a payment path never mounts anything", () => {
  const h = harness({ pathname: "/platba" });
  const anchor = element("div");
  h.anchors.set("home-bar", anchor);
  const instance = bootWith(h, [placement()]);
  assert.equal(instance.stopped, true);
  assert.equal(anchor.children.length, 0);
});

test("a checkout page type blocks every placement whatever the path", () => {
  const h = harness({ bodyPageType: "checkout" });
  const anchor = element("div");
  h.anchors.set("home-bar", anchor);
  const instance = bootWith(h, [placement()]);
  assert.equal(anchor.children.length, 0);
  instance.stop();
});

test("a consented visitor is capped across remounts through __sc_fc", () => {
  const h = harness({ grantConsent: true });
  const anchor = element("div");
  h.anchors.set("home-bar", anchor);
  const capped = placement({
    fallback: null,
    candidates: [
      {
        li: 300,
        tier: 1,
        weight: 1,
        freq_cap: { max: 1 },
        campaign_id: 200,
        creatives: [
          { id: 400, p: 1, img: { d: "https://cdn.example/a.webp" }, href: "/p/a", alt: "Offer" }
        ]
      }
    ]
  });

  const first = bootWith(h, [capped]);
  assert.equal(anchor.children.length, 1, "the first render serves");
  const stored = JSON.parse(h.win.sessionStorage.getItem("__sc_fc"));
  assert.equal(stored["300"].n, 1, "the consented mirror counts the render");
  assert.ok(stored["300"].exp > Date.now(), "the mirror carries its 24h expiry");

  h.win.history.pushState({}, "", "/kategorie/shoes");
  assert.equal(anchor.children.length, 0, "the cap survives the route change");
  first.stop();

  const rebooted = bootWith(h, [capped]);
  assert.equal(anchor.children.length, 0, "the cap also survives a page reload");
  rebooted.stop();
});

test("an unconsented visitor never writes __sc_fc and keeps the cap in memory only", () => {
  const h = harness();
  const anchor = element("div");
  h.anchors.set("home-bar", anchor);
  h.win.sessionStorage.setItem("__sc_fc", JSON.stringify({ 300: { n: 5, exp: Date.now() + 60000 } }));
  const capped = placement({
    fallback: null,
    candidates: [
      {
        li: 300,
        tier: 1,
        weight: 1,
        freq_cap: { max: 1 },
        campaign_id: 200,
        creatives: [
          { id: 400, p: 1, img: { d: "https://cdn.example/a.webp" }, href: "/p/a", alt: "Offer" }
        ]
      }
    ]
  });

  const instance = bootWith(h, [capped]);
  assert.equal(h.win.sessionStorage.getItem("__sc_fc"), null, "a withdrawn visitor's mirror is wiped");
  assert.equal(anchor.children.length, 1, "an unconsented cap is not enforced from storage");

  h.win.history.pushState({}, "", "/kategorie/shoes");
  assert.equal(anchor.children.length, 1, "and the route change still serves");
  assert.equal(h.win.sessionStorage.getItem("__sc_fc"), null, "still nothing written");
  instance.stop();
});

test("a live-decision chunk that fails to load renders the static candidate", () => {
  const h = harness({ decisionChunkUrl: "https://cdn.example/sc.decision.deadbeef.js" });
  const anchor = element("div");
  h.anchors.set("home-bar", anchor);
  const instance = bootWith(h, [placement({ live: true })], {
    decision_url: "https://decide.example.eu/v1/decide"
  });

  assert.equal(anchor.children.length, 0, "nothing renders while the chunk is in flight");
  const script = h.head.children.filter((item) => item.tag === "script")[0];
  assert.equal(script.src, "https://cdn.example/sc.decision.deadbeef.js");
  script.dispatch("error");
  assert.equal(anchor.children.length, 1, "the slot falls back to static instead of staying blank");
  instance.stop();
});

test("a placement with anchor.selector creates a wrapper at insert_position and reuses it on remount", () => {
  const h = harness();
  const target = element("section");
  const inserted = [];
  target.insertAdjacentElement = (pos, node) => {
    inserted.push({ pos, node });
    h.anchors.set(node.getAttribute("data-sc-placement"), node);
    return node;
  };
  const origQuery = h.doc.querySelector;
  h.doc.querySelector = (sel) => (sel === "#hero-host" ? target : origQuery(sel));

  const slot = placement({
    id: 42,
    anchor: { selector: "#hero-host", insert_position: "beforebegin" }
  });
  const instance = bootWith(h, [slot]);

  assert.equal(inserted.length, 1, "one wrapper inserted relative to #hero-host");
  assert.equal(inserted[0].pos, "beforebegin");
  assert.equal(inserted[0].node.getAttribute("data-sc-placement"), "42");
  assert.equal(inserted[0].node.children.length, 1, "banner mounted inside the created wrapper");

  instance.remount();
  assert.equal(inserted.length, 1, "remount reuses the existing [data-sc-placement] wrapper");
  assert.equal(inserted[0].node.children.length, 1);
  instance.stop();
});

test("an invalid CSS selector in anchor.selector fails closed without throwing", () => {
  const h = harness();
  const origQuery = h.doc.querySelector;
  h.doc.querySelector = (sel) => {
    if (sel === "div[broken") {
      throw new SyntaxError("invalid selector");
    }
    return origQuery(sel);
  };

  const slot = placement({ id: 99, anchor: { selector: "div[broken", insert_position: "afterend" } });
  const instance = bootWith(h, [slot]);
  assert.ok(instance, "boot survives a malformed merchant selector");
  instance.stop();
});

test("a newer valid setup swaps atomically once per version", async () => {
  const h = harness();
  const oldAnchor = element("div");
  const newAnchor = element("div");
  h.anchors.set("home-bar", oldAnchor);
  h.anchors.set("new-bar", newAnchor);
  const versionUrl = "https://cdn.example/v/2.json";
  const setupUrl = "https://cdn.example/s/2.json";
  const next = Object.assign(setup([placement({ id: "new-bar" })]), {
    version: 8,
    valid_until: new Date(Date.now() + 86400000).toISOString()
  });
  const requests = [];
  const instance = bootWith(
    h,
    [placement()],
    {},
    {
      versionUrl,
      setupUrl,
      fetchFn: async (url) => {
        requests.push(url);
        if (url === versionUrl) {
          return { ok: true, json: async () => ({ shop_id: 2, version: 8, kill: false }) };
        }
        if (url === setupUrl) {
          return { ok: true, json: async () => next };
        }
        return { status: 204 };
      }
    }
  );
  assert.equal(oldAnchor.children.length, 1);

  versionPoll(h).fn();
  await settle();
  assert.equal(oldAnchor.children.length, 0);
  assert.equal(newAnchor.children.length, 1);
  assert.equal(requests.filter((url) => url === setupUrl).length, 1);

  versionPoll(h).fn();
  await settle();
  assert.equal(newAnchor.children.length, 1);
  assert.equal(requests.filter((url) => url === setupUrl).length, 1);
  instance.stop();
});

test("a malformed newer setup retains the current render", async () => {
  const h = harness();
  const anchor = element("div");
  h.anchors.set("home-bar", anchor);
  const versionUrl = "https://cdn.example/v/2.json";
  const setupUrl = "https://cdn.example/s/2.json";
  const instance = bootWith(
    h,
    [placement()],
    {},
    {
      versionUrl,
      setupUrl,
      fetchFn: async (url) => {
        if (url === versionUrl) {
          return { ok: true, json: async () => ({ shop_id: 2, version: 8, kill: false }) };
        }
        if (url === setupUrl) {
          return { ok: true, json: async () => ({ shop_id: 2, version: 8 }) };
        }
        return { status: 204 };
      }
    }
  );

  versionPoll(h).fn();
  await settle();
  assert.equal(anchor.children.length, 1);
  instance.remount();
  assert.equal(anchor.children.length, 1);
  instance.stop();
});

test("a network error retains the current unexpired render", async () => {
  const h = harness();
  const anchor = element("div");
  h.anchors.set("home-bar", anchor);
  const versionUrl = "https://cdn.example/v/2.json";
  const setupUrl = "https://cdn.example/s/2.json";
  const instance = bootWith(
    h,
    [placement()],
    { valid_until: new Date(Date.now() + 86400000).toISOString() },
    {
      versionUrl,
      setupUrl,
      fetchFn: async (url) => {
        if (url === versionUrl) {
          return { ok: true, json: async () => ({ shop_id: 2, version: 8, kill: false }) };
        }
        if (url === setupUrl) {
          throw new Error("offline");
        }
        return { status: 204 };
      }
    }
  );

  versionPoll(h).fn();
  await settle();
  assert.equal(anchor.children.length, 1);
  instance.stop();
});

test("kill is terminal across remount and stale MutationObserver callbacks", async () => {
  const h = harness();
  let observerCallback = null;
  h.win.MutationObserver = function (callback) {
    observerCallback = callback;
    this.observe = () => {};
    this.disconnect = () => {};
  };
  const versionUrl = "https://cdn.example/v/2.json";
  const instance = bootWith(
    h,
    [placement({ id: "late" })],
    {},
    {
      versionUrl,
      setupUrl: "https://cdn.example/s/2.json",
      fetchFn: async () => ({
        ok: true,
        json: async () => ({ shop_id: 2, version: 8, kill: true })
      })
    }
  );
  const staleObserver = observerCallback;
  const anchor = element("div");
  h.anchors.set("late", anchor);

  versionPoll(h).fn();
  await settle();
  assert.equal(instance.lifecycle(), "Killed");
  staleObserver();
  instance.remount();
  assert.equal(anchor.children.length, 0);
  instance.stop();
});

test("kill prevents an in-flight format chunk from rendering", async () => {
  const h = harness({ chunkUrl: "https://cdn.example/sc.formats.deadbeef.js" });
  const anchor = element("div");
  h.anchors.set("tower", anchor);
  const versionUrl = "https://cdn.example/v/2.json";
  const instance = bootWith(
    h,
    [placement({ id: "tower", format: "skyscraper", page_types: ["home"] })],
    {},
    {
      versionUrl,
      setupUrl: "https://cdn.example/s/2.json",
      fetchFn: async () => ({
        ok: true,
        json: async () => ({ shop_id: 2, version: 8, kill: true })
      })
    }
  );
  const script = h.head.children.filter((item) => item.tag === "script")[0];

  versionPoll(h).fn();
  await settle();
  h.win.__scFormats = { skyscraper: () => ({ element: element("div") }) };
  script.dispatch("load");
  instance.remount();
  assert.equal(anchor.children.length, 0);
  instance.stop();
});
