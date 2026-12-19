// GA4 bridge (docs/ARCHITECTURE.md §9a). Only pushes to an existing gtag/dataLayer and
// never touches links, because internal UTMs overwrite the shop's real traffic source.

export const GA_DEFAULT_EVENTS = [
  "view_promotion",
  "select_promotion",
  "view_item_list",
  "select_item"
];

const ONCE = ["view_promotion", "view_item_list"];

export function createGaBridge(win, config) {
  const source = win || {};
  const cfg = Object.assign(
    { enabled: true, prefix: "", sendTo: null, events: GA_DEFAULT_EVENTS },
    config || {}
  );
  const hasGtag = typeof source.gtag === "function";
  const allowed = Array.isArray(cfg.events) ? cfg.events : GA_DEFAULT_EVENTS;
  const active = cfg.enabled !== false && (hasGtag || Array.isArray(source.dataLayer));
  const seen = new Set();

  function send(name, params) {
    if (!active || allowed.indexOf(name) === -1) {
      return false;
    }
    const payload = Object.assign({}, params);
    if (cfg.sendTo) {
      payload.send_to = cfg.sendTo;
    }
    const eventName = (cfg.prefix || "") + name;
    if (hasGtag) {
      source.gtag("event", eventName, payload);
    } else {
      source.dataLayer.push(Object.assign({ event: eventName }, payload));
    }
    return true;
  }

  function once(name, impressionId, params) {
    if (ONCE.indexOf(name) === -1) {
      return send(name, params);
    }
    const key = name + ":" + String(impressionId);
    if (seen.has(key) || !send(name, params)) {
      return false;
    }
    seen.add(key);
    return true;
  }

  const promotion = (spec) => ({
    promotion_id: String(spec.campaignId),
    promotion_name: spec.promotionName || "",
    creative_name: spec.creativeName || "",
    creative_slot: String(spec.placementId) + ":" + String(spec.slotIndex)
  });

  const items = (spec) => [
    {
      item_id: String(spec.productId || ""),
      index: spec.slotIndex,
      promotion_id: String(spec.campaignId)
    }
  ];

  return {
    isActive: () => active,
    hasSeen: (name, impressionId) => seen.has(name + ":" + String(impressionId)),
    viewPromotion: (spec) => once("view_promotion", (spec || {}).impressionId, promotion(spec || {})),
    selectPromotion: (spec) => send("select_promotion", promotion(spec || {})),
    viewItemList: (spec) =>
      once("view_item_list", (spec || {}).impressionId, {
        item_list_id: String((spec || {}).placementId),
        item_list_name: (spec || {}).listName || "",
        items: items(spec || {})
      }),
    selectItem: (spec) =>
      send("select_item", {
        item_list_id: String((spec || {}).placementId),
        item_list_name: (spec || {}).listName || "",
        items: items(spec || {})
      })
  };
}
