// `#sc-boot` bootstrap (brief 09q): Shoptet's `/api/template-include` carries only a compact config,
// so the setup document is fetched from the CDN under a bounded timeout. The inline `#sc-setup`
// document every existing shop and every local fixture uses keeps working with no network at all.

import test from "node:test";
import assert from "node:assert/strict";

import { autoBoot } from "../src/entry.js";
import { BOOT_FETCH_TIMEOUT_MS, VERSION_RECHECK_MS } from "../src/constants.js";

const SETUP_URL = "https://cdn.merchant.example.eu/s/41.json";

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
      (this.listeners[type] = this.listeners[type] || []).push(fn);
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
    getItem: (key) => (Object.prototype.hasOwnProperty.call(store, key) ? store[key] : null),
    setItem: (key, value) => {
      store[key] = String(value);
    },
    removeItem: (key) => {
      delete store[key];
    }
  };
}

function harness(nodes) {
  const head = element("head");
  const documentElement = element("html");
  const doc = {
    body: {
      getAttribute: () => null,
      appendChild: (child) => head.appendChild(child)
    },
    head,
    documentElement,
    visibilityState: "visible",
    createElement: (tag) => element(tag),
    createTextNode: (text) => ({
      nodeType: 3,
      textContent: String(text),
      children: [],
      attributes: {}
    }),
    getElementById: (id) =>
      Object.prototype.hasOwnProperty.call(nodes || {}, id) ? { textContent: nodes[id] } : null,
    querySelector: () => null,
    querySelectorAll: () => [],
    addEventListener(type, fn) {
      (doc.listeners[type] = doc.listeners[type] || []).push(fn);
    },
    removeEventListener() {},
    listeners: {}
  };
  const timers = [];
  const intervals = [];
  const win = {
    document: doc,
    location: { origin: "https://shop.example.cz", pathname: "/", search: "", hash: "" },
    history: {
      pushState() {},
      replaceState() {}
    },
    innerWidth: 1440,
    name: "",
    navigator: {},
    localStorage: memoryStorage(),
    sessionStorage: memoryStorage(),
    setTimeout: (fn, ms) => {
      timers.push({ fn, ms });
      return timers.length;
    },
    clearTimeout() {},
    setInterval: (fn, ms) => {
      intervals.push({ fn, ms });
      return intervals.length;
    },
    clearInterval() {},
    addEventListener(type, fn) {
      (win.listeners[type] = win.listeners[type] || []).push(fn);
    },
    removeEventListener() {},
    listeners: {}
  };
  return { win, doc, head, timers, intervals };
}

function setup() {
  return {
    tenant_id: 9,
    shop_id: 41,
    version: 7,
    kill: false,
    consent: { mode: "aggregate", adapters: [] },
    placements: []
  };
}

function settle() {
  return new Promise((resolve) => setImmediate(resolve));
}

test("a #sc-boot page fetches the CDN setup once and boots from it", async () => {
  const h = harness({
    "sc-boot": JSON.stringify({
      schema: 3,
      shop_id: 41,
      setup_url: SETUP_URL,
      version_url: "https://cdn.merchant.example.eu/v/41.json"
    })
  });
  const fetched = [];
  h.win.fetch = async (url) => {
    fetched.push(url);
    return { ok: true, json: async () => setup() };
  };

  const handle = autoBoot(h.win, h.doc);
  assert.equal(handle.config.setup_url, SETUP_URL, "the config is exposed for diagnostics");
  await settle();

  assert.deepEqual(fetched, [SETUP_URL], "exactly one setup request, no inline setup");
  const instance = handle.booted();
  assert.ok(instance, "the fetched setup boots the SDK");
  assert.equal(instance.lifecycle(), "Ready");
  instance.stop();
});

test("an inline #sc-setup page still boots without any network request", () => {
  const h = harness({ "sc-setup": JSON.stringify(setup()) });
  let calls = 0;
  h.win.fetch = async () => {
    calls += 1;
    return { ok: true, json: async () => null };
  };

  const instance = autoBoot(h.win, h.doc);
  assert.equal(calls, 0, "the inline document needs no fetch");
  assert.equal(instance.lifecycle(), "Ready");
  instance.stop();
});

test("a failed setup fetch boots nothing and leaves the page untouched", async () => {
  const h = harness({ "sc-boot": JSON.stringify({ setup_url: SETUP_URL }) });
  h.win.fetch = async () => {
    throw new Error("the CDN is unreachable");
  };

  const handle = autoBoot(h.win, h.doc);
  await settle();

  assert.equal(handle.booted(), null);
  assert.equal(h.head.children.length, 0, "no style or script is injected");
});

test("a slow setup fetch gives up at the 1,500 ms budget", () => {
  const h = harness({ "sc-boot": JSON.stringify({ setup_url: SETUP_URL }) });
  h.win.fetch = () => new Promise(() => {});

  const handle = autoBoot(h.win, h.doc);
  const timer = h.timers.filter((entry) => entry.ms === BOOT_FETCH_TIMEOUT_MS)[0];
  assert.ok(timer, "the fetch is bounded by its own timeout");
  timer.fn();

  assert.equal(handle.booted(), null);
  assert.equal(h.head.children.length, 0);
});

test("a malformed or empty #sc-boot config is ignored instead of throwing", () => {
  const broken = harness({ "sc-boot": "{not json" });
  let calls = 0;
  broken.win.fetch = async () => {
    calls += 1;
    return { ok: true, json: async () => setup() };
  };
  assert.equal(autoBoot(broken.win, broken.doc), null);
  assert.equal(calls, 0);

  const empty = harness({ "sc-boot": JSON.stringify({ shop_id: 41 }) });
  empty.win.fetch = async () => {
    calls += 1;
    return { ok: true, json: async () => setup() };
  };
  assert.equal(autoBoot(empty.win, empty.doc), null, "a config without setup_url boots nothing");
  assert.equal(calls, 0);
});

test("stop() before the setup arrives cancels the boot", async () => {
  const h = harness({ "sc-boot": JSON.stringify({ setup_url: SETUP_URL }) });
  let resolveFetch = null;
  h.win.fetch = () =>
    new Promise((resolve) => {
      resolveFetch = resolve;
    });

  const handle = autoBoot(h.win, h.doc);
  handle.stop();
  resolveFetch({ ok: true, json: async () => setup() });
  await settle();

  assert.equal(handle.booted(), null);
  assert.equal(h.head.children.length, 0);
});

test("a cross-origin #sc-boot polls its validated CDN version_url", async () => {
  const versionUrl = "https://cdn.merchant.example.eu/v/41.json";
  const h = harness({
    "sc-boot": JSON.stringify({ shop_id: 41, setup_url: SETUP_URL, version_url: versionUrl })
  });
  const fetched = [];
  h.win.fetch = async (url) => {
    fetched.push(url);
    return {
      ok: true,
      json: async () =>
        url === SETUP_URL ? setup() : { shop_id: 41, version: 7, kill: false }
    };
  };

  const handle = autoBoot(h.win, h.doc);
  await settle();
  const poll = h.intervals.find((entry) => entry.ms === VERSION_RECHECK_MS);
  assert.ok(poll);
  poll.fn();
  await settle();

  assert.deepEqual(fetched, [SETUP_URL, versionUrl]);
  handle.booted().stop();
});

test("a #sc-boot without a valid version_url never falls back to the merchant origin", async () => {
  const h = harness({ "sc-boot": JSON.stringify({ setup_url: SETUP_URL }) });
  const fetched = [];
  h.win.fetch = async (url) => {
    fetched.push(url);
    return { ok: true, json: async () => setup() };
  };

  const handle = autoBoot(h.win, h.doc);
  await settle();
  h.intervals.find((entry) => entry.ms === VERSION_RECHECK_MS).fn();
  await settle();

  assert.deepEqual(fetched, [SETUP_URL]);
  handle.booted().stop();
});

test("legacy inline setup retains its same-origin version fallback", async () => {
  const h = harness({ "sc-setup": JSON.stringify(setup()) });
  const fetched = [];
  h.win.fetch = async (url) => {
    fetched.push(url);
    return { ok: true, json: async () => ({ shop_id: 41, version: 7, kill: false }) };
  };

  const instance = autoBoot(h.win, h.doc);
  assert.equal(fetched.length, 0);
  h.intervals.find((entry) => entry.ms === VERSION_RECHECK_MS).fn();
  await settle();

  assert.deepEqual(fetched, ["/v/41.json"]);
  instance.stop();
});
