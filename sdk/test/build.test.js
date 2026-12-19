import test from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import vm from "node:vm";
import {
  CORE_CHUNK_MAX_GZIP_BYTES,
  FORMATS_MAX_GZIP_BYTES,
  LOADER_MAX_GZIP_BYTES,
  PICKER_MAX_GZIP_BYTES,
  SDK_MAX_GZIP_BYTES
} from "../scripts/budgets.mjs";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");

function build() {
  execFileSync(process.execPath, [join(ROOT, "scripts", "build.mjs")], {
    cwd: ROOT,
    stdio: "pipe"
  });
  return JSON.parse(readFileSync(join(ROOT, "dist", "manifest.json"), "utf8"));
}

function runtimeSandbox() {
  let reads = 0;
  const sandbox = {
    document: {
      getElementById: () => {
        reads += 1;
        return null;
      }
    },
    reads: () => reads
  };
  sandbox.globalThis = sandbox;
  sandbox.window = sandbox;
  return sandbox;
}

test("the readable build succeeds and reports its manifest", () => {
  const manifest = build();
  assert.equal(manifest.version, "0.1.0");
  assert.match(manifest.sdkFile, /^sc\.[0-9a-f]{8}\.js$/);
  assert.equal(manifest.loaderFile, "sc.js");
  assert.ok(manifest.sdkBytes > 0 && manifest.sdkGzipBytes > 0);
});

test("the loader stays inside its 1.5 KB gzip budget", () => {
  const manifest = build();
  assert.ok(
    manifest.loaderGzipBytes <= LOADER_MAX_GZIP_BYTES,
    `loader gzip ${manifest.loaderGzipBytes}`
  );
});

test("the SDK bundle stays inside its enforced gzip guard", () => {
  const manifest = build();
  // Enforced against the single-source constant in src/constants.js (ADR-0002).
  assert.ok(
    manifest.sdkGzipBytes <= SDK_MAX_GZIP_BYTES,
    `sdk gzip ${manifest.sdkGzipBytes}`
  );
});

test("the readable core chunk stays inside its budget and out of the base", () => {
  const manifest = build();
  assert.match(manifest.coreFile, /^sc\.core\.[0-9a-f]{8}\.js$/);
  assert.ok(
    manifest.coreGzipBytes <= CORE_CHUNK_MAX_GZIP_BYTES,
    `core gzip ${manifest.coreGzipBytes}`
  );
  const base = readFileSync(join(ROOT, "dist", manifest.sdkFile), "utf8");
  const core = readFileSync(join(ROOT, "dist", manifest.coreFile), "utf8");
  assert.ok(core.split("\n").length > 50, "the core chunk keeps line structure");
  assert.ok(core.includes("\n  "), "the core chunk keeps indentation");
  assert.ok(core.length / core.split("\n").length < 160, "average line length");
  assert.doesNotThrow(() => new Function(core));
  assert.equal(core.includes("innerHTML"), false);
  assert.equal(core.includes("insertAdjacentHTML"), false);
  assert.equal(base.includes("function createGaBridge"), false);
  assert.equal(base.includes("function observeViewability"), false);
  assert.equal(core.includes("function createGaBridge"), true);
  assert.equal(core.includes("function observeViewability"), true);
});

test("the bundle is unminified and parses as valid JavaScript", () => {
  const manifest = build();
  const code = readFileSync(join(ROOT, "dist", manifest.sdkFile), "utf8");
  assert.ok(code.split("\n").length > 100, "bundle keeps line structure");
  assert.ok(code.includes("\n  "), "bundle keeps indentation");
  const average = code.length / code.split("\n").length;
  assert.ok(average < 160, `average line length ${average}`);
  assert.doesNotThrow(() => new Function(code));
  assert.equal(code.includes("innerHTML"), false);
  assert.equal(code.includes("insertAdjacentHTML"), false);
});

test("the on-demand format chunk stays inside its own gzip budget", () => {
  const manifest = build();
  assert.match(manifest.formatsFile, /^sc\.formats\.[0-9a-f]{8}\.js$/);
  assert.ok(
    manifest.formatsGzipBytes <= FORMATS_MAX_GZIP_BYTES,
    `formats gzip ${manifest.formatsGzipBytes}`
  );
});

test("the format chunk is readable, unminified and free of the five renderers in the base", () => {
  const manifest = build();
  const chunk = readFileSync(join(ROOT, "dist", manifest.formatsFile), "utf8");
  assert.ok(chunk.split("\n").length > 50, "the chunk keeps line structure");
  assert.ok(chunk.length / chunk.split("\n").length < 160, "average line length");
  assert.doesNotThrow(() => new Function(chunk));
  assert.equal(chunk.includes("innerHTML"), false);

  const base = readFileSync(join(ROOT, "dist", manifest.sdkFile), "utf8");
  assert.equal(base.includes("sc-skyscraper-img"), false, "renderers are not in the base bundle");
  assert.equal(base.includes("__scFormats"), true, "the base knows how to find the chunk");
});

test("the loader publishes the content-hashed core chunk", () => {
  const manifest = build();
  const loader = readFileSync(join(ROOT, "dist", "sc.js"), "utf8");
  assert.ok(loader.includes(manifest.coreFile));
  assert.equal(loader.includes("__SC_CORE_FILE__"), false);
});

test("the loader publishes the content-hashed format chunk", () => {
  const manifest = build();
  const loader = readFileSync(join(ROOT, "dist", "sc.js"), "utf8");
  assert.ok(loader.includes(manifest.formatsFile));
  assert.equal(loader.includes("__SC_FORMATS_FILE__"), false);
});

test("the merchant-only picker stays inside its own budget and out of the shopper bundle", () => {
  const manifest = build();
  assert.equal(manifest.pickerFile, "sc.picker.js");
  assert.ok(
    manifest.pickerGzipBytes <= PICKER_MAX_GZIP_BYTES,
    `picker gzip ${manifest.pickerGzipBytes}`
  );
  const base = readFileSync(join(ROOT, "dist", manifest.sdkFile), "utf8");
  assert.equal(base.includes("sc-picker-bar"), false, "the picker is not in the shopper bundle");
  const picker = readFileSync(join(ROOT, "dist", "sc.picker.js"), "utf8");
  assert.ok(picker.includes("sc-picker-bar"));
});

test("the loader swaps in the picker only under the preview flag", () => {
  const build = JSON.parse(readFileSync(join(ROOT, "dist", "manifest.json"), "utf8"));
  const loader = readFileSync(join(ROOT, "dist", "sc.js"), "utf8");
  assert.ok(loader.includes(build.pickerFile));
  assert.ok(loader.includes("sc_picker=1"));
  assert.equal(loader.includes("__SC_PICKER_FILE__"), false);
});

test("the loader points at the content-hashed bundle", () => {
  const manifest = build();
  const loader = readFileSync(join(ROOT, "dist", "sc.js"), "utf8");
  assert.ok(loader.includes(manifest.sdkFile));
  assert.equal(loader.includes("__SC_SDK_FILE__"), false);
});

test("the built core, SDK and format chunks execute cleanly core-first", () => {
  const manifest = build();
  const base = readFileSync(join(ROOT, "dist", manifest.sdkFile), "utf8");
  const core = readFileSync(join(ROOT, "dist", manifest.coreFile), "utf8");
  const chunk = readFileSync(join(ROOT, "dist", manifest.formatsFile), "utf8");
  const sandbox = runtimeSandbox();
  vm.runInNewContext(core, sandbox);
  assert.equal(typeof sandbox.__scCore.createGaBridge, "function");
  assert.equal(typeof sandbox.__scCore.observeViewability, "function");
  assert.equal(sandbox.reads(), 0, "the core waits for the base bootstrap");
  vm.runInNewContext(base, sandbox);
  assert.equal(typeof sandbox.__scBoot, "function", "base bundle must expose __scBoot");
  assert.equal(typeof sandbox.__scRequire, "function", "base bundle must expose __scRequire");
  assert.equal(sandbox.reads(), 3, "core-first boots once");
  sandbox.__scBaseReady();
  assert.equal(sandbox.reads(), 3, "the boot guard prevents a duplicate boot");

  vm.runInNewContext(chunk, sandbox);
  assert.ok(sandbox.__scFormats, "format chunk must register __scFormats");
  for (const name of ["skyscraper", "pdp_sponsored", "thank_you_offer", "corner_card", "native_tile"]) {
    assert.equal(typeof sandbox.__scFormats[name], "function", `missing lazy renderer ${name}`);
  }
});

test("the built SDK waits for a base-first core chunk and boots once", () => {
  const manifest = build();
  const base = readFileSync(join(ROOT, "dist", manifest.sdkFile), "utf8");
  const core = readFileSync(join(ROOT, "dist", manifest.coreFile), "utf8");
  const sandbox = runtimeSandbox();
  vm.runInNewContext(base, sandbox);
  assert.equal(sandbox.__scBoot, undefined, "the base waits for the core chunk");
  assert.equal(sandbox.reads(), 0);
  vm.runInNewContext(core, sandbox);
  assert.equal(typeof sandbox.__scBoot, "function");
  assert.equal(sandbox.reads(), 3, "base-first boots once when core arrives");
  sandbox.__scBaseReady();
  assert.equal(sandbox.reads(), 3, "the boot guard also covers base-first");
});

test("a core load failure boots with no-op measurement fallbacks", () => {
  const manifest = build();
  const base = readFileSync(join(ROOT, "dist", manifest.sdkFile), "utf8");
  const sandbox = runtimeSandbox();
  sandbox.__scCoreReady = true;
  vm.runInNewContext(base, sandbox);
  assert.equal(typeof sandbox.__scBoot, "function");
  assert.equal(sandbox.reads(), 3);
  const ga = sandbox.__scCoreFallback.createGaBridge();
  assert.doesNotThrow(() => {
    ga.viewPromotion();
    ga.selectPromotion();
  });
  assert.doesNotThrow(sandbox.__scCoreFallback.observeViewability());
});

test("the loader starts both chunks and coordinates a core error", () => {
  const manifest = build();
  const loader = readFileSync(join(ROOT, "dist", "sc.js"), "utf8");
  const appended = [];
  const document = {
    currentScript: { src: "https://cdn.example/sc.js" },
    head: { appendChild: (script) => appended.push(script) },
    createElement: () => ({})
  };
  const window = { location: { search: "", hash: "" } };
  vm.runInNewContext(loader, { document, window });
  assert.equal(appended.length, 2);
  assert.equal(appended[0].src, "https://cdn.example/" + manifest.coreFile);
  assert.equal(appended[1].src, "https://cdn.example/" + manifest.sdkFile);
  assert.equal(appended[0].async, true);
  assert.equal(appended[1].async, true);
  let boots = 0;
  window.__scBaseReady = () => {
    boots += 1;
  };
  appended[0].onerror();
  assert.equal(window.__scCoreReady, true);
  assert.equal(boots, 1);
});

test("the picker loader does not fetch the shopper core chunk", () => {
  const manifest = build();
  const loader = readFileSync(join(ROOT, "dist", "sc.js"), "utf8");
  const appended = [];
  const document = {
    currentScript: { src: "https://cdn.example/sc.js" },
    head: { appendChild: (script) => appended.push(script) },
    createElement: () => ({})
  };
  const window = { location: { search: "?sc_picker=1", hash: "" } };
  vm.runInNewContext(loader, { document, window });
  assert.equal(appended.length, 1);
  assert.equal(appended[0].src, "https://cdn.example/" + manifest.pickerFile);
});
