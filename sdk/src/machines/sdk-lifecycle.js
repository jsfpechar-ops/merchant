// SDK lifecycle (docs/RUNTIME-PROTOCOL.md §4.1). Illegal transitions are reported, never thrown.

export const LIFECYCLE_INITIAL = "Booting";
export const LIFECYCLE_TERMINAL = ["Killed", "Dormant"];

const T = {
  Booting: { SCRIPT_LOADED: "SetupResolving" },
  SetupResolving: { SETUP_VALID: "Ready", SETUP_FAILED: "Dormant", KILL: "Killed" },
  Ready: { VERSION_SAME: "Ready", VERSION_NEWER: "Updating", KILL: "Killed", PAGE_HIDE: "Suspended", SPA_NAVIGATE: "Navigating" },
  Updating: { SETUP_APPLIED: "Ready", KILL: "Killed" },
  Suspended: { PAGE_SHOW_PERSISTED: "Ready" },
  Navigating: { PLACEMENTS_RESET: "Ready" }
};

const E = {
  "SetupResolving:SETUP_FAILED": [{ type: "emit_error", reason: "no_setup" }],
  "Updating:SETUP_APPLIED": [{ type: "redecide_affected" }],
  "Suspended:PAGE_SHOW_PERSISTED": [{ type: "check_version" }, { type: "start_new_impressions" }]
};

export function transition(state, event) {
  const name = typeof event === "string" ? event : event && event.type;
  const row = T[state];
  if (LIFECYCLE_TERMINAL.indexOf(state) !== -1 || !row || !(name in row)) {
    return { state, effects: [{ type: "emit_error", reason: "illegal_transition", from: state, event: name }] };
  }
  const effects = name === "KILL" ? [{ type: "remove_all_ads" }, { type: "emit_killed" }] : E[state + ":" + name] || [];
  return { state: row[name], effects };
}
