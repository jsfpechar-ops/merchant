// Impression (docs/RUNTIME-PROTOCOL.md §4.3). render/viewable/first-click are emitted once.

export const IMPRESSION_TERMINAL = "Ended";

export function createImpression(impressionId) {
  return {
    state: { status: "Rendered", impressionId, emittedRender: true, emittedViewable: false, emittedClick: false },
    effects: [{ type: "emit_event", eventType: "render", impressionId }]
  };
}

function moved(state, status, effects) {
  return { state: Object.assign({}, state, { status }), effects: effects || [] };
}

export function transition(state, event) {
  const name = typeof event === "string" ? event : event && event.type;
  const status = state.status;
  const id = state.impressionId;
  const illegal = {
    state,
    effects: [{ type: "emit_error", reason: "illegal_transition", from: status, event: name }]
  };

  if (status === "Ended") {
    return illegal;
  }
  if (name === "END") {
    return moved(state, "Ended", [{ type: "cancel_viewability_timer" }]);
  }
  if (status === "Rendered" && name === "ENTER_VIEW") {
    return moved(state, "InView", [{ type: "start_viewability_timer" }]);
  }
  if (status === "InView" && (name === "LEAVE_VIEW" || name === "TAB_HIDDEN")) {
    return moved(state, "Rendered", [{ type: "cancel_viewability_timer" }]);
  }
  if (status === "InView" && name === "VIEWABILITY_MET") {
    const next = moved(state, "Viewable", [{ type: "emit_event", eventType: "viewable", impressionId: id }]);
    next.state.emittedViewable = true;
    return next;
  }
  if (status === "Viewable" && name === "VIEWABILITY_MET") {
    return { state, effects: [] };
  }
  if (name === "CLICK") {
    if (status === "Clicked") {
      return { state, effects: [{ type: "repeat_click_ignored", impressionId: id }] };
    }
    if (status === "Rendered" || status === "InView" || status === "Viewable") {
      const effects = state.emittedClick ? [] : [{ type: "emit_event", eventType: "click", impressionId: id }];
      effects.push({ type: "append_landing_fragment", impressionId: id });
      const next = moved(state, "Clicked", effects);
      next.state.emittedClick = true;
      return next;
    }
  }
  return illegal;
}
