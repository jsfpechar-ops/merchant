import test from "node:test";
import assert from "node:assert/strict";

import { minVisibleRatioForArea, observeViewability, viewabilityThreshold } from "../src/viewability.js";
import { LARGE_AD_AREA_PX, LARGE_AD_MIN_RATIO, MRC_DISPLAY_DURATION_MS, STANDARD_MIN_RATIO } from "../src/constants.js";

function timerHarness() {
  let now = 0;
  let nextId = 0;
  const pending = [];
  return {
    setTimeoutFn(fn, ms) {
      nextId += 1;
      pending.push({ id: nextId, at: now + ms, fn });
      return nextId;
    },
    clearTimeoutFn(handle) {
      const index = pending.findIndex((entry) => entry.id === handle);
      if (index !== -1) {
        pending.splice(index, 1);
      }
    },
    advance(ms) {
      now += ms;
      const due = pending.filter((entry) => entry.at <= now).sort((a, b) => a.at - b.at);
      for (const entry of due) {
        const index = pending.indexOf(entry);
        if (index !== -1) {
          pending.splice(index, 1);
          entry.fn();
        }
      }
    },
    pendingCount: () => pending.length
  };
}

function fakeObserver() {
  const created = [];
  class FakeObserver {
    constructor(callback, options) {
      this.callback = callback;
      this.options = options;
      this.disconnected = false;
      created.push(this);
    }
    observe() {}
    disconnect() {
      this.disconnected = true;
    }
  }
  return { FakeObserver, created };
}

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

function harness(width, height, state) {
  const timer = timerHarness();
  const observer = fakeObserver();
  const doc = fakeHost(state);
  const win = fakeHost(state);
  const element = { getBoundingClientRect: () => ({ width, height }) };
  return { timer, observer, doc, win, element };
}

test("thresholds follow the MRC large-ad rule", () => {
  assert.equal(viewabilityThreshold(300, 250), 0.5);
  assert.equal(viewabilityThreshold(500, 500), 0.3);
  assert.equal(viewabilityThreshold(492, 493), 0.3);
});

test("fifty percent visible for one second fires onViewable once", () => {
  const h = harness(300, 250);
  const calls = [];
  observeViewability(h.element, {
    impressionId: "imp-1",
    onViewable: (id) => calls.push(id),
    doc: h.doc,
    win: h.win,
    IntersectionObserverCtor: h.observer.FakeObserver,
    setTimeoutFn: h.timer.setTimeoutFn,
    clearTimeoutFn: h.timer.clearTimeoutFn
  });

  h.observer.created[0].callback([{ intersectionRatio: 0.5 }]);
  h.timer.advance(MRC_DISPLAY_DURATION_MS);
  assert.deepEqual(calls, ["imp-1"]);
  assert.equal(h.observer.created[0].disconnected, true);

  h.timer.advance(MRC_DISPLAY_DURATION_MS * 5);
  assert.deepEqual(calls, ["imp-1"]);
});

test("leaving view at 900 ms resets the timer", () => {
  const h = harness(300, 250);
  const calls = [];
  observeViewability(h.element, {
    impressionId: "imp-2",
    onViewable: (id) => calls.push(id),
    doc: h.doc,
    win: h.win,
    IntersectionObserverCtor: h.observer.FakeObserver,
    setTimeoutFn: h.timer.setTimeoutFn,
    clearTimeoutFn: h.timer.clearTimeoutFn
  });

  h.observer.created[0].callback([{ intersectionRatio: 0.9 }]);
  h.timer.advance(900);
  h.observer.created[0].callback([{ intersectionRatio: 0 }]);
  h.timer.advance(200);
  assert.deepEqual(calls, []);
  assert.equal(h.timer.pendingCount(), 0);

  h.observer.created[0].callback([{ intersectionRatio: 0.7 }]);
  h.timer.advance(MRC_DISPLAY_DURATION_MS);
  assert.deepEqual(calls, ["imp-2"]);
});

test("a hidden tab resets the timer", () => {
  const h = harness(300, 250);
  const calls = [];
  const left = [];
  observeViewability(h.element, {
    impressionId: "imp-3",
    onViewable: (id) => calls.push(id),
    onLeaveView: (id) => left.push(id),
    doc: h.doc,
    win: h.win,
    IntersectionObserverCtor: h.observer.FakeObserver,
    setTimeoutFn: h.timer.setTimeoutFn,
    clearTimeoutFn: h.timer.clearTimeoutFn
  });

  h.observer.created[0].callback([{ intersectionRatio: 0.8 }]);
  h.timer.advance(500);
  h.doc.visibilityState = "hidden";
  h.doc.dispatch("visibilitychange");
  h.timer.advance(1000);
  assert.deepEqual(calls, []);
  assert.deepEqual(left, ["imp-3"]);
});

test("pagehide cancels a pending viewable", () => {
  const h = harness(300, 250);
  const calls = [];
  observeViewability(h.element, {
    impressionId: "imp-4",
    onViewable: (id) => calls.push(id),
    doc: h.doc,
    win: h.win,
    IntersectionObserverCtor: h.observer.FakeObserver,
    setTimeoutFn: h.timer.setTimeoutFn,
    clearTimeoutFn: h.timer.clearTimeoutFn
  });
  h.observer.created[0].callback([{ intersectionRatio: 0.8 }]);
  h.win.dispatch("pagehide", {});
  h.timer.advance(5000);
  assert.deepEqual(calls, []);
});

test("large ads trigger at 30 percent while standard ads need 50 percent", () => {
  const large = harness(500, 500);
  const largeCalls = [];
  observeViewability(large.element, {
    impressionId: "imp-large",
    onViewable: (id) => largeCalls.push(id),
    doc: large.doc,
    win: large.win,
    IntersectionObserverCtor: large.observer.FakeObserver,
    setTimeoutFn: large.timer.setTimeoutFn,
    clearTimeoutFn: large.timer.clearTimeoutFn
  });
  large.observer.created[0].callback([{ intersectionRatio: 0.31 }]);
  large.timer.advance(MRC_DISPLAY_DURATION_MS);
  assert.deepEqual(largeCalls, ["imp-large"]);

  const standard = harness(300, 250);
  const standardCalls = [];
  observeViewability(standard.element, {
    impressionId: "imp-standard",
    onViewable: (id) => standardCalls.push(id),
    doc: standard.doc,
    win: standard.win,
    IntersectionObserverCtor: standard.observer.FakeObserver,
    setTimeoutFn: standard.timer.setTimeoutFn,
    clearTimeoutFn: standard.timer.clearTimeoutFn
  });
  standard.observer.created[0].callback([{ intersectionRatio: 0.35 }]);
  standard.timer.advance(MRC_DISPLAY_DURATION_MS);
  assert.deepEqual(standardCalls, []);
});

test("disconnect removes every listener and pending timer", () => {
  const h = harness(300, 250);
  const stop = observeViewability(h.element, {
    impressionId: "imp-5",
    doc: h.doc,
    win: h.win,
    IntersectionObserverCtor: h.observer.FakeObserver,
    setTimeoutFn: h.timer.setTimeoutFn,
    clearTimeoutFn: h.timer.clearTimeoutFn
  });
  h.observer.created[0].callback([{ intersectionRatio: 0.9 }]);
  stop();
  assert.equal(h.observer.created[0].disconnected, true);
  assert.equal(h.timer.pendingCount(), 0);
  assert.equal(h.doc.listenerCount(), 0);
  assert.equal(h.win.listenerCount(), 0);
});

test("the MRC large-ad threshold is 30% at 970×250 and stays 50% at 300×600", () => {
  assert.equal(LARGE_AD_AREA_PX, 242500);
  assert.equal(minVisibleRatioForArea(970, 250), LARGE_AD_MIN_RATIO);
  assert.equal(minVisibleRatioForArea(970, 250), 0.3);
  assert.equal(minVisibleRatioForArea(300, 600), STANDARD_MIN_RATIO);
  assert.equal(minVisibleRatioForArea(300, 600), 0.5);

  // Exactly at the boundary counts as large; one pixel less does not.
  assert.equal(minVisibleRatioForArea(485, 500), 0.3);
  assert.equal(minVisibleRatioForArea(485, 499), 0.5);
  assert.equal(minVisibleRatioForArea(492, 493), 0.3);
  assert.equal(minVisibleRatioForArea(492, 492), 0.5);
});

test("a zero or hostile box falls back to the standard threshold", () => {
  assert.equal(minVisibleRatioForArea(0, 0), 0.5);
  assert.equal(minVisibleRatioForArea(undefined, null), 0.5);
  assert.equal(minVisibleRatioForArea("a", "b"), 0.5);
  assert.equal(minVisibleRatioForArea(-10, -10), 0.5);
  assert.equal(minVisibleRatioForArea("970", "250"), 0.3);
});
