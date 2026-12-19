// Client outbox (docs/RUNTIME-PROTOCOL.md §4.4). Memory only, never device storage.

import { EVENT_FLUSH_COUNT, MAX_BATCH_EVENTS } from "../constants.js";

export function createOutbox() {
  return { status: "Buffering", queue: [], inFlight: [], seq: 0, droppedN: 0 };
}

function begin(state, queue) {
  const batch = queue.slice(0, MAX_BATCH_EVENTS);
  return {
    state: Object.assign({}, state, {
      status: "Flushing",
      queue: queue.slice(MAX_BATCH_EVENTS),
      inFlight: batch,
      seq: state.seq + 1
    }),
    effects: [{ type: "send_batch", seq: state.seq + 1, events: batch }]
  };
}

function settle(state, dropped) {
  return {
    state: Object.assign({}, state, {
      status: "Buffering",
      inFlight: [],
      droppedN: dropped ? state.droppedN + state.inFlight.length : 0
    }),
    effects: []
  };
}

export function transition(state, event) {
  const name = typeof event === "string" ? event : event && event.type;
  const status = state.status;
  const illegal = {
    state,
    effects: [{ type: "emit_error", reason: "illegal_transition", from: status, event: name }]
  };

  if (status === "Buffering" && name === "ENQUEUE") {
    const queue = state.queue.concat([event.payload]);
    return queue.length >= EVENT_FLUSH_COUNT ? begin(state, queue) : { state: Object.assign({}, state, { queue }), effects: [] };
  }
  if (status === "Buffering" && name === "FLUSH_TRIGGER") {
    return state.queue.length === 0 ? { state, effects: [] } : begin(state, state.queue);
  }
  if ((status === "Flushing" || status === "RetryOnce") && name === "SEND_OK") {
    return settle(state, false);
  }
  if (status === "Flushing" && name === "SEND_4XX") {
    return settle(state, true);
  }
  if (status === "Flushing" && name === "SEND_5XX_OR_NETWORK") {
    return {
      state: Object.assign({}, state, { status: "RetryOnce" }),
      effects: [{ type: "retry_batch", seq: state.seq }]
    };
  }
  if (status === "RetryOnce" && name === "SEND_FAILED") {
    return settle(state, true);
  }
  return illegal;
}
