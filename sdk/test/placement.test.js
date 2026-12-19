import test from "node:test";
import assert from "node:assert/strict";

import { createPlacement, transition } from "../src/machines/placement.js";

function statusOf(state) {
  return state.status;
}

test("anchor present decides immediately", () => {
  let state = createPlacement();
  let step = transition(state, "ANCHOR_FOUND");
  assert.equal(step.state.status, "Deciding");
  step = transition(step.state, "CANDIDATE_CHOSEN");
  assert.equal(step.state.status, "Rendering");
});

test("late anchor is picked up while waiting", () => {
  let state = createPlacement();
  state = transition(state, "ANCHOR_MISSING").state;
  assert.equal(state.status, "WaitingForAnchor");
  state = transition(state, "ANCHOR_FOUND").state;
  assert.equal(state.status, "Deciding");
});

test("three second anchor timeout collapses with anchor_missing", () => {
  const waiting = transition(createPlacement(), "ANCHOR_MISSING").state;
  const step = transition(waiting, "ANCHOR_TIMEOUT");
  assert.equal(step.state.status, "Collapsed");
  assert.deepEqual(step.effects[0], { type: "emit_error", reason: "anchor_missing" });
});

test("image failures retry twice then collapse with render_failed", () => {
  let state = transition(createPlacement(), "ANCHOR_FOUND").state;
  state = transition(state, "CANDIDATE_CHOSEN").state;

  const first = transition(state, "IMAGE_FAILED");
  assert.equal(first.state.status, "Rendering");
  assert.equal(first.state.retries, 1);
  assert.equal(first.effects[0].type, "try_next_creative");

  const second = transition(first.state, "IMAGE_FAILED");
  assert.equal(second.state.status, "Rendering");
  assert.equal(second.state.retries, 2);

  const third = transition(second.state, "IMAGE_FAILED");
  assert.equal(third.state.status, "Collapsed");
  assert.deepEqual(third.effects[0], { type: "emit_error", reason: "render_failed" });
});

test("rendered can be revoked and re-decided", () => {
  let state = transition(createPlacement(), "ANCHOR_FOUND").state;
  state = transition(state, "CANDIDATE_CHOSEN").state;
  state = transition(state, "CREATIVE_LOADED").state;
  assert.equal(statusOf(state), "Rendered");
  state = transition(state, "REVOKED").state;
  assert.equal(statusOf(state), "Revoked");
  state = transition(state, "REDECIDE").state;
  assert.equal(statusOf(state), "Deciding");
});

test("collapsed placement re-decides when a candidate appears", () => {
  let state = transition(createPlacement(), "ANCHOR_FOUND").state;
  state = transition(state, "NO_CANDIDATE").state;
  assert.equal(statusOf(state), "Collapsed");
  state = transition(state, "NEW_CANDIDATE_AVAILABLE").state;
  assert.equal(statusOf(state), "Deciding");
});

test("destroyed is terminal for every event", () => {
  let state = transition(createPlacement(), "ANCHOR_FOUND").state;
  state = transition(state, "CANDIDATE_CHOSEN").state;
  state = transition(state, "CREATIVE_LOADED").state;
  state = transition(state, "DESTROY").state;
  assert.equal(statusOf(state), "Destroyed");

  for (const event of [
    "ANCHOR_FOUND",
    "ANCHOR_MISSING",
    "ANCHOR_TIMEOUT",
    "CANDIDATE_CHOSEN",
    "NO_CANDIDATE",
    "CREATIVE_LOADED",
    "IMAGE_FAILED",
    "REVOKED",
    "REDECIDE",
    "NEW_CANDIDATE_AVAILABLE",
    "DESTROY"
  ]) {
    const step = transition(state, event);
    assert.equal(statusOf(step.state), "Destroyed");
    assert.equal(step.effects[0].reason, "illegal_transition");
  }
});

test("reducer never mutates its input state", () => {
  const state = createPlacement();
  const snapshot = JSON.stringify(state);
  transition(state, "ANCHOR_FOUND");
  transition(state, "ANCHOR_MISSING");
  assert.equal(JSON.stringify(state), snapshot);
});
