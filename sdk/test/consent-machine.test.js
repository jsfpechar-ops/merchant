import test from "node:test";
import assert from "node:assert/strict";

import { canSendEvents, createConsent, transition } from "../src/machines/consent.js";

test("unknown starts denied-by-default", () => {
  const state = createConsent();
  assert.equal(state.status, "Unknown");
  assert.equal(state.personalDataAllowed, false);
});

test("first grant starts first-party identifiers", () => {
  let state = transition(createConsent(), "DENY").state;
  assert.equal(state.status, "Denied");
  const granted = transition(state, "GRANT");
  assert.equal(granted.state.status, "Granted");
  assert.equal(granted.state.personalDataAllowed, true);
  assert.deepEqual(granted.effects, [{ type: "start_first_party_ids" }]);
});

test("withdrawal deletes first-party storage immediately", () => {
  const granted = transition(createConsent(), "GRANT").state;
  const denied = transition(granted, "DENY");
  assert.equal(denied.state.status, "Denied");
  assert.equal(denied.state.personalDataAllowed, false);
  assert.deepEqual(denied.effects, [{ type: "delete_first_party_storage" }]);
});

test("update that loses consent downgrades to denied and wipes storage", () => {
  const granted = transition(createConsent(), "GRANT").state;
  const updated = transition(granted, { type: "UPDATE", allowed: false });
  assert.equal(updated.state.status, "Denied");
  assert.deepEqual(updated.effects, [{ type: "delete_first_party_storage" }]);
});

test("update that keeps consent stays granted", () => {
  const granted = transition(createConsent(), "GRANT").state;
  const updated = transition(granted, { type: "UPDATE", allowed: true });
  assert.equal(updated.state.status, "Granted");
  assert.deepEqual(updated.effects, []);
});

test("strict shops only measure with granted consent", () => {
  assert.equal(canSendEvents("strict", "Denied"), false);
  assert.equal(canSendEvents("strict", "Unknown"), false);
  assert.equal(canSendEvents("strict", "Granted"), true);
});

test("aggregate and full shops always measure", () => {
  assert.equal(canSendEvents("aggregate", "Denied"), true);
  assert.equal(canSendEvents("full", "Unknown"), true);
});

test("illegal transitions are reported, never thrown", () => {
  const denied = transition(createConsent(), "DENY").state;
  const step = transition(denied, "UPDATE");
  assert.equal(step.state.status, "Denied");
  assert.equal(step.effects[0].reason, "illegal_transition");
});
