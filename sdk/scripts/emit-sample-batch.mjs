// Emits the checked-in wire fixtures consumed by crates/core/tests/sdk_contract.rs.
// Run with: node scripts/emit-sample-batch.mjs

import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { buildIncomingEvent, splitBatches, uuidV7 } from "../src/transport.js";

const HERE = dirname(fileURLToPath(import.meta.url));
const FIXTURE = join(HERE, "..", "test", "fixtures", "sample-batches.json");

const NOW_MS = Date.parse("2026-12-14T12:00:00.000Z");
const CLIENT_TIME = "2026-12-14T12:00:00.000Z";

function randomFilled(size) {
  const bytes = new Uint8Array(size);
  for (let i = 0; i < size; i += 1) {
    bytes[i] = (i * 37 + 11) % 256;
  }
  return bytes;
}

function ids() {
  return {
    event_id: uuidV7(NOW_MS, randomFilled),
    impression_id: uuidV7(NOW_MS, randomFilled)
  };
}

function baseFields(overrides) {
  const id = ids();
  return Object.assign(
    {
      event_id: id.event_id,
      client_time: CLIENT_TIME,
      event_type: "render",
      placement_id: 10,
      format: "hero_carousel",
      campaign_id: 20,
      line_item_id: 30,
      creative_id: 40,
      sponsor_id: 0,
      product_id: "",
      slot_index: 0,
      impression_id: id.impression_id,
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

const aggregateEvents = [
  buildIncomingEvent(baseFields()),
  buildIncomingEvent(baseFields({ event_type: "viewable", page_path: "/kategorie/psi" })),
  buildIncomingEvent(
    baseFields({ event_type: "click", page_type: "category", page_path: "/kategorie/psi" })
  )
];

const visitorId = uuidV7(NOW_MS, randomFilled);
const sessionId = uuidV7(NOW_MS, randomFilled);
const grantedEvents = [
  buildIncomingEvent(
    baseFields({
      consent_state: "granted",
      personal_data_allowed: true,
      visitor_id: visitorId,
      session_id: sessionId,
      consent_string_status: "valid",
      cmp_id: 300
    })
  ),
  buildIncomingEvent(
    baseFields({
      event_type: "add_to_cart",
      page_type: "product",
      page_path: "/produkt/krmivo",
      product_id: "SKU-991",
      slot_index: 2,
      consent_state: "granted",
      personal_data_allowed: true,
      visitor_id: visitorId,
      session_id: sessionId
    })
  )
];

const aggregateBatches = splitBatches({
  tenantId: 1,
  shopId: 2,
  seqStart: 1,
  droppedN: 0,
  sdkVersion: "0.1.0",
  events: aggregateEvents
}).map((raw) => JSON.parse(raw));

const grantedBatches = splitBatches({
  tenantId: 1,
  shopId: 2,
  seqStart: 1,
  droppedN: 1,
  sdkVersion: "0.1.0",
  events: grantedEvents
}).map((raw) => JSON.parse(raw));

const fixture = aggregateBatches.concat(grantedBatches);

mkdirSync(dirname(FIXTURE), { recursive: true });
writeFileSync(FIXTURE, JSON.stringify(fixture, null, 2) + "\n", "utf8");
process.stdout.write(FIXTURE + "\n");
