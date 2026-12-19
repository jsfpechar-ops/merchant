// Tiny async loader served as `sc.js`. It appends the immutable, content-hashed SDK build.
// Kept under 1.5 KB gzipped so it costs a shop almost nothing.

(function () {
  var script = document.currentScript;
  var base = script && script.src ? script.src.replace(/sc\.js(\?[^#]*)?$/, "") : "";
  var head = document.head || document.documentElement;
  // A merchant preview loads the picker instead of the storefront SDK: shoppers never fetch it.
  var search = (window.location && window.location.search) || "";
  var hash = (window.location && window.location.hash) || "";
  var picker = search.indexOf("sc_picker=1") !== -1 || hash.indexOf("#sc-picker=1") !== -1;
  // The base bundle publishes the on-demand format chunk URL before it boots, so a page whose
  // setup carries one of the five remaining formats can fetch it without another lookup.
  window.__scFormatChunk = base + "__SC_FORMATS_FILE__";
  // Fetched only by a page whose setup carries a placement with `live: true`.
  window.__scDecisionChunk = base + "__SC_DECISION_FILE__";
  var sdk = document.createElement("script");
  sdk.async = true;
  sdk.src = base + (picker ? "__SC_PICKER_FILE__" : "__SC_SDK_FILE__");
  if (picker) {
    head.appendChild(sdk);
    return;
  }
  var core = document.createElement("script");
  core.async = true;
  core.src = base + "__SC_CORE_FILE__";
  core.onerror = function () {
    window.__scCoreReady = true;
    if (window.__scBaseReady) {
      window.__scBaseReady();
    }
  };
  head.appendChild(core);
  head.appendChild(sdk);
})();
