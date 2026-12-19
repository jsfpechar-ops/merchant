// Deterministic, readable SDK build (Shoptet reviews unminified source).
// Pure Node: fs, path, crypto, zlib. No bundler, no minifier, no dependencies.

import { createHash } from "node:crypto";
import { mkdirSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";
import {
  CORE_CHUNK_MAX_GZIP_BYTES,
  DECISION_CHUNK_MAX_GZIP_BYTES,
  FORMATS_MAX_GZIP_BYTES,
  LOADER_MAX_GZIP_BYTES,
  PICKER_MAX_GZIP_BYTES,
  SDK_MAX_GZIP_BYTES
} from "./budgets.mjs";

// Enforced readable-source budgets for SDK v1 (AGENTS.md §4, docs/adr/0004).
// Imported from `scripts/budgets.mjs` so build and tests share a single source of truth without
// bundling build-time constants into the shopper SDK.
const SDK_GZIP_BUDGET = SDK_MAX_GZIP_BYTES;
const LOADER_GZIP_BUDGET = LOADER_MAX_GZIP_BYTES;
const FORMATS_GZIP_BUDGET = FORMATS_MAX_GZIP_BYTES;
const CORE_GZIP_BUDGET = CORE_CHUNK_MAX_GZIP_BYTES;
const PICKER_GZIP_BUDGET = PICKER_MAX_GZIP_BYTES;
const SDK_FILE = "sc.js";
const LOADER_PLACEHOLDER = "__SC_SDK_FILE__";
const FORMATS_PLACEHOLDER = "__SC_FORMATS_FILE__";
const PICKER_FILE = "sc.picker.js";
const PICKER_PLACEHOLDER = "__SC_PICKER_FILE__";
const DECISION_PLACEHOLDER = "__SC_DECISION_FILE__";
const CORE_PLACEHOLDER = "__SC_CORE_FILE__";
const CORE_MODULES = ["ga-bridge.js", "viewability.js"];
const CORE_CHUNK = ["constants.js"].concat(CORE_MODULES);

// The optional live-decision transport. A page only fetches it when a placement carries
// `live: true` and the setup's `decision_url` is `https:`, so the base bundle keeps its guard.
const DECISION_CHUNK = ["live.js"];
const DECISION_GZIP_BUDGET = DECISION_CHUNK_MAX_GZIP_BYTES;

// The merchant-only anchor picker. It is a separate one-shot bundle: a shopper's page never fetches
// it, so it may carry its own copy of the safe DOM builder.
const PICKER_MODULES = ["picker.js", "renderers/safe-dom.js"];

// The five remaining formats plus the two helpers only they import. They ship as a second readable
// file that the SDK fetches on demand, so the base bundle keeps its gzip guard (docs/adr/0003).
// Format string -> module -> export name.
const FORMAT_CHUNK = [
  ["skyscraper", "renderers/skyscraper.js", "renderSkyscraper"],
  ["pdp_sponsored", "renderers/pdp-sponsored.js", "renderPdpSponsored"],
  ["thank_you_offer", "renderers/thank-you-offer.js", "renderThankYouOffer"],
  ["corner_card", "renderers/corner-card.js", "renderCornerCard"],
  ["native_tile", "renderers/native-tile.js", "renderNativeTile"]
];
const FORMAT_CHUNK_SUPPORT = ["renderers/format-parts.js", "renderers/format-rules.js"];

function formatChunkIds() {
  return FORMAT_CHUNK.map((entry) => entry[1]).concat(FORMAT_CHUNK_SUPPORT);
}

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = join(HERE, "..");
const SRC = join(ROOT, "src");
const DIST = join(ROOT, "dist");

function listJsFiles(dir) {
  const out = [];
  for (const entry of readdirSync(dir).sort()) {
    const full = join(dir, entry);
    if (statSync(full).isDirectory()) {
      out.push(...listJsFiles(full));
    } else if (entry.endsWith(".js")) {
      out.push(full);
    }
  }
  return out;
}

function moduleId(file) {
  return relative(SRC, file).split(sep).join("/");
}

function resolveImport(fromId, specifier) {
  const fromDir = dirname(fromId);
  const joined = fromDir === "." ? specifier : fromDir + "/" + specifier;
  const parts = [];
  for (const segment of joined.split("/")) {
    if (segment === "." || segment === "") {
      continue;
    }
    if (segment === "..") {
      parts.pop();
    } else {
      parts.push(segment);
    }
  }
  return parts.join("/");
}

// Prose comments are dropped from the deployed bundle to stay inside the gzip budget.
// The scanner understands strings, template literals and regex literals, so `https:\/\/`
// inside a pattern is never mistaken for a comment. Formatting and naming are untouched.
const REGEX_PRECEDERS = "([{,;:=!&|?+-*%<>~^/";

function stripComments(code) {
  let out = "";
  let prev = "";
  let i = 0;

  const copyQuoted = (quote) => {
    out += quote;
    i += 1;
    while (i < code.length) {
      const ch = code[i];
      out += ch;
      if (ch === "\\") {
        i += 1;
        if (i < code.length) {
          out += code[i];
          i += 1;
        }
        continue;
      }
      i += 1;
      if (ch === quote) {
        break;
      }
    }
    prev = quote;
  };

  const copyRegex = () => {
    out += "/";
    i += 1;
    let inClass = false;
    while (i < code.length) {
      const ch = code[i];
      if (ch === "\\") {
        out += ch + (code[i + 1] || "");
        i += 2;
        continue;
      }
      out += ch;
      i += 1;
      if (ch === "[") {
        inClass = true;
      } else if (ch === "]") {
        inClass = false;
      } else if (ch === "/" && !inClass) {
        break;
      } else if (ch === "\n") {
        break;
      }
    }
    while (i < code.length && /[a-z]/i.test(code[i])) {
      out += code[i];
      i += 1;
    }
    prev = "/";
  };

  while (i < code.length) {
    const ch = code[i];
    if (ch === '"' || ch === "'" || ch === "`") {
      copyQuoted(ch);
      continue;
    }
    if (ch === "/" && code[i + 1] === "/") {
      while (i < code.length && code[i] !== "\n") {
        i += 1;
      }
      continue;
    }
    if (ch === "/" && code[i + 1] === "*") {
      i += 2;
      while (i < code.length && !(code[i] === "*" && code[i + 1] === "/")) {
        i += 1;
      }
      i += 2;
      continue;
    }
    if (ch === "/" && (prev === "" || REGEX_PRECEDERS.indexOf(prev) !== -1)) {
      copyRegex();
      continue;
    }
    out += ch;
    i += 1;
    if (!/\s/.test(ch)) {
      prev = ch;
    }
  }
  return out
    .split("\n")
    .map((line) => line.replace(/\s+$/, ""))
    .filter((line) => line.trim().length > 0)
    .join("\n");
}

function transformImports(code, id) {
  if (id === "entry.js") {
    code = code
      .replace(
        'import { observeViewability } from "./viewability.js";',
        "const { observeViewability } = global.__scCore || global.__scCoreFallback;"
      )
      .replace(
        'import { createGaBridge } from "./ga-bridge.js";',
        "const { createGaBridge } = global.__scCore || global.__scCoreFallback;"
      );
  }
  return code.replace(
    /^[ \t]*import\s*\{([\s\S]*?)\}\s*from\s*["']([^"']+)["'];?[ \t]*$/gm,
    (match, names, specifier) => {
      const bound = names
        .split(",")
        .map((name) => name.trim())
        .filter((name) => name.length > 0)
        .map((name) => {
          const parts = name.split(/\s+as\s+/);
          return parts.length === 2 ? parts[0] + ": " + parts[1] : name;
        })
        .join(", ");
      return "const { " + bound + ' } = require("' + resolveImport(id, specifier) + '");';
    }
  );
}

function transformExports(code, needed) {
  const exported = [];
  const body = code.replace(
    /\bexport\s+(async\s+function|function|const|let|var|class)\s+([A-Za-z0-9_$]+)/g,
    (match, kind, name) => {
      exported.push(name);
      return kind + " " + name;
    }
  );
  const tail = exported
    .filter((name) => needed.has(name))
    .map((name) => "exports." + name + " = " + name + ";")
    .join("\n");
  return { body, tail };
}

// Only symbols another module (or the bundle footer) actually imports need an `exports.` line: the
// rest are test-facing names that would otherwise be paid for twice in the gzip budget.
function neededExports(sources) {
  const needed = new Map();
  for (const id of sources.keys()) {
    needed.set(id, new Set());
  }
  needed.get("entry.js").add("autoBoot");
  for (const [id, code] of sources) {
    const pattern = /^[ \t]*import\s*\{([\s\S]*?)\}\s*from\s*["']([^"']+)["']/gm;
    let match;
    while ((match = pattern.exec(code)) !== null) {
      const target = resolveImport(id, match[2]);
      const names = needed.get(target);
      if (!names) {
        continue;
      }
      for (const name of match[1].split(",")) {
        const original = name.trim().split(/\s+as\s+/)[0];
        if (original.length > 0) {
          names.add(original);
        }
      }
    }
  }
  return needed;
}

// Module bodies keep the source file's own indentation: re-indenting every line of every module
// only spends gzip budget on repeated spaces the readable-source gate never needed.
function buildModuleObject(id, code, needed) {
  const withImports = transformImports(stripComments(code), id);
  const { body, tail } = transformExports(withImports, needed);
  return "  " + JSON.stringify(id) + ": function (exports, require) {\n" + body + "\n" + tail + "\n  },";
}

function readSource(id) {
  return readFileSync(join(SRC, id), "utf8");
}

/// Every module under `src/` except the loader, with the chunk modules flagged so the base bundle
/// can leave them out and the chunk can carry them (plus the exports each module actually needs).
function loadSources() {
  const files = listJsFiles(SRC).filter(
    (file) =>
      moduleId(file) !== "loader.js" &&
      moduleId(file) !== "picker.js" &&
      DECISION_CHUNK.indexOf(moduleId(file)) === -1
  );
  const ids = files.map(moduleId);
  const sources = new Map(ids.map((id) => [id, readSource(id)]));
  const needed = neededExports(sources);
  for (const entry of FORMAT_CHUNK) {
    needed.get(entry[1]).add(entry[2]);
  }
  return { ids, sources, needed };
}

function buildSdkBundle() {
  const { ids, sources, needed } = loadSources();
  const chunked = new Set(formatChunkIds().concat(CORE_MODULES));
  const coreIds = ids.filter((id) => !chunked.has(id));
  const modules = coreIds
    .map((id) => buildModuleObject(id, sources.get(id), needed.get(id)))
    .join("\n");

  const bundle = [
    "// merchant storefront SDK " + sdkVersion() + " — readable, unminified source.",
    "(function (global) {",
    '  "use strict";',
    "  global.__scCoreFallback = {",
    "    createGaBridge: function () {",
    "      return { viewPromotion: function () {}, selectPromotion: function () {} };",
    "    },",
    "    observeViewability: function () {",
    "      return function () {};",
    "    }",
    "  };",
    "  var modules = {",
    modules,
    "  };",
    "  var cache = {};",
    "  function require(id) {",
    "    if (cache[id]) {",
    "      return cache[id];",
    "    }",
    "    var exported = {};",
    "    cache[id] = exported;",
    "    modules[id](exported, require);",
    "    return exported;",
    "  }",
    "  global.__scRequire = require;",
    '  var entry = require("entry.js");',
    "  global.__scBaseReady = function () {",
    "    if (global.__scBooted) {",
    "      return;",
    "    }",
    "    global.__scBooted = true;",
    "    entry.autoBoot(global, global && global.document);",
    "  };",
    "  if (global.__scCoreReady) {",
    "    global.__scBaseReady();",
    "  }",
    '})(typeof globalThis !== "undefined" ? globalThis : this);',
    ""
  ].join("\n");

  return bundle;
}

function buildCoreBundle() {
  const { sources, needed } = loadSources();
  const modules = CORE_CHUNK.map((id) =>
    buildModuleObject(id, sources.get(id), needed.get(id))
  ).join("\n");

  return [
    "// merchant storefront SDK " + sdkVersion() + " core chunk — readable, unminified source.",
    "(function (global) {",
    '  "use strict";',
    "  var modules = {",
    modules,
    "  };",
    "  var cache = {};",
    "  function require(id) {",
    "    if (cache[id]) {",
    "      return cache[id];",
    "    }",
    "    var exported = {};",
    "    cache[id] = exported;",
    "    modules[id](exported, require);",
    "    return exported;",
    "  }",
    "  global.__scCore = {",
    '    createGaBridge: require("ga-bridge.js").createGaBridge,',
    '    observeViewability: require("viewability.js").observeViewability',
    "  };",
    "  global.__scCoreReady = true;",
    "  if (global.__scBaseReady) {",
    "    global.__scBaseReady();",
    "  }",
    '})(typeof globalThis !== "undefined" ? globalThis : this);',
    ""
  ].join("\n");
}

// The lazily loaded format chunk. It borrows the base bundle's module registry through
// `global.__scRequire`, so `safe-dom`, `traffic` and `constants` are never shipped twice.
function buildFormatsBundle() {
  const { sources, needed } = loadSources();
  const modules = formatChunkIds()
    .map((id) => buildModuleObject(id, sources.get(id), needed.get(id)))
    .join("\n");
  const registry = FORMAT_CHUNK.map(
    (entry) => "  formats." + entry[0] + ' = require("' + entry[1] + '").' + entry[2] + ";"
  ).join("\n");

  return [
    "// merchant storefront SDK " + sdkVersion() + " format chunk — readable, unminified source.",
    "(function (global) {",
    '  "use strict";',
    "  var shared = global.__scRequire || function () {",
    "    return {};",
    "  };",
    "  var modules = {",
    modules,
    "  };",
    "  var cache = {};",
    "  function require(id) {",
    "    if (!modules[id]) {",
    "      return shared(id);",
    "    }",
    "    if (cache[id]) {",
    "      return cache[id];",
    "    }",
    "    var exported = {};",
    "    cache[id] = exported;",
    "    modules[id](exported, require);",
    "    return exported;",
    "  }",
    "  var formats = global.__scFormats || (global.__scFormats = {});",
    registry,
    '})(typeof globalThis !== "undefined" ? globalThis : this);',
    ""
  ].join("\n");
}

// The lazily loaded live-decision chunk. Like the format chunk it borrows the base bundle's module
// registry through `global.__scRequire`, so `constants` is never shipped twice.
function buildDecisionBundle() {
  const needed = new Map();
  for (const id of DECISION_CHUNK) {
    needed.set(id, new Set());
  }
  needed.get("live.js").add("wanted");
  needed.get("live.js").add("request");
  needed.get("live.js").add("apply");

  const modules = DECISION_CHUNK.map((id) =>
    buildModuleObject(id, readSource(id), needed.get(id))
  ).join("\n");

  return [
    "// merchant storefront SDK " + sdkVersion() + " live-decision chunk — readable, unminified source.",
    "(function (global) {",
    '  "use strict";',
    "  var shared = global.__scRequire || function () {",
    "    return {};",
    "  };",
    "  var modules = {",
    modules,
    "  };",
    "  var cache = {};",
    "  function require(id) {",
    "    if (!modules[id]) {",
    "      return shared(id);",
    "    }",
    "    if (cache[id]) {",
    "      return cache[id];",
    "    }",
    "    var exported = {};",
    "    cache[id] = exported;",
    "    modules[id](exported, require);",
    "    return exported;",
    "  }",
    "  var decision = global.__scDecision || (global.__scDecision = {});",
    '  decision.wanted = require("live.js").wanted;',
    '  decision.request = require("live.js").request;',
    '  decision.apply = require("live.js").apply;',
    '})(typeof globalThis !== "undefined" ? globalThis : this);',
    ""
  ].join("\n");
}

function buildPickerBundle() {
  const sources = new Map(PICKER_MODULES.map((id) => [id, readSource(id)]));
  const needed = new Map();
  for (const id of PICKER_MODULES) {
    needed.set(id, new Set());
  }
  needed.get("picker.js").add("activate");
  // Wire every cross-module import inside the picker bundle. Without this the bundle emitted no
  // `exports.*` lines for `renderers/safe-dom.js`, so `require("renderers/safe-dom.js")` returned
  // an empty object and the built picker threw `el is not a function` at runtime.
  for (const [id, code] of sources) {
    const pattern = /^[ \t]*import\s*\{([\s\S]*?)\}\s*from\s*["']([^"']+)["']/gm;
    let match;
    while ((match = pattern.exec(code)) !== null) {
      const names = needed.get(resolveImport(id, match[2]));
      if (!names) {
        continue;
      }
      for (const name of match[1].split(",")) {
        const original = name.trim().split(/\s+as\s+/)[0];
        if (original.length > 0) {
          names.add(original);
        }
      }
    }
  }

  const modules = PICKER_MODULES.map((id) =>
    buildModuleObject(id, sources.get(id), needed.get(id))
  ).join("\n");

  return [
    "// merchant anchor picker " + sdkVersion() + " — readable, unminified source.",
    "// Loaded only with ?sc_picker=1 or #sc-picker=1; never part of the shopper bundle.",
    "(function (global) {",
    '  "use strict";',
    "  var modules = {",
    modules,
    "  };",
    "  var cache = {};",
    "  function require(id) {",
    "    if (cache[id]) {",
    "      return cache[id];",
    "    }",
    "    var exported = {};",
    "    cache[id] = exported;",
    "    modules[id](exported, require);",
    "    return exported;",
    "  }",
    '  require("picker.js").activate(global, global && global.document);',
    '})(typeof globalThis !== "undefined" ? globalThis : this);',
    ""
  ].join("\n");
}

function sdkVersion() {
  const pkg = JSON.parse(readFileSync(join(ROOT, "package.json"), "utf8"));
  return pkg.version;
}

function gzipBytes(text) {
  return gzipSync(Buffer.from(text, "utf8"), { level: 9 }).length;
}

function assertReadable(name, text) {
  const lines = text.split("\n");
  if (lines.length < 50) {
    throw new Error(name + " looks minified: only " + lines.length + " lines");
  }
  const total = text.length;
  if (total / lines.length > 160) {
    throw new Error(name + " looks minified: average line length too high");
  }
  if (!text.includes("\n  ")) {
    throw new Error(name + " has no indentation");
  }
}

function main() {
  rmSync(DIST, { recursive: true, force: true });
  mkdirSync(DIST, { recursive: true });

  const bundle = buildSdkBundle();
  const hash = createHash("sha256").update(bundle, "utf8").digest("hex").slice(0, 8);
  const sdkFile = "sc." + hash + ".js";
  const sdkBytes = Buffer.byteLength(bundle, "utf8");
  const sdkGzipBytes = gzipBytes(bundle);

  assertReadable("sdk bundle", bundle);

  const coreBundle = buildCoreBundle();
  const coreHash = createHash("sha256").update(coreBundle, "utf8").digest("hex").slice(0, 8);
  const coreFile = "sc.core." + coreHash + ".js";
  const coreBytes = Buffer.byteLength(coreBundle, "utf8");
  const coreGzipBytes = gzipBytes(coreBundle);
  assertReadable("core chunk", coreBundle);

  const formatsBundle = buildFormatsBundle();
  const formatsHash = createHash("sha256").update(formatsBundle, "utf8").digest("hex").slice(0, 8);
  const formatsFile = "sc.formats." + formatsHash + ".js";
  const formatsBytes = Buffer.byteLength(formatsBundle, "utf8");
  const formatsGzipBytes = gzipBytes(formatsBundle);

  assertReadable("format chunk", formatsBundle);

  const decisionBundle = buildDecisionBundle();
  const decisionHash = createHash("sha256").update(decisionBundle, "utf8").digest("hex").slice(0, 8);
  const decisionFile = "sc.decision." + decisionHash + ".js";
  const decisionBytes = Buffer.byteLength(decisionBundle, "utf8");
  const decisionGzipBytes = gzipBytes(decisionBundle);
  assertReadable("live-decision chunk", decisionBundle);

  const pickerBundle = buildPickerBundle();
  const pickerBytes = Buffer.byteLength(pickerBundle, "utf8");
  const pickerGzipBytes = gzipBytes(pickerBundle);
  assertReadable("anchor picker", pickerBundle);

  const loader = readSource("loader.js")
    .replace(LOADER_PLACEHOLDER, sdkFile)
    .replace(CORE_PLACEHOLDER, coreFile)
    .replace(FORMATS_PLACEHOLDER, formatsFile)
    .replace(DECISION_PLACEHOLDER, decisionFile)
    .replace(PICKER_PLACEHOLDER, PICKER_FILE);
  const loaderBytes = Buffer.byteLength(loader, "utf8");
  const loaderGzipBytes = gzipBytes(loader);

  const manifest = {
    version: sdkVersion(),
    sdkFile,
    sdkBytes,
    sdkGzipBytes,
    coreFile,
    coreBytes,
    coreGzipBytes,
    formatsFile,
    formatsBytes,
    formatsGzipBytes,
    decisionFile,
    decisionBytes,
    decisionGzipBytes,
    pickerFile: PICKER_FILE,
    pickerBytes,
    pickerGzipBytes,
    loaderFile: SDK_FILE,
    loaderBytes,
    loaderGzipBytes
  };

  writeFileSync(join(DIST, sdkFile), bundle, "utf8");
  writeFileSync(join(DIST, coreFile), coreBundle, "utf8");
  writeFileSync(join(DIST, formatsFile), formatsBundle, "utf8");
  writeFileSync(join(DIST, decisionFile), decisionBundle, "utf8");
  writeFileSync(join(DIST, PICKER_FILE), pickerBundle, "utf8");
  writeFileSync(join(DIST, SDK_FILE), loader, "utf8");
  writeFileSync(join(DIST, "manifest.json"), JSON.stringify(manifest, null, 2) + "\n", "utf8");

  process.stdout.write(JSON.stringify(manifest) + "\n");

  const failures = [];
  if (sdkGzipBytes > SDK_GZIP_BUDGET) {
    failures.push("sdk gzip " + sdkGzipBytes + " > " + SDK_GZIP_BUDGET);
  }
  if (coreGzipBytes > CORE_GZIP_BUDGET) {
    failures.push("core gzip " + coreGzipBytes + " > " + CORE_GZIP_BUDGET);
  }
  if (formatsGzipBytes > FORMATS_GZIP_BUDGET) {
    failures.push("formats gzip " + formatsGzipBytes + " > " + FORMATS_GZIP_BUDGET);
  }
  if (decisionGzipBytes > DECISION_GZIP_BUDGET) {
    failures.push("decision gzip " + decisionGzipBytes + " > " + DECISION_GZIP_BUDGET);
  }
  if (pickerGzipBytes > PICKER_GZIP_BUDGET) {
    failures.push("picker gzip " + pickerGzipBytes + " > " + PICKER_GZIP_BUDGET);
  }
  if (loaderGzipBytes > LOADER_GZIP_BUDGET) {
    failures.push("loader gzip " + loaderGzipBytes + " > " + LOADER_GZIP_BUDGET);
  }
  if (failures.length > 0) {
    process.stderr.write("size budget exceeded: " + failures.join("; ") + "\n");
    process.exit(1);
  }
}

main();
