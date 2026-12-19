// Build-only readable-source gzip budgets enforced by `scripts/build.mjs` and `test/build.test.js`.
// Kept outside `src/constants.js` so build guards are never shipped inside the shopper SDK bundle.

export const LOADER_MAX_GZIP_BYTES = 1536;

export const SDK_MAX_GZIP_BYTES = 22528;

// The five remaining formats plus their two helpers ship as a second readable file that only pages
// using one of them fetch, so the base bundle keeps its guard (docs/adr/0003).
export const FORMATS_MAX_GZIP_BYTES = 6144;

// Optional live-decision transport chunk (fetched only when a placement opts in with `live: true`).
export const DECISION_CHUNK_MAX_GZIP_BYTES = 2048;

export const CORE_CHUNK_MAX_GZIP_BYTES = 4096;

// Merchant-only anchor picker & Smart Auto-Page Recognizer (`?sc_picker=1` preview flag only;
// never fetched by shoppers).
export const PICKER_MAX_GZIP_BYTES = 8192;
