// Consent reducer (docs/RUNTIME-PROTOCOL.md §4.5). Missing CMP or malformed = denied.

export function createConsent() {
  return { status: "Unknown", personalDataAllowed: false };
}

const GRANTED = { status: "Granted", personalDataAllowed: true };
const DENIED = { status: "Denied", personalDataAllowed: false };

export function transition(state, event) {
  const name = typeof event === "string" ? event : event && event.type;
  const status = state.status;

  if (status === "Unknown" && name === "DENY") {
    return { state: DENIED, effects: [] };
  }
  if ((status === "Unknown" || status === "Denied") && name === "GRANT") {
    return { state: GRANTED, effects: status === "Denied" ? [{ type: "start_first_party_ids" }] : [] };
  }
  if (status === "Granted" && name === "DENY") {
    return { state: DENIED, effects: [{ type: "delete_first_party_storage" }] };
  }
  if (status === "Granted" && name === "UPDATE") {
    return event && event.allowed === false
      ? { state: DENIED, effects: [{ type: "delete_first_party_storage" }] }
      : { state: GRANTED, effects: [] };
  }
  return { state, effects: [{ type: "emit_error", reason: "illegal_transition", from: status, event: name }] };
}

/// `strict` shops only measure with full consent; `aggregate`/`full` always measure.
export function canSendEvents(shopMode, consentStatus) {
  return shopMode === "aggregate" || shopMode === "full" ? true : consentStatus === "Granted";
}
