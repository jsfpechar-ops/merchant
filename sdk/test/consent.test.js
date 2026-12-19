import test from "node:test";
import assert from "node:assert/strict";

import { FirstPartyIdStore, readConsent } from "../src/consent.js";

function gppWin(sectionData, extra) {
  const win = Object.assign(
    {
      __gpp(command, callback) {
        if (command === "ping") {
          callback({ cmpId: 300, cmpStatus: "loaded" }, true);
          return undefined;
        }
        if (command === "getSection") {
          callback({ sectionId: "tcfeuv2", sectionData }, true);
          return undefined;
        }
        callback(undefined, false);
        return undefined;
      }
    },
    extra || {}
  );
  return win;
}

function tcfWin(tcData) {
  return {
    __tcfapi(command, version, callback) {
      assert.equal(command, "getTCData");
      assert.equal(version, 2);
      callback(tcData, true);
    }
  };
}

test("GPP wins over TCF when both are present", () => {
  const win = gppWin({ purposeConsents: [1, 7], gdprApplies: true, cmpId: 300 }, {
    __tcfapi(command, version, callback) {
      callback({ gdprApplies: true, cmpId: 1, purpose: { consents: {} } }, true);
    }
  });
  const consent = readConsent(win, ["gpp", "tcf"]);
  assert.equal(consent.consent_state, "granted");
  assert.equal(consent.consent_string_status, "valid");
  assert.equal(consent.cmp_id, 300);
});

test("GPP without purpose 7 denies", () => {
  const win = gppWin({ purposeConsents: [1], gdprApplies: true, cmpId: 300 });
  const consent = readConsent(win, ["gpp"]);
  assert.equal(consent.consent_state, "denied");
  assert.equal(consent.personal_data_allowed, false);
  assert.equal(consent.consent_string_status, "valid");
});

test("an unreadable GPP string is malformed and denied", () => {
  const win = gppWin("CP9vXYZ");
  const consent = readConsent(win, ["gpp"]);
  assert.equal(consent.consent_string_status, "malformed");
  assert.equal(consent.personal_data_allowed, false);
  assert.equal(consent.consent_state, "denied");
});

test("malformed TCF is denied with a malformed status", () => {
  const win = tcfWin({ gdprApplies: true, cmpId: 1, tcString: "garbage" });
  const consent = readConsent(win, ["tcf"]);
  assert.equal(consent.consent_string_status, "malformed");
  assert.equal(consent.personal_data_allowed, false);
});

test("TCF with purposes 1 and 7 grants consent", () => {
  const win = tcfWin({ gdprApplies: true, cmpId: 45, purpose: { consents: { 1: true, 7: true } } });
  const consent = readConsent(win, ["tcf"]);
  assert.equal(consent.consent_state, "granted");
  assert.equal(consent.cmp_id, 45);
  assert.equal(consent.gdpr_applies, "yes");
});

test("TCF without purpose 7 denies", () => {
  const win = tcfWin({ gdprApplies: true, cmpId: 45, purpose: { consents: { 1: true } } });
  const consent = readConsent(win, ["tcf"]);
  assert.equal(consent.consent_state, "denied");
  assert.equal(consent.consent_string_status, "valid");
});

test("Consent Mode v2 grants when no GPP or TCF is present", () => {
  const win = {
    dataLayer: [["consent", "default", { ad_storage: "denied" }], ["consent", "update", { ad_storage: "granted", analytics_storage: "granted" }]]
  };
  const consent = readConsent(win, ["gcm"]);
  assert.equal(consent.consent_state, "granted");
  assert.equal(consent.personal_data_allowed, true);
  assert.equal(consent.consent_string_status, "none");
});

test("Consent Mode v2 denies when storage is denied", () => {
  const win = { dataLayer: [["consent", "update", { ad_storage: "denied", analytics_storage: "granted" }]] };
  const consent = readConsent(win, ["gcm"]);
  assert.equal(consent.consent_state, "denied");
  assert.equal(consent.personal_data_allowed, false);
});

test("Shoptet adapter grants when personalisation and analytics are on", () => {
  const win = { shoptet: { cookieConsent: { personalisation: true, analytics: true } } };
  const consent = readConsent(win, ["shoptet"]);
  assert.equal(consent.consent_state, "granted");
});

test("Shoptet adapter denies when analytics is off", () => {
  const win = { shoptet: { cookieConsent: { personalisation: true, analytics: false } } };
  const consent = readConsent(win, ["shoptet"]);
  assert.equal(consent.consent_state, "denied");
  assert.equal(consent.personal_data_allowed, false);
});

test("Cookiebot adapter requires marketing and statistics", () => {
  const granted = readConsent({ Cookiebot: { consent: { marketing: true, statistics: true } } }, [
    "cookiebot"
  ]);
  assert.equal(granted.consent_state, "granted");

  const denied = readConsent({ Cookiebot: { consent: { marketing: true, statistics: false } } }, [
    "cookiebot"
  ]);
  assert.equal(denied.consent_state, "denied");
});

test("CookieYes, OneTrust and Didomi adapters are read", () => {
  assert.equal(
    readConsent({ getCkyConsent: () => ({ categories: { advertisement: true } }) }, ["cookieyes"])
      .consent_state,
    "granted"
  );
  assert.equal(
    readConsent({ OnetrustActiveGroups: ",C0001,C0004," }, ["onetrust"]).consent_state,
    "granted"
  );
  assert.equal(
    readConsent({ OnetrustActiveGroups: ",C0001,C0002," }, ["onetrust"]).consent_state,
    "denied"
  );
  assert.equal(
    readConsent({ Didomi: { getUserStatus: () => ({ purposes: { consent: { enabled: true } } }) } }, [
      "didomi"
    ]).consent_state,
    "granted"
  );
});

test("missing CMP is denied", () => {
  const consent = readConsent({}, ["shoptet", "gpp", "tcf", "gcm"]);
  assert.deepEqual(consent, {
    consent_state: "denied",
    gdpr_applies: "unknown",
    consent_string_status: "none",
    cmp_id: 0,
    personal_data_allowed: false
  });
});

test("a throwing CMP never breaks the page", () => {
  const win = {
    __tcfapi() {
      throw new Error("cmp exploded");
    }
  };
  const consent = readConsent(win, ["tcf"]);
  assert.equal(consent.consent_state, "denied");
});

function memoryStorage() {
  const map = new Map();
  return {
    calls: [],
    getItem(key) {
      this.calls.push(["getItem", key]);
      return map.has(key) ? map.get(key) : null;
    },
    setItem(key, value) {
      this.calls.push(["setItem", key]);
      map.set(key, value);
    },
    removeItem(key) {
      this.calls.push(["removeItem", key]);
      map.delete(key);
    }
  };
}

test("FirstPartyIdStore never touches storage without consent", () => {
  const storage = memoryStorage();
  const store = FirstPartyIdStore(storage, { nowFn: () => 1000 });
  const ids = store.getOrCreateIds(false);
  assert.equal(ids.visitor_id, null);
  assert.equal(ids.session_id, null);
  assert.deepEqual(storage.calls, []);
});

test("FirstPartyIdStore creates and reuses first-party identifiers", () => {
  const storage = memoryStorage();
  let now = 1000;
  const store = FirstPartyIdStore(storage, {
    nowFn: () => now,
    uuidFn: (ms) => "00000000-0000-7000-8000-00000000000" + (ms === 1000 ? "1" : "2")
  });
  const first = store.getOrCreateIds(true);
  assert.equal(first.visitor_id, "00000000-0000-7000-8000-000000000001");
  const second = store.getOrCreateIds(true);
  assert.equal(second.visitor_id, first.visitor_id);
  assert.equal(second.session_id, first.session_id);

  now = 1000 + 31 * 60 * 1000;
  const third = store.getOrCreateIds(true);
  assert.equal(third.visitor_id, first.visitor_id);
  assert.notEqual(third.session_id, first.session_id);
});

test("FirstPartyIdStore wipes identifiers on withdrawal", () => {
  const storage = memoryStorage();
  const store = FirstPartyIdStore(storage, {
    nowFn: () => 1000,
    uuidFn: () => "00000000-0000-7000-8000-000000000001"
  });
  store.getOrCreateIds(true);
  store.wipe();
  const keys = storage.calls.filter((call) => call[0] === "removeItem").map((call) => call[1]);
  assert.deepEqual(keys.sort(), ["sc_sid", "sc_vid"]);
  assert.equal(storage.getItem("sc_vid"), null);
});

test("FirstPartyIdStore wipes the sold-out mirror on consent withdrawal", () => {
  const storage = memoryStorage();
  const session = memoryStorage();
  const store = FirstPartyIdStore(storage, {
    nowFn: () => 1000,
    uuidFn: () => "00000000-0000-7000-8000-000000000001",
    sessionStorage: session
  });
  store.getOrCreateIds(true);
  session.setItem("_sc_oos", JSON.stringify({ "sku-A": { ext_id: "sku-A", exp: 2000 } }));

  store.wipe();

  const keys = session.calls.filter((call) => call[0] === "removeItem").map((call) => call[1]);
  assert.deepEqual(keys, ["_sc_oos"], "the ephemeral sold-out mirror is device storage too");
  assert.equal(session.getItem("_sc_oos"), null);
});

test("a blocked sessionStorage never blocks the withdrawal wipe", () => {
  const storage = memoryStorage();
  const hostile = {
    removeItem() {
      throw new Error("SecurityError");
    }
  };
  const store = FirstPartyIdStore(storage, { nowFn: () => 1000, sessionStorage: hostile });
  store.wipe();
  const keys = storage.calls.filter((call) => call[0] === "removeItem").map((call) => call[1]);
  assert.deepEqual(keys.sort(), ["sc_sid", "sc_vid"]);
});

test("FirstPartyIdStore wipes a __sc_clk: handoff on withdrawal without clobbering host window.name", () => {
  const storage = memoryStorage();
  const ownWin = { name: '__sc_clk:{"imp":"0193c8a4-b200-7000-8000-000000000099","ts":1000}' };
  FirstPartyIdStore(storage, { nowFn: () => 1000, win: ownWin }).wipe();
  assert.equal(ownWin.name, "");

  const hostWin = { name: "theme_drawer_state" };
  FirstPartyIdStore(storage, { nowFn: () => 1000, win: hostWin }).wipe();
  assert.equal(hostWin.name, "theme_drawer_state");
});
