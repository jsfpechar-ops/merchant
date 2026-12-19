import test from "node:test";
import assert from "node:assert/strict";

import { createVersionWatcher } from "../src/version-check.js";
import { VERSION_RECHECK_MS } from "../src/constants.js";

function fakeHost(state) {
  const listeners = {};
  return {
    visibilityState: state || "visible",
    addEventListener(type, fn) {
      listeners[type] = listeners[type] || [];
      listeners[type].push(fn);
    },
    removeEventListener(type, fn) {
      listeners[type] = (listeners[type] || []).filter((item) => item !== fn);
    },
    dispatch(type, event) {
      (listeners[type] || []).slice().forEach((fn) => fn(event));
    },
    listenerCount() {
      return Object.keys(listeners).reduce((total, key) => total + listeners[key].length, 0);
    }
  };
}

function harness(responses) {
  const win = fakeHost();
  const doc = fakeHost();
  let now = Date.parse("2026-12-14T12:00:00.000Z");
  let fetches = 0;
  const fetchFn = async () => {
    const next = responses[fetches] || responses[responses.length - 1];
    fetches += 1;
    if (next instanceof Error) {
      throw next;
    }
    return {
      json: async () => next.payload,
      headers: { get: (name) => (name === "date" ? next.date || null : null) }
    };
  };
  return {
    win,
    doc,
    fetchFn,
    nowFn: () => now,
    advance(ms) {
      now += ms;
    },
    fetches: () => fetches
  };
}

const BASE = {
  versionUrl: "https://cdn.example/v/2.json",
  currentVersion: 1842,
  setIntervalFn: () => 1,
  clearIntervalFn: () => {}
};

test("a kill flag invokes onKill immediately", async () => {
  const h = harness([{ payload: { shop_id: 2, version: 1842, kill: true, server_time: "2026-12-14T12:00:00Z" } }]);
  const kills = [];
  const watcher = createVersionWatcher(
    Object.assign({}, BASE, {
      fetchFn: h.fetchFn,
      nowFn: h.nowFn,
      win: h.win,
      doc: h.doc,
      onKill: () => kills.push(true)
    })
  );
  await watcher.checkNow();
  assert.deepEqual(kills, [true]);
});

test("a newer version reports a calibrated clock offset", async () => {
  const h = harness([
    {
      payload: { shop_id: 2, version: 1900, kill: false, server_time: "2026-12-14T12:00:05Z" },
      date: "Mon, 14 Dec 2026 12:00:05 GMT"
    }
  ]);
  const seen = [];
  const watcher = createVersionWatcher(
    Object.assign({}, BASE, {
      fetchFn: h.fetchFn,
      nowFn: h.nowFn,
      win: h.win,
      doc: h.doc,
      onNewVersion: (version, offset) => seen.push({ version, offset })
    })
  );
  await watcher.checkNow();
  assert.equal(seen.length, 1);
  assert.equal(seen[0].version, 1900);
  assert.equal(seen[0].offset, 5000);
});

test("the same version is not reported", async () => {
  const h = harness([
    { payload: { shop_id: 2, version: 1842, kill: false, server_time: "2026-12-14T12:00:00Z" } }
  ]);
  const seen = [];
  const watcher = createVersionWatcher(
    Object.assign({}, BASE, {
      fetchFn: h.fetchFn,
      nowFn: h.nowFn,
      win: h.win,
      doc: h.doc,
      onNewVersion: (version) => seen.push(version)
    })
  );
  await watcher.checkNow();
  assert.deepEqual(seen, []);
});

test("a malformed kill flag is not treated as a command", async () => {
  const h = harness([{ payload: { shop_id: 2, version: 1900, kill: "true" } }]);
  let reported = false;
  const watcher = createVersionWatcher(
    Object.assign({}, BASE, {
      fetchFn: h.fetchFn,
      nowFn: h.nowFn,
      win: h.win,
      doc: h.doc,
      onKill: () => {
        reported = true;
      },
      onNewVersion: () => {
        reported = true;
      }
    })
  );
  await watcher.checkNow();
  assert.equal(reported, false);
});

test("network failure never throws", async () => {
  const h = harness([new Error("offline")]);
  let reported = false;
  const watcher = createVersionWatcher(
    Object.assign({}, BASE, {
      fetchFn: h.fetchFn,
      nowFn: h.nowFn,
      win: h.win,
      doc: h.doc,
      onKill: () => {
        reported = true;
      },
      onNewVersion: () => {
        reported = true;
      }
    })
  );
  const result = await watcher.checkNow();
  assert.equal(result, null);
  assert.equal(reported, false);
});

test("bfcache restore signals and re-checks the version", async () => {
  const h = harness([
    { payload: { shop_id: 2, version: 1842, kill: false, server_time: "2026-12-14T12:00:00Z" } }
  ]);
  const restored = [];
  createVersionWatcher(
    Object.assign({}, BASE, {
      fetchFn: h.fetchFn,
      nowFn: h.nowFn,
      win: h.win,
      doc: h.doc,
      onBfcacheRestore: () => restored.push(true)
    })
  );
  h.win.dispatch("pageshow", { persisted: true });
  await Promise.resolve();
  await Promise.resolve();
  assert.deepEqual(restored, [true]);
  assert.equal(h.fetches(), 1);
});

test("a tab hidden for more than fifteen minutes re-checks", async () => {
  const h = harness([
    { payload: { shop_id: 2, version: 1842, kill: false, server_time: "2026-12-14T12:00:00Z" } }
  ]);
  createVersionWatcher(
    Object.assign({}, BASE, {
      fetchFn: h.fetchFn,
      nowFn: h.nowFn,
      win: h.win,
      doc: h.doc
    })
  );

  h.doc.visibilityState = "hidden";
  h.doc.dispatch("visibilitychange");
  h.advance(16 * 60 * 1000);
  h.doc.visibilityState = "visible";
  h.doc.dispatch("visibilitychange");
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(h.fetches(), 1);
});

test("a short tab switch does not re-check", async () => {
  const h = harness([
    { payload: { shop_id: 2, version: 1842, kill: false, server_time: "2026-12-14T12:00:00Z" } }
  ]);
  createVersionWatcher(
    Object.assign({}, BASE, {
      fetchFn: h.fetchFn,
      nowFn: h.nowFn,
      win: h.win,
      doc: h.doc
    })
  );

  h.doc.visibilityState = "hidden";
  h.doc.dispatch("visibilitychange");
  h.advance(5 * 60 * 1000);
  h.doc.visibilityState = "visible";
  h.doc.dispatch("visibilitychange");
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(h.fetches(), 0);
});

test("stop removes listeners", () => {
  const h = harness([{ payload: { version: 1, kill: false } }]);
  const watcher = createVersionWatcher(
    Object.assign({}, BASE, { fetchFn: h.fetchFn, nowFn: h.nowFn, win: h.win, doc: h.doc })
  );
  watcher.stop();
  assert.equal(h.win.listenerCount(), 0);
  assert.equal(h.doc.listenerCount(), 0);
});

test("the recheck interval is fifteen minutes", () => {
  assert.equal(VERSION_RECHECK_MS, 15 * 60 * 1000);
});

test("out-of-order setup responses cannot regress the current version", async () => {
  const pending = [];
  let markFirst = null;
  let markSecond = null;
  const firstStarted = new Promise((resolve) => {
    markFirst = resolve;
  });
  const secondStarted = new Promise((resolve) => {
    markSecond = resolve;
  });
  let versionCalls = 0;
  const fetchFn = (url) => {
    if (url === BASE.versionUrl) {
      versionCalls += 1;
      const version = versionCalls === 1 ? 1900 : 1901;
      return Promise.resolve({ json: async () => ({ shop_id: 2, version, kill: false }) });
    }
    const index = pending.length;
    const promise = new Promise((resolve) => {
      pending.push({ resolve, version: index === 0 ? 1900 : 1901 });
    });
    if (index === 0) {
      markFirst();
    } else {
      markSecond();
    }
    return promise;
  };
  const versions = [];
  const watcher = createVersionWatcher(
    Object.assign({}, BASE, {
      setupUrl: "https://cdn.example/s/2.json",
      fetchFn,
      win: fakeHost(),
      doc: fakeHost(),
      onNewVersion: (version) => versions.push(version)
    })
  );
  const first = watcher.checkNow();
  await firstStarted;
  const second = watcher.checkNow();
  await secondStarted;
  pending[1].resolve({
    json: async () => ({ shop_id: 2, version: 1901, kill: false, placements: [] })
  });
  await second;
  pending[0].resolve({
    json: async () => ({ shop_id: 2, version: 1900, kill: false, placements: [] })
  });
  await first;
  assert.deepEqual(versions, [1901]);
  watcher.stop();
});

test("kill wins over an in-flight setup fetch", async () => {
  let releaseSetup = null;
  let markSetup = null;
  let versionCalls = 0;
  const setupStarted = new Promise((resolve) => {
    markSetup = resolve;
  });
  const fetchFn = (url) => {
    if (url === BASE.versionUrl) {
      versionCalls += 1;
      return Promise.resolve({
        json: async () => ({
          shop_id: 2,
          version: versionCalls === 1 ? 1900 : 1901,
          kill: versionCalls > 1
        })
      });
    }
    markSetup();
    return new Promise((resolve) => {
      releaseSetup = () =>
        resolve({
          json: async () => ({ shop_id: 2, version: 1900, kill: false, placements: [] })
        });
    });
  };
  const versions = [];
  const kills = [];
  const watcher = createVersionWatcher(
    Object.assign({}, BASE, {
      setupUrl: "https://cdn.example/s/2.json",
      fetchFn,
      win: fakeHost(),
      doc: fakeHost(),
      onNewVersion: (version) => versions.push(version),
      onKill: () => kills.push(true)
    })
  );
  const first = watcher.checkNow();
  await setupStarted;
  await watcher.checkNow();
  assert.deepEqual(kills, [true]);
  releaseSetup();
  await first;
  assert.deepEqual(versions, []);
});
