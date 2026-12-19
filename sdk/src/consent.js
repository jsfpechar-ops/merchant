// Equativ consent waterfall (docs/AD-SERVING.md §2).
// GPP -> TCF v2.2 -> Consent Mode v2 -> CMP adapters. No answer or unreadable = denied.

import { OOS_STORAGE_KEY } from "./stock-shield.js";
import { clearPendingLanding } from "./traffic.js";
import { uuidV7 } from "./transport.js";

export const CONSENT_DENIED = {
  consent_state: "denied",
  gdpr_applies: "unknown",
  consent_string_status: "none",
  cmp_id: 0,
  personal_data_allowed: false
};

const VISITOR_KEY = "sc_vid";
const SESSION_KEY = "sc_sid";
const VISITOR_TTL = 7 * 24 * 60 * 60 * 1000;
const SESSION_TTL = 30 * 60 * 1000;
const ORDER = ["shoptet", "cookiebot", "cookieyes", "onetrust", "didomi"];

function denied(overrides) {
  return Object.assign({}, CONSENT_DENIED, overrides || {});
}

function granted(overrides) {
  return Object.assign(
    {
      consent_state: "granted",
      gdpr_applies: "yes",
      consent_string_status: "valid",
      cmp_id: 0,
      personal_data_allowed: true
    },
    overrides || {}
  );
}

function asPurposes(raw) {
  if (Array.isArray(raw)) {
    return raw.map(Number);
  }
  if (typeof raw === "number") {
    const out = [];
    for (let bit = 0; bit < 32; bit += 1) {
      if ((raw >> bit) & 1) {
        out.push(bit + 1);
      }
    }
    return out;
  }
  if (raw && typeof raw === "object") {
    return Object.keys(raw)
      .filter((key) => raw[key] === true)
      .map(Number);
  }
  return null;
}

function purposesOf(source) {
  if (!source || typeof source !== "object") {
    return null;
  }
  const candidates = [
    source.purposeConsents,
    source.purpose_consents,
    source.consents,
    source.purpose && source.purpose.consents
  ];
  for (let i = 0; i < candidates.length; i += 1) {
    if (candidates[i] !== undefined && candidates[i] !== null) {
      return asPurposes(candidates[i]);
    }
  }
  return null;
}

function satisfies(purposes, personalized) {
  const need = personalized ? [1, 4, 7] : [1, 7];
  return need.every((purpose) => purposes.indexOf(purpose) !== -1);
}

function capture() {
  const box = { called: false };
  return {
    box,
    callback(data, success) {
      box.called = true;
      box.data = data;
      box.success = success;
    }
  };
}

function ask(api, args, position) {
  const sink = capture();
  const call = args.slice();
  call.splice(position, 0, sink.callback);
  let direct;
  try {
    direct = api.apply(null, call);
  } catch (error) {
    return { failed: true };
  }
  if (sink.box.called) {
    return { data: sink.box.data, success: sink.box.success };
  }
  return direct && typeof direct === "object" ? { data: direct, success: true } : null;
}

function readGpp(win) {
  const api = win && win.__gpp;
  if (typeof api !== "function") {
    return null;
  }
  const ping = ask(api, ["ping"], 1);
  const cmpId = ping && ping.data && Number.isFinite(ping.data.cmpId) ? ping.data.cmpId : 0;
  const section = ask(api, ["getSection", "tcfeuv2"], 1);

  if (!section || section.failed || section.success === false) {
    return section && section.success === false
      ? null
      : denied({ consent_string_status: "malformed", gdpr_applies: "yes", cmp_id: cmpId });
  }

  const data = section.data || {};
  const raw = data.sectionData === undefined ? data : data.sectionData;
  const decoded =
    typeof raw === "string"
      ? typeof win.__scDecodeConsentString === "function"
        ? win.__scDecodeConsentString(raw)
        : null
      : raw;

  const purposes = purposesOf(decoded);
  if (!purposes) {
    return denied({ consent_string_status: "malformed", gdpr_applies: "yes", cmp_id: cmpId });
  }
  const resolved = decoded && Number.isFinite(decoded.cmpId) ? decoded.cmpId : cmpId;
  const applies = decoded && decoded.gdprApplies === false ? "no" : "yes";
  return satisfies(purposes, win && win.__scPersonalized === true)
    ? granted({ gdpr_applies: applies, cmp_id: resolved })
    : denied({ consent_string_status: "valid", gdpr_applies: applies, cmp_id: resolved });
}

function readTcf(win) {
  const api = win && win.__tcfapi;
  if (typeof api !== "function") {
    return null;
  }
  const result = ask(api, ["getTCData", 2], 2);
  if (!result || result.failed) {
    return denied({ consent_string_status: "malformed", gdpr_applies: "yes" });
  }
  const data = result.data;
  if (!data || typeof data !== "object") {
    return null;
  }
  const cmpId = Number.isFinite(data.cmpId) ? data.cmpId : 0;
  const purposes = purposesOf(data);
  if (!purposes) {
    return denied({ consent_string_status: "malformed", cmp_id: cmpId, gdpr_applies: "yes" });
  }
  if (data.gdprApplies === false) {
    return denied({
      consent_state: "aggregate",
      consent_string_status: "valid",
      gdpr_applies: "no",
      cmp_id: cmpId
    });
  }
  return satisfies(purposes, win && win.__scPersonalized === true)
    ? granted({ cmp_id: cmpId })
    : denied({ consent_string_status: "valid", gdpr_applies: "yes", cmp_id: cmpId });
}

function readMode(win) {
  const layer = win && win.dataLayer;
  if (!Array.isArray(layer)) {
    return null;
  }
  let latest = null;
  for (let i = 0; i < layer.length; i += 1) {
    const entry = layer[i];
    if (Array.isArray(entry) && entry[0] === "consent" && entry[2] && typeof entry[2] === "object") {
      latest = entry[2];
    }
  }
  if (!latest) {
    return null;
  }
  const overrides = { consent_string_status: "none", gdpr_applies: "unknown" };
  return latest.ad_storage === "granted" && latest.analytics_storage === "granted"
    ? granted(overrides)
    : denied(overrides);
}

const ADAPTERS = {
  shoptet(win) {
    const consent = win.shoptet && win.shoptet.cookieConsent;
    if (!consent || typeof consent !== "object") {
      return null;
    }
    return consent.personalisation === true && consent.analytics === true;
  },
  cookiebot(win) {
    const consent = win.Cookiebot && win.Cookiebot.consent;
    return consent ? consent.marketing === true && consent.statistics === true : null;
  },
  cookieyes(win) {
    if (typeof win.getCkyConsent !== "function") {
      return null;
    }
    let consent;
    try {
      consent = win.getCkyConsent();
    } catch (error) {
      return null;
    }
    const categories = (consent && consent.categories) || {};
    return categories.advertisement === undefined ? null : categories.advertisement === true;
  },
  onetrust(win) {
    const groups = win.OnetrustActiveGroups;
    return typeof groups === "string" ? groups.indexOf(",C0004,") !== -1 : null;
  },
  didomi(win) {
    const didomi = win.Didomi;
    if (!didomi || typeof didomi.getUserStatus !== "function") {
      return null;
    }
    let status;
    try {
      status = didomi.getUserStatus();
    } catch (error) {
      return null;
    }
    const consent = status && status.purposes && status.purposes.consent;
    return consent && consent.enabled !== undefined ? consent.enabled === true : null;
  }
};

function readCmp(win, adapters) {
  const wanted =
    Array.isArray(adapters) && adapters.length > 0
      ? ORDER.filter((name) => adapters.indexOf(name) !== -1)
      : ORDER;
  for (let i = 0; i < wanted.length; i += 1) {
    const allowed = ADAPTERS[wanted[i]](win || {});
    if (allowed === null) {
      continue;
    }
    const overrides = { consent_string_status: "none" };
    return allowed ? granted(overrides) : denied(overrides);
  }
  return null;
}

export function readConsent(win, adapters) {
  try {
    return (
      readGpp(win) || readTcf(win) || readMode(win) || readCmp(win, adapters) || denied()
    );
  } catch (error) {
    return denied();
  }
}

function parse(raw) {
  if (typeof raw !== "string" || raw.length === 0) {
    return null;
  }
  try {
    const parsed = JSON.parse(raw);
    return parsed && typeof parsed.id === "string" && Number.isFinite(parsed.exp) ? parsed : null;
  } catch (error) {
    return null;
  }
}

/// First-party identifiers on the shop domain; never touched without consent.
export function FirstPartyIdStore(storage, options) {
  const opts = options || {};
  const nowFn = typeof opts.nowFn === "function" ? opts.nowFn : () => Date.now();
  const uuidFn = typeof opts.uuidFn === "function" ? opts.uuidFn : (ms) => uuidV7(ms);
  const session = opts.sessionStorage;
  const win = opts.win;

  const live = (key) => {
    const stored = parse(storage.getItem(key));
    return stored && stored.exp > nowFn() ? stored.id : null;
  };

  return {
    getOrCreateIds(allowed) {
      if (!allowed) {
        return { visitor_id: null, session_id: null };
      }
      const now = nowFn();
      let visitor = live(VISITOR_KEY);
      if (!visitor) {
        visitor = uuidFn(now);
        storage.setItem(VISITOR_KEY, JSON.stringify({ id: visitor, exp: now + VISITOR_TTL }));
      }
      const session = live(SESSION_KEY) || uuidFn(now);
      storage.setItem(SESSION_KEY, JSON.stringify({ id: session, exp: now + SESSION_TTL }));
      return { visitor_id: visitor, session_id: session };
    },
    wipe() {
      storage.removeItem(VISITOR_KEY);
      storage.removeItem(SESSION_KEY);
      try {
        if (session && typeof session.removeItem === "function") {
          session.removeItem(OOS_STORAGE_KEY);
        }
      } catch (error) {
        // A blocked sessionStorage must never block withdrawal.
      }
      clearPendingLanding(win);
    }
  };
}
