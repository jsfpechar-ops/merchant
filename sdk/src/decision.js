// Browser decisioning (docs/RUNTIME-PROTOCOL.md §3.2). Pure: no DOM, no storage.

import { DECISION_EXPIRY_MS } from "./constants.js";

const TIERS = [1, 2, 3, 4];

function clamp(value, min, max) {
  if (!Number.isFinite(value)) {
    return min;
  }
  return value < min ? min : value > max ? max : value;
}

function when(value) {
  if (!value) {
    return null;
  }
  const ms = Date.parse(value);
  return Number.isFinite(ms) ? ms : null;
}

function present(value) {
  return value !== undefined && value !== null;
}

function pacing(candidate) {
  const p = candidate.pacing;
  if (!present(p) || !Number.isFinite(p) || p >= 1) {
    return 1;
  }
  return p <= 0 ? 0 : p;
}

function capped(candidate, context, freqCounts) {
  const cap = candidate.freq_cap;
  if (!cap || !present(cap.max)) {
    return false;
  }
  if (context.personalDataAllowed) {
    return ((freqCounts && freqCounts[candidate.li]) || 0) >= cap.max;
  }
  return candidate.strict_cap === true;
}

/// Line-item `targeting.page_type` is a compiled eligibility filter: absent or empty targeting keeps
/// every existing setup eligible, a value confines the line item to that page type.
function pageAllowed(candidate, context) {
  const targeting = candidate.targeting;
  if (!targeting || typeof targeting.page_type !== "string" || targeting.page_type.length === 0) {
    return true;
  }
  return targeting.page_type === context.pageType;
}

function eligible(candidate, context, nowMs, shown, freqCounts) {
  const start = when(candidate.start);
  const end = when(candidate.end);
  return (
    !candidate.exhausted &&
    candidate.in_stock !== false &&
    (start === null || nowMs >= start) &&
    (end === null || nowMs <= end) &&
    pageAllowed(candidate, context) &&
    (!candidate.requires_consent || context.personalDataAllowed === true) &&
    !capped(candidate, context, freqCounts) &&
    !(shown && shown.has(candidate.li)) &&
    Array.isArray(candidate.creatives) &&
    candidate.creatives.length > 0
  );
}

/// Picks one item and returns it with the probability it was chosen with.
function weighted(items, weightOf, random) {
  let total = 0;
  for (let i = 0; i < items.length; i += 1) {
    const w = weightOf(items[i]);
    if (Number.isFinite(w) && w > 0) {
      total += w;
    }
  }
  if (total <= 0) {
    return { item: items[0], share: 1 / Math.max(items.length, 1) };
  }
  let threshold = random() * total;
  for (let i = 0; i < items.length; i += 1) {
    const w = weightOf(items[i]);
    if (!Number.isFinite(w) || w <= 0) {
      continue;
    }
    threshold -= w;
    if (threshold <= 0) {
      return { item: items[i], share: w / total };
    }
  }
  return { item: items[items.length - 1], share: 1 / items.length };
}

function choose(candidate, random, nowMs, source) {
  const creatives = candidate.creatives.filter((item) => Number.isFinite(item.p));
  const picked = weighted(creatives.length > 0 ? creatives : candidate.creatives, (item) => item.p, random);
  const probability = pacing(candidate) * picked.share;
  return {
    candidate,
    creative: picked.item,
    propensity: clamp(probability, 1e-6, 1.0),
    decisionSource: source,
    expiresAtMs: nowMs + DECISION_EXPIRY_MS
  };
}

export function decidePlacement(input) {
  const spec = input || {};
  const setup = spec.setup;
  const placement = spec.placement;
  const context = spec.context || {};
  const nowMs = spec.serverNowMs;
  const random = typeof spec.rng === "function" ? spec.rng : Math.random;
  const shown = spec.memoryShownIds;
  const freqCounts = spec.freqCounts || {};

  if (!setup || !placement || !Number.isFinite(nowMs) || setup.kill === true) {
    return null;
  }
  const validUntil = when(setup.valid_until);
  if (validUntil !== null && nowMs > validUntil) {
    return null;
  }
  if ((placement.page_types || []).indexOf(context.pageType) === -1) {
    return null;
  }
  if (Array.isArray(placement.devices) && placement.devices.indexOf(context.deviceClass) === -1) {
    return null;
  }

  const candidates = placement.candidates || [];
  const fallbackId = placement.fallback;
  // The named House fallback is a last resort, never a tier competitor.
  const pool = candidates.filter((item) => !present(fallbackId) || item.li !== fallbackId);
  const usable = pool.filter((item) => eligible(item, context, nowMs, shown, freqCounts));

  for (let t = 0; t < TIERS.length; t += 1) {
    const tier = usable.filter((item) => item.tier === TIERS[t]);
    if (tier.length === 0) {
      continue;
    }
    const passing = tier.filter((item) => {
      const p = pacing(item);
      return p >= 1 || random() < p;
    });
    if (passing.length === 0) {
      continue;
    }
    const picked = weighted(passing, (item) => item.weight, random);
    const creatives = picked.item.creatives.filter((item) => Number.isFinite(item.p));
    const creative = weighted(
      creatives.length > 0 ? creatives : picked.item.creatives,
      (item) => item.p,
      random
    );
    return {
      candidate: picked.item,
      creative: creative.item,
      propensity: clamp(pacing(picked.item) * picked.share * creative.share, 1e-6, 1.0),
      decisionSource: "static",
      expiresAtMs: nowMs + DECISION_EXPIRY_MS
    };
  }

  if (present(fallbackId)) {
    const fallback = candidates.filter(
      (item) =>
        item.li === fallbackId &&
        !item.exhausted &&
        item.in_stock !== false &&
        Array.isArray(item.creatives) &&
        item.creatives.length > 0
    );
    if (fallback.length > 0) {
      return choose(fallback[0], random, nowMs, "fallback");
    }
  }
  return null;
}
