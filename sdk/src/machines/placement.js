// Placement (docs/RUNTIME-PROTOCOL.md §4.2). State is { status, retries }.

export const PLACEMENT_MAX_CREATIVE_RETRIES = 2;

export function createPlacement() {
  return { status: "Discovered", retries: 0 };
}

const T = {
  "Discovered:ANCHOR_MISSING": "WaitingForAnchor",
  "Discovered:ANCHOR_FOUND": "Deciding",
  "WaitingForAnchor:ANCHOR_FOUND": "Deciding",
  "WaitingForAnchor:ANCHOR_TIMEOUT": "Collapsed",
  "Deciding:CANDIDATE_CHOSEN": "Rendering",
  "Deciding:NO_CANDIDATE": "Collapsed",
  "Rendering:CREATIVE_LOADED": "Rendered",
  "Rendered:REVOKED": "Revoked",
  "Revoked:REDECIDE": "Deciding",
  "Collapsed:NEW_CANDIDATE_AVAILABLE": "Deciding"
};

const DESTROYABLE = ["Rendered", "Collapsed", "WaitingForAnchor", "Rendering"];
const EFFECTS = {
  "WaitingForAnchor:ANCHOR_TIMEOUT": [{ type: "emit_error", reason: "anchor_missing" }]
};

export function transition(state, event) {
  const name = typeof event === "string" ? event : event && event.type;
  const status = state.status;
  const retries = state.retries || 0;
  const illegal = {
    state,
    effects: [{ type: "emit_error", reason: "illegal_transition", from: status, event: name }]
  };

  if (status === "Destroyed") {
    return illegal;
  }
  if (name === "DESTROY") {
    return DESTROYABLE.indexOf(status) === -1
      ? illegal
      : { state: { status: "Destroyed", retries }, effects: [] };
  }
  if (status === "Rendering" && name === "IMAGE_FAILED") {
    return retries < PLACEMENT_MAX_CREATIVE_RETRIES
      ? { state: { status: "Rendering", retries: retries + 1 }, effects: [{ type: "try_next_creative" }] }
      : { state: { status: "Collapsed", retries }, effects: [{ type: "emit_error", reason: "render_failed" }] };
  }
  const next = T[status + ":" + name];
  if (!next) {
    return illegal;
  }
  return { state: { status: next, retries: name === "CANDIDATE_CHOSEN" ? 0 : retries }, effects: EFFECTS[status + ":" + name] || [] };
}
