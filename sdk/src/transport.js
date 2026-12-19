// `/v1/e` wire format (crates/core/src/event.rs). Exact keys, zero extras: the collector
// uses deny_unknown_fields, so an added field becomes HTTP 400.

import {
  EVENT_SCHEMA_V1,
  MAX_BATCH_BYTES,
  MAX_BATCH_EVENTS,
  MAX_PAGE_PATH_LEN,
  SDK_VERSION
} from "./constants.js";

const PASSED = ["event_id", "client_time", "event_type", "format", "impression_id", "page_type", "consent_state", "gdpr_applies", "consent_string_status", "decision_source"];
const COUNTS = ["placement_id", "campaign_id", "line_item_id", "creative_id", "sponsor_id", "slot_index", "viewport_w", "cmp_id", "revenue_minor", "setup_version"];
const STRINGS = ["product_id", "traffic_source", "order_id", "currency", "creative_hash"];

function randomBytes(size) {
  const bytes = new Uint8Array(size);
  const web = typeof globalThis !== "undefined" ? globalThis.crypto : null;
  if (web && web.getRandomValues) {
    web.getRandomValues(bytes);
    return bytes;
  }
  for (let i = 0; i < size; i += 1) {
    bytes[i] = Math.floor(Math.random() * 256);
  }
  return bytes;
}

function hex(value) {
  const text = value.toString(16);
  return text.length === 1 ? "0" + text : text;
}

/// RFC 9562 UUIDv7: 48-bit millisecond timestamp, version 7, variant 10. Never nil.
export function uuidV7(nowMs, randomBytesFn) {
  const source = (typeof randomBytesFn === "function" ? randomBytesFn : randomBytes)(16);
  const bytes = new Uint8Array(16);
  for (let i = 0; i < 16; i += 1) {
    bytes[i] = (Number(source[i]) || 0) & 0xff;
  }
  let stamp = Math.max(0, Math.floor(Number(nowMs) || 0));
  for (let i = 5; i >= 0; i -= 1) {
    bytes[i] = stamp % 256;
    stamp = Math.floor(stamp / 256);
  }
  bytes[6] = (bytes[6] & 0x0f) | 0x70;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  if (bytes.every((byte) => byte === 0)) {
    bytes[15] = 1;
  }
  let out = "";
  for (let i = 0; i < 16; i += 1) {
    out += (i === 4 || i === 6 || i === 8 || i === 10 ? "-" : "") + hex(bytes[i]);
  }
  return out;
}

/// Drops query string and fragment so search terms and UTMs never reach our servers.
export function sanitizePagePath(rawPath) {
  const raw = typeof rawPath === "string" ? rawPath : "";
  const cut = raw.search(/[?#]/);
  const path = cut === -1 ? raw : raw.slice(0, cut);
  return path.slice(0, MAX_PAGE_PATH_LEN);
}

/// Builds one event with the exact server schema and the consent identifier gate.
export function buildIncomingEvent(fields) {
  const input = fields || {};
  const out = {};
  for (const key of PASSED) {
    out[key] = input[key];
  }
  for (const key of COUNTS) {
    out[key] = Number.isFinite(input[key]) ? input[key] : 0;
  }
  for (const key of STRINGS) {
    out[key] = typeof input[key] === "string" ? input[key] : "";
  }
  out.page_path = sanitizePagePath(input.page_path);
  out.personal_data_allowed = input.personal_data_allowed === true;
  out.verified = input.verified === true;
  out.propensity = Number.isFinite(input.propensity) ? input.propensity : 1.0;
  const identified = input.consent_state === "granted" && out.personal_data_allowed;
  out.visitor_id = identified ? input.visitor_id || null : null;
  out.session_id = identified ? input.session_id || null : null;
  return out;
}

/// Splits a flush into wire-safe batches: <= 16 KiB UTF-8 and <= 100 events each.
export function splitBatches(input) {
  const spec = input || {};
  const start = Number.isFinite(spec.seqStart) ? spec.seqStart : 1;
  const events = Array.isArray(spec.events) ? spec.events : [];
  const encoder = new TextEncoder();
  const encode = (batch, seq, dropped) =>
    JSON.stringify({
      schema_version: EVENT_SCHEMA_V1,
      tenant_id: Number.isFinite(spec.tenantId) ? spec.tenantId : 0,
      shop_id: Number.isFinite(spec.shopId) ? spec.shopId : 0,
      seq,
      dropped_n: dropped,
      sdk_version: spec.sdkVersion || SDK_VERSION,
      events: batch
    });

  const batches = [];
  let dropped = Number.isFinite(spec.droppedN) ? spec.droppedN : 0;
  let current = [];
  const push = (batch) => batches.push(encode(batch, start + batches.length, batches.length === 0 ? dropped : 0));

  for (const event of events) {
    const next = current.concat([event]);
    const fits =
      next.length <= MAX_BATCH_EVENTS &&
      encoder.encode(encode(next, start + batches.length, batches.length === 0 ? dropped : 0)).length <= MAX_BATCH_BYTES;
    if (fits) {
      current = next;
      continue;
    }
    if (current.length > 0) {
      push(current);
    }
    current = [event];
    if (encoder.encode(encode(current, start + batches.length, 0)).length > MAX_BATCH_BYTES) {
      dropped += 1;
      current = [];
    }
  }
  if (current.length > 0) {
    push(current);
  }
  return batches;
}

/// sendBeacon first (survives unload), fetch fallback. Never throws.
export async function sendPayload(url, jsonBody, options) {
  const opts = options || {};
  const blob = () =>
    typeof opts.blobFactory === "function"
      ? opts.blobFactory(jsonBody)
      : typeof Blob === "function"
        ? new Blob([jsonBody], { type: "text/plain" })
        : jsonBody;

  if (typeof opts.sendBeacon === "function") {
    try {
      if (opts.sendBeacon(url, blob()) === true) {
        return "ok";
      }
    } catch (error) {
      // A refused beacon falls through to fetch.
    }
  }
  if (typeof opts.fetchFn !== "function") {
    return "retry_5xx";
  }
  try {
    const response = await opts.fetchFn(url, {
      method: "POST",
      headers: { "content-type": "text/plain" },
      body: jsonBody,
      keepalive: true
    });
    const status = response && Number.isFinite(response.status) ? response.status : 0;
    if (status >= 200 && status < 300) {
      return "ok";
    }
    return status >= 400 && status < 500 ? "drop_4xx" : "retry_5xx";
  } catch (error) {
    return "retry_5xx";
  }
}
