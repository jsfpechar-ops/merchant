import test from "node:test";
import assert from "node:assert/strict";

import { createOutbox, transition } from "../src/machines/outbox.js";
import { EVENT_FLUSH_COUNT, MAX_BATCH_EVENTS } from "../src/constants.js";

function enqueue(state, payload) {
  return transition(state, { type: "ENQUEUE", payload });
}

test("auto-flushes at twenty events", () => {
  let state = createOutbox();
  for (let i = 0; i < EVENT_FLUSH_COUNT - 1; i += 1) {
    const step = enqueue(state, { n: i });
    assert.equal(step.state.status, "Buffering");
    assert.equal(step.effects.length, 0);
    state = step.state;
  }
  const flushed = enqueue(state, { n: EVENT_FLUSH_COUNT - 1 });
  assert.equal(flushed.state.status, "Flushing");
  assert.equal(flushed.state.seq, 1);
  assert.equal(flushed.state.inFlight.length, EVENT_FLUSH_COUNT);
  assert.equal(flushed.state.queue.length, 0);
  assert.equal(flushed.effects[0].type, "send_batch");
  assert.ok(flushed.effects[0].events.length <= MAX_BATCH_EVENTS);
});

test("explicit flush trigger is a no-op when the queue is empty", () => {
  const step = transition(createOutbox(), "FLUSH_TRIGGER");
  assert.equal(step.effects.length, 0);
  assert.equal(step.state.seq, 0);
});

test("4xx drops the batch without retrying", () => {
  let state = createOutbox();
  for (let i = 0; i < 3; i += 1) {
    state = enqueue(state, { n: i }).state;
  }
  state = transition(state, "FLUSH_TRIGGER").state;
  assert.equal(state.status, "Flushing");

  const failed = transition(state, "SEND_4XX");
  assert.equal(failed.state.status, "Buffering");
  assert.equal(failed.state.inFlight.length, 0);
  assert.equal(failed.state.droppedN, 3);
  assert.equal(failed.effects.length, 0);
});

test("5xx retries once and drops on the second failure", () => {
  let state = createOutbox();
  for (let i = 0; i < 4; i += 1) {
    state = enqueue(state, { n: i }).state;
  }
  state = transition(state, "FLUSH_TRIGGER").state;

  const retry = transition(state, "SEND_5XX_OR_NETWORK");
  assert.equal(retry.state.status, "RetryOnce");
  assert.equal(retry.effects[0].type, "retry_batch");

  const dropped = transition(retry.state, "SEND_FAILED");
  assert.equal(dropped.state.status, "Buffering");
  assert.equal(dropped.state.inFlight.length, 0);
  assert.equal(dropped.state.droppedN, 4);
});

test("a successful send clears in-flight and resets dropped count", () => {
  let state = createOutbox();
  for (let i = 0; i < 5; i += 1) {
    state = enqueue(state, { n: i }).state;
  }
  state = transition(state, "FLUSH_TRIGGER").state;
  state = transition(state, "SEND_5XX_OR_NETWORK").state;
  const ok = transition(state, "SEND_OK");
  assert.equal(ok.state.status, "Buffering");
  assert.equal(ok.state.droppedN, 0);
  assert.equal(ok.state.inFlight.length, 0);
});

test("illegal transitions are reported, never thrown", () => {
  const step = transition(createOutbox(), "SEND_OK");
  assert.equal(step.state.status, "Buffering");
  assert.equal(step.effects[0].reason, "illegal_transition");
});
