import test from "node:test";
import assert from "node:assert/strict";

import { decidePlacement } from "../src/decision.js";

const NOW = Date.parse("2026-12-14T10:00:00Z");

function setup(overrides) {
  return Object.assign(
    {
      schema: 3,
      shop_id: 2,
      tenant_id: 1,
      version: 1842,
      published_at: "2026-12-14T10:00:00Z",
      valid_until: "2026-12-15T10:00:00Z",
      server_time: "2026-12-14T10:00:00Z",
      kill: false,
      consent: { mode: "aggregate", adapters: ["shoptet", "gpp", "tcf", "gcm"] },
      collector: "https://e.example.eu/v1/e",
      placements: []
    },
    overrides || {}
  );
}

function creative(id, p) {
  return {
    id,
    p,
    hash: "ab12cd34",
    img: { d: "https://cdn.example/d.webp", m: "https://cdn.example/m.webp" },
    href: "/kategorie/x/"
  };
}

function candidate(overrides) {
  return Object.assign(
    {
      li: 30,
      campaign_id: 20,
      sponsor_id: 0,
      tier: 1,
      weight: 100,
      start: "2026-12-14T00:00:00Z",
      end: "2026-12-21T00:00:00Z",
      pacing: 1.0,
      requires_consent: false,
      strict_cap: false,
      freq_cap: null,
      exhausted: false,
      in_stock: true,
      creatives: [creative(40, 0.62)]
    },
    overrides || {}
  );
}

function placement(overrides) {
  return Object.assign(
    {
      id: 10,
      format: "hero_carousel",
      page_types: ["home"],
      devices: ["desktop", "mobile"],
      fallback: 99,
      candidates: []
    },
    overrides || {}
  );
}

const CONTEXT = { pageType: "home", deviceClass: "desktop", personalDataAllowed: false };

function decide(overrides) {
  return decidePlacement(
    Object.assign(
      {
        setup: setup(),
        placement: placement(),
        context: CONTEXT,
        serverNowMs: NOW,
        rng: () => 0,
        memoryShownIds: new Set(),
        freqCounts: {}
      },
      overrides || {}
    )
  );
}

test("expired setup returns null", () => {
  const result = decide({
    setup: setup({ valid_until: "2026-12-13T10:00:00Z" }),
    placement: placement({ candidates: [candidate()] })
  });
  assert.equal(result, null);
});

test("kill switch returns null", () => {
  const result = decide({
    setup: setup({ kill: true }),
    placement: placement({ candidates: [candidate()] })
  });
  assert.equal(result, null);
});

test("page type and device targeting are enforced", () => {
  assert.equal(decide({ placement: placement({ page_types: ["product"], candidates: [candidate()] }) }), null);
  assert.equal(decide({ placement: placement({ devices: ["mobile"], candidates: [candidate()] }) }), null);
});

test("tier 1 beats tier 2 beats tier 4", () => {
  const tier1 = decide({
    placement: placement({
      candidates: [candidate({ li: 1, tier: 2 }), candidate({ li: 2, tier: 1, tierWeight: 1, weight: 1 })]
    })
  });
  assert.equal(tier1.candidate.tier, 1);

  const tier2 = decide({
    placement: placement({
      candidates: [candidate({ li: 3, tier: 4, weight: 1 }), candidate({ li: 4, tier: 2, weight: 1 })]
    })
  });
  assert.equal(tier2.candidate.tier, 2);

  const tier4 = decide({
    placement: placement({ candidates: [candidate({ li: 5, tier: 4, weight: 1 })] })
  });
  assert.equal(tier4.candidate.tier, 4);
});

test("pacing of zero skips the candidate and falls through to the house fallback", () => {
  const result = decide({
    placement: placement({
      fallback: 99,
      candidates: [
        candidate({ li: 30, tier: 1, pacing: 0.0 }),
        candidate({ li: 99, tier: 4, pacing: 1.0, campaign_id: 0, sponsor_id: 0 })
      ]
    })
  });
  assert.equal(result.candidate.li, 99);
  assert.equal(result.decisionSource, "fallback");
});

test("house fallback is used when every tier is empty", () => {
  const result = decide({
    placement: placement({
      fallback: 99,
      candidates: [candidate({ li: 99, tier: 4, pacing: 1.0, exhausted: true, campaign_id: 0 })]
    })
  });
  assert.equal(result, null);
});

test("strict cap skips unconsented visitors while a non-strict cap still serves", () => {
  const strict = decide({
    placement: placement({
      fallback: null,
      candidates: [candidate({ li: 30, freq_cap: { max: 1 }, strict_cap: true })]
    }),
    freqCounts: { 30: 5 },
    context: { pageType: "home", deviceClass: "desktop", personalDataAllowed: false }
  });
  assert.equal(strict, null);

  const nonStrict = decide({
    placement: placement({
      fallback: null,
      candidates: [candidate({ li: 31, freq_cap: { max: 1 }, strict_cap: false })]
    }),
    freqCounts: { 31: 5 },
    context: { pageType: "home", deviceClass: "desktop", personalDataAllowed: false }
  });
  assert.equal(nonStrict.candidate.li, 31);
});

test("consented visitors are capped", () => {
  const result = decide({
    placement: placement({
      fallback: null,
      candidates: [candidate({ li: 32, freq_cap: { max: 2 } })]
    }),
    freqCounts: { 32: 2 },
    context: { pageType: "home", deviceClass: "desktop", personalDataAllowed: true }
  });
  assert.equal(result, null);
});

test("consent-requiring candidates are skipped without consent", () => {
  const result = decide({
    placement: placement({ fallback: null, candidates: [candidate({ requires_consent: true })] })
  });
  assert.equal(result, null);

  const allowed = decide({
    placement: placement({ fallback: null, candidates: [candidate({ requires_consent: true })] }),
    context: { pageType: "home", deviceClass: "desktop", personalDataAllowed: true }
  });
  assert.equal(allowed.candidate.li, 30);
});

test("memory shown ids prevent a page duplicate", () => {
  const result = decide({
    placement: placement({ fallback: null, candidates: [candidate({ li: 30 })] }),
    memoryShownIds: new Set([30])
  });
  assert.equal(result, null);
});

test("out of stock and exhausted candidates never serve", () => {
  assert.equal(
    decide({ placement: placement({ fallback: null, candidates: [candidate({ in_stock: false })] }) }),
    null
  );
  assert.equal(
    decide({ placement: placement({ fallback: null, candidates: [candidate({ exhausted: true })] }) }),
    null
  );
});

test("propensity equals pacing times weight share times creative share", () => {
  const result = decide({
    placement: placement({
      fallback: null,
      candidates: [
        candidate({ li: 30, weight: 200, pacing: 0.5, creatives: [creative(40, 0.62), creative(41, 0.38)] }),
        candidate({ li: 31, weight: 200, pacing: 0.5 })
      ]
    })
  });
  const expected = 0.5 * 0.5 * 0.62;
  assert.ok(Math.abs(result.propensity - expected) < 1e-6);
  assert.equal(result.decisionSource, "static");
  assert.equal(result.expiresAtMs, NOW + 30 * 60 * 1000);
});

test("propensity is clamped into (0, 1]", () => {
  const result = decide({
    placement: placement({ fallback: null, candidates: [candidate({ pacing: 0.5, weight: 100 })] })
  });
  assert.ok(result.propensity > 0);
  assert.ok(result.propensity <= 1);
});

// ---------------------------------------------------------------------------
// Live decisioning (`07a`): the 150 ms ceiling and the static fallback.
// ---------------------------------------------------------------------------

import { apply, request, wanted } from "../src/live.js";
import { LIVE_DECISION_TIMEOUT_MS } from "../src/constants.js";

function fakeWindow() {
  const timers = [];
  return {
    timers,
    AbortController: globalThis.AbortController,
    setTimeout(fn, ms) {
      const handle = timers.length;
      timers.push({ fn, ms, handle, cleared: false });
      return handle;
    },
    clearTimeout(handle) {
      if (timers[handle]) {
        timers[handle].cleared = true;
      }
    },
    fireTimers() {
      for (const timer of timers) {
        if (!timer.cleared) {
          timer.cleared = true;
          timer.fn();
        }
      }
    }
  };
}

async function settle() {
  for (let i = 0; i < 8; i += 1) {
    await Promise.resolve();
  }
}

function livePlacement(live) {
  return Object.assign({ id: 1 }, live === undefined ? { live: true } : { live });
}

test("a live decision is only requested when the placement opted in over https", () => {
  const liveSetup = { decision_url: "https://decide.example.eu/v1/decide" };
  assert.equal(wanted(liveSetup, livePlacement()), true);
  assert.equal(wanted(liveSetup, livePlacement(false)), false);
  assert.equal(wanted({ decision_url: "http://decide.example.eu" }, livePlacement()), false);
  assert.equal(wanted({}, livePlacement()), false);
  assert.equal(wanted(liveSetup, null), false);
});

test("a stalled request aborts at LIVE_DECISION_TIMEOUT_MS and reports a fallback", async () => {
  const win = fakeWindow();
  const seen = [];
  const fetchFn = (url, init) =>
    new Promise(() => {
      seen.push(init);
    });

  let answer = "pending";
  request({ win, fetchFn, url: "https://decide.example.eu/v1/decide", body: {} }, (value) => {
    answer = value;
  });

  assert.equal(win.timers.length, 1);
  assert.equal(win.timers[0].ms, LIVE_DECISION_TIMEOUT_MS);
  assert.equal(LIVE_DECISION_TIMEOUT_MS, 150);
  assert.equal(seen[0].signal.aborted, false);

  win.fireTimers();
  await settle();

  assert.equal(seen[0].signal.aborted, true, "the AbortController was aborted");
  assert.equal(answer, null, "an abort renders the static candidate as fallback");
});

test("a non-200 answer, malformed JSON and a network error all fall back", async () => {
  for (const fetchFn of [
    () => Promise.resolve({ status: 503, json: () => Promise.resolve({}) }),
    () => Promise.resolve({ status: 200, json: () => Promise.reject(new Error("bad json")) }),
    () => Promise.resolve({ status: 200, json: () => Promise.resolve({}) }),
    () => Promise.reject(new Error("offline")),
    () => {
      throw new Error("synchronous failure");
    }
  ]) {
    const win = fakeWindow();
    let answer = "pending";
    request({ win, fetchFn, url: "https://x.example", body: {} }, (value) => {
      answer = value;
    });
    await settle();
    assert.equal(answer, null);
  }
});

test("a missing AbortController or fetch falls back without throwing", async () => {
  let answer = "pending";
  request({ win: {}, fetchFn: () => Promise.resolve({ status: 200 }) }, (value) => {
    answer = value;
  });
  assert.equal(answer, null);

  answer = "pending";
  const win = fakeWindow();
  request({ win, fetchFn: undefined, url: "https://x.example", body: {} }, (value) => {
    answer = value;
  });
  assert.equal(answer, null);
});

test("a valid answer replaces the static pick with the decided line item and creative", async () => {
  const win = fakeWindow();
  const fetchFn = () =>
    Promise.resolve({
      status: 200,
      json: () =>
        Promise.resolve({
          creative_id: 400,
          line_item_id: 30,
          campaign_id: 200,
          propensity: 1,
          decision_source: "decision",
          expires_in_secs: 1800
        })
    });

  let answer = "pending";
  request({ win, fetchFn, url: "https://decide.example.eu/v1/decide", body: {} }, (value) => {
    answer = value;
  });
  await settle();
  assert.equal(answer.creative_id, 400, "a 200 with a creative is a decision");
  assert.equal(win.timers[0].cleared, true, "the timer is cleared on success");
});

test("a live answer naming an unknown line item keeps the static candidate", () => {
  const placement = {
    candidates: [
      {
        li: 30,
        creatives: [{ id: 400 }]
      }
    ]
  };
  const picked = { candidate: placement.candidates[0], creative: { id: 401 }, propensity: 0.5 };

  const known = apply(placement, picked, { line_item_id: 30, creative_id: 400, propensity: 1 });
  assert.equal(known.candidate.li, 30);
  assert.equal(known.creative.id, 400);
  assert.equal(known.propensity, 1);
  assert.equal(picked.creative.id, 401, "the static pick is never mutated");

  const unknown = apply(placement, picked, { line_item_id: 99, creative_id: 400, propensity: 1 });
  assert.equal(unknown, picked, "an unknown line item renders the static candidate");

  const unknownCreative = apply(placement, picked, {
    line_item_id: 30,
    creative_id: 999,
    propensity: 1
  });
  assert.equal(unknownCreative.creative.id, 401, "an unknown creative keeps the static creative");
});

// ---------------------------------------------------------------------------
// `09f`: line-item `targeting.page_type` eligibility.
// ---------------------------------------------------------------------------

function targeted(targeting) {
  return placement({
    page_types: ["home", "category"],
    fallback: null,
    candidates: [candidate({ li: 30, targeting })]
  });
}

test("a line item with targeting.page_type only serves on that page type", () => {
  const spec = targeted({ page_type: "category" });
  assert.equal(decide({ placement: spec }), null, "skipped on the home page");

  const onCategory = decide({
    placement: spec,
    context: { pageType: "category", deviceClass: "desktop", personalDataAllowed: false }
  });
  assert.equal(onCategory.candidate.li, 30, "eligible on the category page");
});

test("absent, empty or non-string targeting keeps existing setups eligible", () => {
  for (const targeting of [undefined, {}, { page_type: "" }, { page_type: 7 }, { device: "mobile" }]) {
    const result = decide({ placement: targeted(targeting) });
    assert.equal(result && result.candidate.li, 30, "targeting " + JSON.stringify(targeting));
  }
});
