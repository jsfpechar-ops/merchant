import test from "node:test";
import assert from "node:assert/strict";

import { createImpression, transition } from "../src/machines/impression.js";

const IMPRESSION_ID = "0193c1e0-0000-7000-8000-000000000002";

test("creation emits render exactly once", () => {
  const created = createImpression(IMPRESSION_ID);
  assert.equal(created.state.status, "Rendered");
  assert.equal(created.state.emittedRender, true);
  assert.deepEqual(created.effects, [
    { type: "emit_event", eventType: "render", impressionId: IMPRESSION_ID }
  ]);
});

test("leaving view cancels the viewability timer", () => {
  const created = createImpression(IMPRESSION_ID);
  const inView = transition(created.state, "ENTER_VIEW");
  assert.equal(inView.state.status, "InView");
  assert.deepEqual(inView.effects, [{ type: "start_viewability_timer" }]);

  const left = transition(inView.state, "LEAVE_VIEW");
  assert.equal(left.state.status, "Rendered");
  assert.deepEqual(left.effects, [{ type: "cancel_viewability_timer" }]);
});

test("tab hidden also resets viewability", () => {
  const inView = transition(createImpression(IMPRESSION_ID).state, "ENTER_VIEW").state;
  const hidden = transition(inView, "TAB_HIDDEN");
  assert.equal(hidden.state.status, "Rendered");
  assert.deepEqual(hidden.effects, [{ type: "cancel_viewability_timer" }]);
});

test("viewability is emitted at most once", () => {
  let state = transition(createImpression(IMPRESSION_ID).state, "ENTER_VIEW").state;
  const first = transition(state, "VIEWABILITY_MET");
  assert.equal(first.state.status, "Viewable");
  assert.equal(first.state.emittedViewable, true);
  assert.deepEqual(first.effects, [
    { type: "emit_event", eventType: "viewable", impressionId: IMPRESSION_ID }
  ]);

  const second = transition(first.state, "VIEWABILITY_MET");  assert.deepEqual(second.effects, []);
});

test("second click is a repeat, not a billable click", () => {
  const created = createImpression(IMPRESSION_ID);
  const first = transition(created.state, "CLICK");
  assert.equal(first.state.status, "Clicked");
  assert.ok(first.effects.some((effect) => effect.type === "emit_event" && effect.eventType === "click"));
  assert.ok(first.effects.some((effect) => effect.type === "append_landing_fragment"));

  const second = transition(first.state, "CLICK");
  assert.equal(second.state.status, "Clicked");
  assert.ok(second.effects.every((effect) => effect.type !== "emit_event"));
  assert.deepEqual(second.effects, [
    { type: "repeat_click_ignored", impressionId: IMPRESSION_ID }
  ]);
});

test("click before viewable is still billable once", () => {
  const state = transition(createImpression(IMPRESSION_ID).state, "ENTER_VIEW").state;
  const clicked = transition(state, "CLICK");
  assert.equal(clicked.state.emittedClick, true);
  assert.ok(clicked.effects.some((effect) => effect.eventType === "click"));
});

test("END is terminal", () => {
  let state = transition(createImpression(IMPRESSION_ID).state, "ENTER_VIEW").state;
  const ended = transition(state, "END");
  assert.equal(ended.state.status, "Ended");
  assert.deepEqual(ended.effects, [{ type: "cancel_viewability_timer" }]);

  for (const event of ["ENTER_VIEW", "LEAVE_VIEW", "TAB_HIDDEN", "VIEWABILITY_MET", "CLICK", "END"]) {
    const step = transition(ended.state, event);
    assert.equal(step.state.status, "Ended");
    assert.equal(step.effects[0].reason, "illegal_transition");
  }
});
