// Live decisioning against `POST /v1/decide` (docs/RUNTIME-PROTOCOL.md §2 B7).
//
// Shipped as its own readable chunk, `sc.decision.<hash>.js`, and fetched only by a page whose
// setup carries a placement with `live: true` and an `https:` `decision_url`. The base bundle keeps
// its gzip guard, and a shop that never opts in never pays for this file.
//
// Rendering never depends on this module: the caller mounts the pre-computed static candidate when
// the file, the request or the answer does not arrive inside `LIVE_DECISION_TIMEOUT_MS`.

import { LIVE_DECISION_TIMEOUT_MS } from "./constants.js";

const LIVE_SCHEME = "https://";

/// Whether a placement asked for a live decision and the setup can reach one.
export function wanted(setup, placement) {
  const url = setup && setup.decision_url;
  return (
    !!placement &&
    placement.live === true &&
    typeof url === "string" &&
    url.indexOf(LIVE_SCHEME) === 0
  );
}

/// One bounded live call.
///
/// `done(null)` on abort at `LIVE_DECISION_TIMEOUT_MS`, on a network error, on any non-`200`
/// response and on a JSON body that does not name a creative, so every failure takes the same
/// static-fallback path.
export function request(input, done) {
  const win = input.win;
  const fetchFn = input.fetchFn;
  const Controller = win && win.AbortController;
  if (typeof Controller !== "function" || typeof fetchFn !== "function") {
    done(null);
    return;
  }

  const controller = new Controller();
  let settled = false;
  let timer = null;
  const settle = function (answer) {
    if (settled) {
      return;
    }
    settled = true;
    if (timer !== null) {
      win.clearTimeout(timer);
    }
    done(answer);
  };

  // The deadline reports the fallback itself instead of waiting for the transport to reject on
  // abort: a polyfilled or buggy `fetch` must never hold a placement past 150 ms.
  timer = win.setTimeout(function () {
    settle(null);
    controller.abort();
  }, LIVE_DECISION_TIMEOUT_MS);

  let pending;
  try {
    pending = fetchFn(input.url, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(input.body),
      signal: controller.signal,
      keepalive: true
    });
  } catch (error) {
    settle(null);
    return;
  }

  Promise.resolve(pending)
    .then(function (response) {
      return response && response.status === 200 ? response.json() : null;
    })
    .then(function (answer) {
      settle(answer && Number.isFinite(answer.creative_id) ? answer : null);
    })
    .catch(function () {
      settle(null);
    });
}

/// Merges a live answer into the static pick.
///
/// The answer names a line item and a creative the setup already carries, so an answer that names
/// something this setup does not know keeps the static candidate instead of rendering nothing.
export function apply(placement, picked, answer) {
  const candidates = (placement && placement.candidates) || [];
  const candidate = candidates.filter(function (item) {
    return item.li === answer.line_item_id;
  })[0];
  if (!candidate) {
    return picked;
  }
  const creatives = candidate.creatives || [];
  const creative =
    creatives.filter(function (item) {
      return item.id === answer.creative_id;
    })[0] || picked.creative;
  return Object.assign({}, picked, {
    candidate: candidate,
    creative: creative,
    propensity: Number.isFinite(answer.propensity) ? answer.propensity : picked.propensity
  });
}
