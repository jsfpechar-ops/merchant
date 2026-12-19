import test from "node:test";
import assert from "node:assert/strict";

import { createGaBridge } from "../src/ga-bridge.js";

function promotion(overrides) {
  return Object.assign(
    {
      impressionId: "imp-1",
      campaignId: 20,
      promotionName: "Spring sale",
      creativeName: "hero",
      placementId: 10,
      slotIndex: 0
    },
    overrides || {}
  );
}

test("no-op when neither gtag nor dataLayer exists", () => {
  const win = {};
  const bridge = createGaBridge(win, {});
  assert.equal(bridge.isActive(), false);
  assert.equal(bridge.viewPromotion(promotion()), false);
  assert.equal(win.dataLayer, undefined, "the bridge must never define window.dataLayer");
  assert.equal(win.gtag, undefined);
});

test("pushes exactly one view_promotion per impression", () => {
  const win = { dataLayer: [] };
  const bridge = createGaBridge(win, {});
  assert.equal(bridge.isActive(), true);

  assert.equal(bridge.viewPromotion(promotion()), true);
  assert.equal(bridge.viewPromotion(promotion()), false);
  assert.equal(win.dataLayer.length, 1);
  assert.deepEqual(win.dataLayer[0], {
    event: "view_promotion",
    promotion_id: "20",
    promotion_name: "Spring sale",
    creative_name: "hero",
    creative_slot: "10:0"
  });
});

test("select_promotion is emitted per click", () => {
  const win = { dataLayer: [] };
  const bridge = createGaBridge(win, {});
  assert.equal(bridge.selectPromotion(promotion()), true);
  assert.equal(bridge.selectPromotion(promotion()), true);
  assert.equal(win.dataLayer.length, 2);
  assert.equal(win.dataLayer[1].event, "select_promotion");
});

test("view_item_list is once per impression and carries items", () => {
  const win = { dataLayer: [] };
  const bridge = createGaBridge(win, {});
  const input = {
    impressionId: "imp-2",
    placementId: 10,
    listName: "Sponsored products",
    productId: "SKU-991",
    campaignId: 20,
    slotIndex: 3
  };
  assert.equal(bridge.viewItemList(input), true);
  assert.equal(bridge.viewItemList(input), false);
  assert.deepEqual(win.dataLayer[0], {
    event: "view_item_list",
    item_list_id: "10",
    item_list_name: "Sponsored products",
    items: [{ item_id: "SKU-991", index: 3, promotion_id: "20" }]
  });
});

test("respects the prefix and send_to settings", () => {
  const win = { dataLayer: [] };
  const bridge = createGaBridge(win, { prefix: "sc_", sendTo: "G-ABC123" });
  bridge.viewPromotion(promotion());
  assert.equal(win.dataLayer[0].event, "sc_view_promotion");
  assert.equal(win.dataLayer[0].send_to, "G-ABC123");
});

test("only the configured events are pushed", () => {
  const win = { dataLayer: [] };
  const bridge = createGaBridge(win, { events: ["view_promotion"] });
  assert.equal(bridge.viewPromotion(promotion()), true);
  assert.equal(bridge.selectPromotion(promotion()), false);
  assert.equal(win.dataLayer.length, 1);
});

test("uses gtag when the shop already has it", () => {
  const calls = [];
  const win = { gtag: (...args) => calls.push(args) };
  const bridge = createGaBridge(win, {});
  bridge.viewPromotion(promotion());
  assert.equal(calls.length, 1);
  assert.equal(calls[0][0], "event");
  assert.equal(calls[0][1], "view_promotion");
  assert.equal(calls[0][2].promotion_id, "20");
});

test("never adds UTM parameters or link fields", () => {
  const win = { dataLayer: [] };
  const bridge = createGaBridge(win, {});
  bridge.viewPromotion(promotion());
  const serialized = JSON.stringify(win.dataLayer[0]);
  assert.equal(serialized.includes("utm_"), false);
  assert.equal(serialized.includes("link_url"), false);
});

test("enabled false disables the bridge", () => {
  const win = { dataLayer: [] };
  const bridge = createGaBridge(win, { enabled: false });
  assert.equal(bridge.isActive(), false);
  assert.equal(bridge.viewPromotion(promotion()), false);
  assert.equal(win.dataLayer.length, 0);
});
