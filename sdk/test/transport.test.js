import test from "node:test";
import assert from "node:assert/strict";

import {
  buildIncomingEvent,
  sanitizePagePath,
  sendPayload,
  splitBatches,
  uuidV7
} from "../src/transport.js";
import { MAX_BATCH_BYTES, MAX_BATCH_EVENTS } from "../src/constants.js";

const IMPRESSION_ID = "0193c1e0-0000-7000-8000-000000000002";

const WIRE_KEYS = [
  "event_id", "client_time", "event_type", "placement_id", "format", "campaign_id",
  "line_item_id", "creative_id", "sponsor_id", "product_id", "slot_index", "impression_id",
  "page_type", "page_path", "viewport_w", "traffic_source", "consent_state", "gdpr_applies",
  "consent_string_status", "cmp_id", "personal_data_allowed", "visitor_id", "session_id",
  "decision_source", "order_id", "revenue_minor", "currency", "verified", "setup_version",
  "creative_hash", "propensity"
];

function baseEvent(overrides) {
  return Object.assign(
    {
      event_id: "0193c1e0-0000-7000-8000-000000000001",
      client_time: "2026-12-14T12:00:00.000Z",
      event_type: "render",
      placement_id: 10,
      format: "hero_carousel",
      campaign_id: 20,
      line_item_id: 30,
      creative_id: 40,
      sponsor_id: 0,
      product_id: "",
      slot_index: 0,
      impression_id: IMPRESSION_ID,
      page_type: "home",
      page_path: "/",
      viewport_w: 1440,
      traffic_source: "direct",
      consent_state: "aggregate",
      gdpr_applies: "yes",
      consent_string_status: "none",
      cmp_id: 0,
      personal_data_allowed: false,
      visitor_id: null,
      session_id: null,
      decision_source: "static",
      order_id: "",
      revenue_minor: 0,
      currency: "CZK",
      verified: false,
      setup_version: 1842,
      creative_hash: "ab12cd34",
      propensity: 0.62
    },
    overrides || {}
  );
}

test("uuidV7 is a valid non-nil RFC 9562 identifier", () => {
  const zeroRandom = (size) => new Uint8Array(size);
  const value = uuidV7(1765713600000, zeroRandom);
  assert.match(value, /^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
  assert.notEqual(value, "00000000-0000-0000-0000-000000000000");
  assert.notEqual(uuidV7(0, zeroRandom), "00000000-0000-0000-0000-000000000000");
});

test("uuidV7 embeds the millisecond timestamp in the first 48 bits", () => {
  const value = uuidV7(1765713600000, (size) => new Uint8Array(size).fill(7));
  const hex = value.replace(/-/g, "").slice(0, 12);
  assert.equal(parseInt(hex, 16), 1765713600000 % 2 ** 48);
});

test("sanitizePagePath removes query strings and fragments", () => {
  assert.equal(sanitizePagePath("/cat?utm_source=x#top"), "/cat");
  assert.equal(sanitizePagePath("/kategorie/psi/drtici?sort=asc"), "/kategorie/psi/drtici");
  assert.equal(sanitizePagePath("/"), "/");
  assert.equal(sanitizePagePath(""), "");
});

test("sanitizePagePath truncates to the protocol limit", () => {
  const long = "/" + "a".repeat(600);
  assert.equal(sanitizePagePath(long).length, 512);
});

test("buildIncomingEvent emits exactly the server schema keys", () => {
  const event = buildIncomingEvent(baseEvent());
  assert.deepEqual(Object.keys(event).sort(), WIRE_KEYS.slice().sort());
  assert.equal(Object.keys(event).length, 31);
});

test("visitor and session ids are stripped unless consent is granted", () => {
  const aggregate = buildIncomingEvent(
    baseEvent({ visitor_id: IMPRESSION_ID, session_id: IMPRESSION_ID })
  );
  assert.equal(aggregate.visitor_id, null);
  assert.equal(aggregate.session_id, null);

  const granted = buildIncomingEvent(
    baseEvent({
      consent_state: "granted",
      personal_data_allowed: true,
      visitor_id: IMPRESSION_ID,
      session_id: IMPRESSION_ID
    })
  );
  assert.equal(granted.visitor_id, IMPRESSION_ID);
  assert.equal(granted.session_id, IMPRESSION_ID);
});

test("personal_data_allowed alone is not enough when consent is not granted", () => {
  const event = buildIncomingEvent(
    baseEvent({ consent_state: "aggregate", personal_data_allowed: true, visitor_id: IMPRESSION_ID })
  );
  assert.equal(event.visitor_id, null);
});

test("splitBatches never exceeds the count limit", () => {
  const events = [];
  for (let i = 0; i < 120; i += 1) {
    events.push(buildIncomingEvent(baseEvent()));
  }
  const batches = splitBatches({
    tenantId: 1,
    shopId: 2,
    seqStart: 1,
    droppedN: 0,
    sdkVersion: "0.1.0",
    events
  });
  assert.ok(batches.length >= 2);
  const encoder = new TextEncoder();
  let total = 0;
  for (const batch of batches) {
    const parsed = JSON.parse(batch);
    assert.ok(parsed.events.length <= MAX_BATCH_EVENTS);
    assert.ok(encoder.encode(batch).length <= MAX_BATCH_BYTES);
    total += parsed.events.length;
  }
  assert.equal(total, 120);
  batches.forEach((batch, index) => {
    assert.equal(JSON.parse(batch).seq, index + 1);
  });
});

test("splitBatches splits large payloads under the byte budget", () => {
  const bigProduct = "p".repeat(128);
  const bigPath = "/" + "k".repeat(500);
  const events = [];
  for (let i = 0; i < 120; i += 1) {
    events.push(
      buildIncomingEvent(baseEvent({ product_id: bigProduct, page_path: bigPath }))
    );
  }
  const batches = splitBatches({
    tenantId: 1,
    shopId: 2,
    seqStart: 1,
    droppedN: 7,
    sdkVersion: "0.1.0",
    events
  });
  const encoder = new TextEncoder();
  assert.ok(batches.length > 2);
  let total = 0;
  for (const batch of batches) {
    assert.ok(encoder.encode(batch).length <= MAX_BATCH_BYTES);
    assert.ok(JSON.parse(batch).events.length <= MAX_BATCH_EVENTS);
    total += JSON.parse(batch).events.length;
  }
  assert.equal(total, 120);
  assert.equal(JSON.parse(batches[0]).dropped_n, 7);
  assert.equal(JSON.parse(batches[1]).dropped_n, 0);
});

test("splitBatches applies dropped_n only to the first batch", () => {
  const events = [buildIncomingEvent(baseEvent()), buildIncomingEvent(baseEvent())];
  const batches = splitBatches({
    tenantId: 1,
    shopId: 2,
    seqStart: 40,
    droppedN: 3,
    sdkVersion: "0.1.0",
    events
  });
  assert.equal(batches.length, 1);
  const parsed = JSON.parse(batches[0]);
  assert.equal(parsed.seq, 40);
  assert.equal(parsed.dropped_n, 3);
});

test("sendPayload maps transport outcomes", async () => {
  const accepted = await sendPayload("https://e.example.eu/v1/e", "{}", {
    sendBeacon: () => true
  });
  assert.equal(accepted, "ok");

  const ok = await sendPayload("https://e.example.eu/v1/e", "{}", {
    sendBeacon: () => false,
    fetchFn: async () => ({ status: 204 })
  });
  assert.equal(ok, "ok");

  const drop = await sendPayload("https://e.example.eu/v1/e", "{}", {
    sendBeacon: () => false,
    fetchFn: async () => ({ status: 400 })
  });
  assert.equal(drop, "drop_4xx");

  const retry = await sendPayload("https://e.example.eu/v1/e", "{}", {
    sendBeacon: () => false,
    fetchFn: async () => ({ status: 503 })
  });
  assert.equal(retry, "retry_5xx");

  const network = await sendPayload("https://e.example.eu/v1/e", "{}", {
    sendBeacon: () => false,
    fetchFn: async () => {
      throw new Error("offline");
    }
  });
  assert.equal(network, "retry_5xx");
});
