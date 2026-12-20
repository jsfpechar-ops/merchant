import test from "node:test";
import assert from "node:assert/strict";

import {
  PENDING_LANDING_PREFIX,
  captureClickPendingLanding,
  clearPendingLanding,
  collectAutomationSignals,
  consumeLandingConfirmation,
  consumeLandingContext,
  decorateClickHref,
  encodeAutomationSignals,
  readPendingLanding
} from "../src/traffic.js";
import { LANDING_CONFIRMATION_WINDOW_MS } from "../src/constants.js";

const IMPRESSION_ID = "0193c1e0-0000-7000-8000-000000000002";

const ORIGIN = "https://shop.cz";

test("decorateClickHref adds only a fragment", () => {
  assert.equal(
    decorateClickHref("/cat?sort=asc", IMPRESSION_ID, ORIGIN),
    "/cat?sort=asc#sc=" + IMPRESSION_ID
  );
  assert.equal(decorateClickHref("/", IMPRESSION_ID, ORIGIN), "/#sc=" + IMPRESSION_ID);
  assert.equal(
    decorateClickHref("https://shop.cz/p/1?x=1", IMPRESSION_ID, ORIGIN),
    "https://shop.cz/p/1?x=1#sc=" + IMPRESSION_ID
  );
});

test("decorateClickHref leaves cross-origin sponsor links untouched", () => {
  for (const href of [
    "https://brand.example/lp",
    "https://shop.cz.evil.com/p/1",
    "https://shop.cz@evil.com/"
  ]) {
    assert.equal(decorateClickHref(href, IMPRESSION_ID, ORIGIN), href, href);
  }
  assert.equal(
    decorateClickHref("https://shop.cz/p/1", IMPRESSION_ID, ""),
    "https://shop.cz/p/1",
    "an unknown page origin never decorates an absolute link"
  );
});

test("decorateClickHref never adds query parameters", () => {
  const decorated = decorateClickHref("/kategorie/psi", IMPRESSION_ID, ORIGIN);
  assert.equal(decorated.indexOf("?"), -1);
  assert.equal(decorated.includes("utm_"), false);
});

test("decorateClickHref replaces an existing fragment", () => {
  assert.equal(decorateClickHref("/cat#top", IMPRESSION_ID), "/cat#sc=" + IMPRESSION_ID);
});

test("decorateClickHref rejects unsafe links", () => {
  for (const href of ["javascript:alert(1)", "http://evil.com", "//evil.com", "data:text/html,x", ""]) {
    assert.equal(decorateClickHref(href, IMPRESSION_ID, ORIGIN), href);
  }
});

test("consumeLandingConfirmation extracts and strips the impression id", () => {
  const calls = [];
  const win = {
    location: { hash: "#sc=" + IMPRESSION_ID, pathname: "/dekujeme", search: "?order=1" },
    history: { replaceState: (...args) => calls.push(args) }
  };
  assert.equal(consumeLandingConfirmation(win), IMPRESSION_ID);
  assert.deepEqual(calls, [[null, "", "/dekujeme?order=1"]]);
});

test("consumeLandingConfirmation leaves unrelated hashes alone", () => {
  for (const hash of ["#reviews", "#section-1", "#sc=not-a-uuid", ""]) {
    const calls = [];
    const win = {
      location: { hash, pathname: "/", search: "" },
      history: { replaceState: (...args) => calls.push(args) }
    };
    assert.equal(consumeLandingConfirmation(win), null);
    assert.deepEqual(calls, []);
  }
});

test("consumeLandingConfirmation is case insensitive", () => {
  const win = {
    location: { hash: "#SC=0193C1E0-0000-7000-8000-00000000000A", pathname: "/", search: "" },
    history: { replaceState: () => {} }
  };
  assert.equal(consumeLandingConfirmation(win), "0193C1E0-0000-7000-8000-00000000000A");
});

test("collectAutomationSignals reports bot hints", () => {
  const clean = collectAutomationSignals(
    { navigator: { webdriver: false }, innerWidth: 1440, innerHeight: 900 },
    { visibilityState: "visible" }
  );
  assert.deepEqual(clean, { webdriver: false, zeroViewport: false, hiddenAtRender: false });

  const bot = collectAutomationSignals(
    { navigator: { webdriver: true }, innerWidth: 0, innerHeight: 0 },
    { visibilityState: "hidden" }
  );
  assert.deepEqual(bot, { webdriver: true, zeroViewport: true, hiddenAtRender: true });
});

test("encodeAutomationSignals packs the 01d client_signals bitmask", () => {
  const visible = { visibilityState: "visible" };
  const cleanWin = { navigator: { webdriver: false }, innerWidth: 1440, innerHeight: 900 };

  assert.equal(encodeAutomationSignals(cleanWin, visible), 0, "a clean shopper sends nothing");
  assert.equal(
    encodeAutomationSignals({ navigator: { webdriver: true }, innerWidth: 1440, innerHeight: 900 }, visible),
    1,
    "bit 0: webdriver"
  );
  assert.equal(
    encodeAutomationSignals({ navigator: {}, innerWidth: 0, innerHeight: 900 }, visible),
    2,
    "bit 1: zero viewport"
  );
  assert.equal(
    encodeAutomationSignals(cleanWin, { visibilityState: "hidden" }),
    4,
    "bit 2: hidden at render (a background tab alone)"
  );
  assert.equal(
    encodeAutomationSignals({ navigator: {}, innerWidth: 0, innerHeight: 0 }, { visibilityState: "hidden" }),
    6,
    "zero viewport + hidden together"
  );
  assert.equal(
    encodeAutomationSignals(
      { navigator: { webdriver: true }, innerWidth: 0, innerHeight: 0 },
      { visibilityState: "hidden" }
    ),
    7,
    "all three bits"
  );
});

function landingWindow(overrides) {
  const calls = [];
  const base = {
    name: "",
    location: { hash: "", pathname: "/boty/", search: "", origin: "https://shop.cz" },
    document: { referrer: "" },
    history: { replaceState: (...args) => calls.push(args) }
  };
  const win = Object.assign({}, base, overrides || {});
  win.calls = calls;
  return win;
}

const CONSENTED = { personalDataAllowed: true, href: "/boty" };

test("captureClickPendingLanding writes the same-tab handoff into window.name", () => {
  const win = landingWindow();
  const wrote = captureClickPendingLanding(
    win,
    {
      imp: IMPRESSION_ID,
      cid: 10,
      lid: 30,
      crid: 40,
      spid: 7,
      pid: "guid-123",
      slot: 0,
      fmt: "in_grid_sponsored",
      sv: 12,
      ts: 1000
    },
    CONSENTED
  );
  assert.equal(wrote, true);
  assert.equal(win.name.indexOf(PENDING_LANDING_PREFIX), 0);
  const parsed = readPendingLanding(win);
  assert.equal(parsed.imp, IMPRESSION_ID);
  assert.equal(parsed.spid, 7);
  assert.equal(parsed.pid, "guid-123");
  assert.equal(win.name.includes("utm_"), false);
});

test("captureClickPendingLanding stamps the wall clock when ts is absent", () => {
  const win = landingWindow();
  assert.equal(captureClickPendingLanding(win, { imp: IMPRESSION_ID }, CONSENTED), true);
  assert.equal(typeof readPendingLanding(win).ts, "number");
  assert.equal(captureClickPendingLanding(win, null, CONSENTED), false);
  assert.equal(captureClickPendingLanding(null, { imp: IMPRESSION_ID }, CONSENTED), false);
});

test("unconsented clicks never write window.name", () => {
  for (const options of [
    undefined,
    { href: "/boty" },
    { href: "/boty", personalDataAllowed: false },
    { href: "/boty", personalDataAllowed: "true" }
  ]) {
    const win = landingWindow();
    assert.equal(captureClickPendingLanding(win, { imp: IMPRESSION_ID }, options), false);
    assert.equal(win.name, "", "zero terminal-state writes without granted consent");
  }
});

test("cross-origin sponsor links never receive the handoff", () => {
  for (const href of ["https://brand.example/lp", "https://shop.cz.evil.com/p", "http://shop.cz/p"]) {
    const win = landingWindow();
    assert.equal(
      captureClickPendingLanding(win, { imp: IMPRESSION_ID }, { href, personalDataAllowed: true }),
      false,
      href
    );
    assert.equal(win.name, "");
  }
});

test("a host window.name is never overwritten", () => {
  const host = landingWindow({ name: "theme_ctx" });
  assert.equal(captureClickPendingLanding(host, { imp: IMPRESSION_ID }, CONSENTED), false);
  assert.equal(host.name, "theme_ctx", "the theme keeps its own window.name");

  const own = landingWindow({ name: PENDING_LANDING_PREFIX });
  assert.equal(captureClickPendingLanding(own, { imp: IMPRESSION_ID }, CONSENTED), true);
  assert.equal(own.name.indexOf(PENDING_LANDING_PREFIX), 0);
});

test("direct #sc= landing inside 60s emits one impression id and strips the hash", () => {
  const win = landingWindow({
    location: { hash: "#sc=" + IMPRESSION_ID, pathname: "/boty", search: "", origin: "https://shop.cz" }
  });
  const context = consumeLandingContext(win, { now: () => 4000 });
  assert.equal(context.impression_id, IMPRESSION_ID);
  assert.equal(context.recovered, false);
  assert.deepEqual(win.calls, [[null, "", "/boty"]]);
});

test("a 301 that strips #sc= is recovered from the same-tab handoff exactly once", () => {
  const win = landingWindow({ document: { referrer: "https://shop.cz/kategorie/psi" } });
  captureClickPendingLanding(
    win,
    { imp: IMPRESSION_ID, cid: 10, lid: 30, crid: 40, spid: 7, ts: 0 },
    CONSENTED
  );

  const context = consumeLandingContext(win, { now: () => 2000, personalDataAllowed: true });
  assert.equal(context.impression_id, IMPRESSION_ID);
  assert.equal(context.recovered, true);
  assert.equal(context.sponsor_id, 7);
  assert.equal(context.campaign_id, 10);
  assert.equal(win.name, "", "the handoff is wiped immediately");

  assert.equal(
    consumeLandingContext(win, { now: () => 3000, personalDataAllowed: true }),
    null,
    "a reload emits nothing"
  );
});

test("an empty referrer (no-referrer policy) is still trusted for the handoff", () => {
  const win = landingWindow({ document: { referrer: "" } });
  captureClickPendingLanding(win, { imp: IMPRESSION_ID, ts: 0 }, CONSENTED);
  const context = consumeLandingContext(win, {
    now: () => LANDING_CONFIRMATION_WINDOW_MS,
    personalDataAllowed: true
  });
  assert.equal(context.impression_id, IMPRESSION_ID);
});

test("a cross-origin referrer is never trusted", () => {
  const win = landingWindow({ document: { referrer: "https://evil.example/phish" } });
  captureClickPendingLanding(win, { imp: IMPRESSION_ID, ts: 0 }, CONSENTED);
  assert.equal(consumeLandingContext(win, { now: () => 2000, personalDataAllowed: true }), null);
  assert.equal(win.name, "", "the untrusted handoff is dropped");
});

test("a look-alike origin prefix is never trusted", () => {
  for (const referrer of [
    "https://shop.cz.evil.com/kategorie/psi",
    "https://shop.cz@evil.com/",
    "https://shop.co/"
  ]) {
    const win = landingWindow({ document: { referrer } });
    captureClickPendingLanding(win, { imp: IMPRESSION_ID, ts: 0 }, CONSENTED);
    assert.equal(
      consumeLandingContext(win, { now: () => 2000, personalDataAllowed: true }),
      null,
      referrer
    );
    assert.equal(win.name, "", "the untrusted handoff is dropped");
  }
});

test("a referrer the URL parser rejects is never trusted", () => {
  const win = landingWindow({ document: { referrer: "not a url" } });
  captureClickPendingLanding(win, { imp: IMPRESSION_ID, ts: 0 }, CONSENTED);
  assert.equal(consumeLandingContext(win, { now: () => 2000, personalDataAllowed: true }), null);
});

test("an unconsented boot never reads the handoff but still clears it", () => {
  const win = landingWindow({ document: { referrer: "" } });
  captureClickPendingLanding(win, { imp: IMPRESSION_ID, ts: 0 }, CONSENTED);
  assert.equal(win.name.indexOf(PENDING_LANDING_PREFIX), 0);

  assert.equal(consumeLandingContext(win, { now: () => 2000 }), null);
  assert.equal(win.name, "", "a stale handoff is wiped even when unconsented");
  assert.equal(consumeLandingContext(win, { now: () => 2000 }), null);
});

test("a landing older than the 60s window emits nothing", () => {
  const win = landingWindow();
  captureClickPendingLanding(win, { imp: IMPRESSION_ID, ts: 0 }, CONSENTED);
  assert.equal(
    consumeLandingContext(win, {
      now: () => LANDING_CONFIRMATION_WINDOW_MS + 1000,
      personalDataAllowed: true
    }),
    null
  );
  assert.equal(win.name, "");
});

test("a malformed or foreign window.name is ignored and cleaned up", () => {
  const foreign = landingWindow({ name: "some-other-app" });
  assert.equal(consumeLandingContext(foreign, { now: () => 10 }), null);
  assert.equal(foreign.name, "some-other-app", "foreign values are left alone");

  const junk = landingWindow({ name: PENDING_LANDING_PREFIX + "{not json" });
  assert.equal(consumeLandingContext(junk, { now: () => 10 }), null);
  assert.equal(junk.name, "");

  assert.equal(clearPendingLanding(landingWindow()), true);
});

test("consumeLandingConfirmation keeps its string contract for the fragment path", () => {
  const win = landingWindow({
    location: { hash: "#sc=" + IMPRESSION_ID, pathname: "/", search: "", origin: "https://shop.cz" }
  });
  assert.equal(consumeLandingConfirmation(win), IMPRESSION_ID);
  assert.equal(consumeLandingConfirmation(landingWindow()), null);
});
