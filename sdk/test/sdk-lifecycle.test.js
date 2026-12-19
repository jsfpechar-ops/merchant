import test from "node:test";
import assert from "node:assert/strict";

import { transition, LIFECYCLE_INITIAL } from "../src/machines/sdk-lifecycle.js";

function apply(state, events) {
  let current = state;
  const effects = [];
  for (const event of events) {
    const step = transition(current, event);
    current = step.state;
    effects.push(...step.effects);
  }
  return { state: current, effects };
}

test("boots to ready and applies a newer version", () => {
  const run = apply(LIFECYCLE_INITIAL, ["SCRIPT_LOADED", "SETUP_VALID", "VERSION_NEWER", "SETUP_APPLIED"]);
  assert.equal(run.state, "Ready");
  assert.ok(run.effects.some((effect) => effect.type === "redecide_affected"));
});

test("keeps the same version without leaving Ready", () => {
  const run = apply(LIFECYCLE_INITIAL, ["SCRIPT_LOADED", "SETUP_VALID", "VERSION_SAME"]);
  assert.equal(run.state, "Ready");
});

test("kill switches from SetupResolving, Ready and Updating", () => {
  for (const path of [
    ["SCRIPT_LOADED"],
    ["SCRIPT_LOADED", "SETUP_VALID"],
    ["SCRIPT_LOADED", "SETUP_VALID", "VERSION_NEWER"]
  ]) {
    const run = apply(LIFECYCLE_INITIAL, path.concat(["KILL"]));
    assert.equal(run.state, "Killed");
    assert.ok(run.effects.some((effect) => effect.type === "remove_all_ads"));
    assert.ok(run.effects.some((effect) => effect.type === "emit_killed"));
  }
});

test("bfcache suspend and restore restarts impressions", () => {
  const run = apply(LIFECYCLE_INITIAL, [
    "SCRIPT_LOADED",
    "SETUP_VALID",
    "PAGE_HIDE",
    "PAGE_SHOW_PERSISTED"
  ]);
  assert.equal(run.state, "Ready");
  assert.ok(run.effects.some((effect) => effect.type === "check_version"));
  assert.ok(run.effects.some((effect) => effect.type === "start_new_impressions"));
});

test("no setup becomes Dormant and reports no_setup", () => {
  const run = apply(LIFECYCLE_INITIAL, ["SCRIPT_LOADED", "SETUP_FAILED"]);
  assert.equal(run.state, "Dormant");
  assert.deepEqual(run.effects[0], { type: "emit_error", reason: "no_setup" });
});

test("SPA navigation cycles through Navigating", () => {
  const run = apply(LIFECYCLE_INITIAL, ["SCRIPT_LOADED", "SETUP_VALID", "SPA_NAVIGATE", "PLACEMENTS_RESET"]);
  assert.equal(run.state, "Ready");
});

test("terminal states reject every event without throwing", () => {
  const terminalPaths = [
    ["SCRIPT_LOADED", "KILL"],
    ["SCRIPT_LOADED", "SETUP_FAILED"]
  ];
  const events = [
    "SCRIPT_LOADED",
    "SETUP_VALID",
    "SETUP_FAILED",
    "KILL",
    "VERSION_SAME",
    "VERSION_NEWER",
    "SETUP_APPLIED",
    "PAGE_HIDE",
    "PAGE_SHOW_PERSISTED",
    "SPA_NAVIGATE",
    "PLACEMENTS_RESET",
    "NOT_AN_EVENT"
  ];
  for (const path of terminalPaths) {
    const terminal = apply(LIFECYCLE_INITIAL, path).state;
    for (const event of events) {
      const step = transition(terminal, event);
      assert.equal(step.state, terminal);
      assert.equal(step.effects[0].reason, "illegal_transition");
      assert.equal(step.effects[0].from, terminal);
      assert.equal(step.effects[0].event, event);
    }
  }
});

test("illegal transitions are reported, never thrown", () => {
  const step = transition("Booting", "KILL");
  assert.equal(step.state, "Booting");
  assert.equal(step.effects[0].reason, "illegal_transition");
});
