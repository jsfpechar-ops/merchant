# ADR-0002: Storefront SDK Bundle Guard at 20 KiB Gzipped

- **Status:** Accepted (December 2026), owner-approved
- **Context:** Brief `02d` ([#32](https://github.com/jsfpechar-ops/merchant/pull/32)) added the consent-gated sold-out shield and the redirect-safe `#sc=` handoff to a bundle that `main` shipped at **17,612 B** gzipped against the `AGENTS.md` §4 ceiling of **18,432 B** (`820 B` of headroom).
- **Supersedes:** the full-SDK size figures in `AGENTS.md` §4 (`≤ 18 KB gzipped`), `sdk/README.md` (`18,432 B`) and `docs/ARCHITECTURE.md` §1 (`under ~18 KB gzipped`), until a documented size pass brings the bundle back under the original ceiling.

## Context

`AGENTS.md` §4 requires the storefront SDK to stay readable and unminified (a Shoptet review requirement) inside a gzip budget, and `02d` was written assuming its two features would fit the remaining `820 B`.

They cannot. Measured on the deployed bundle (76,817 B raw / 19,792 B gzipped) as `gzip(bundle) - gzip(bundle without module)`; marginal costs do not add up to the total because gzip is not additive, and the 122 B IIFE prologue/epilogue is not part of any module block:

| Module | Raw B | Marginal gzip B |
|---|---:|---:|
| `entry.js` | 13,279 | 3,360 |
| `consent.js` | 9,065 | 2,182 |
| `transport.js` | 5,353 | 1,530 |
| `decision.js` | 4,995 | 1,228 |
| `renderers/placement-element.js` | 3,141 | 1,008 |
| `traffic.js` | 4,469 | 1,004 |
| `stock-shield.js` | 3,515 | 994 |
| `renderers/hero-carousel.js` | 4,203 | 848 |
| `viewability.js` | 3,776 | 805 |
| `renderers/sponsored-tile.js` | 3,822 | 765 |
| `ga-bridge.js` | 2,595 | 641 |
| `version-check.js` | 3,309 | 629 |
| remaining 9 modules | 15,173 | 3,089 |

`stock-shield.js` alone costs **994 B**, more than the entire remaining headroom, before `02d`'s own consent gates add ~340 B in `traffic.js` and `consent.js`. Build-level cleanup has already been taken: module re-indentation (−216 B) and emitting `exports.` lines only for the 56 symbols another module (or the bundle footer) imports, down from all 79 (−186 B), brought the bundle from 20,194 B to **19,792 B**. The 23 dropped names are test-only surface; the readable source still exports everything.

The remaining 1,360 B is not boilerplate. Duplicated helper code is nearly free under gzip's 32 KB window, so consolidating it buys ~100 B; the rest is unique behaviour: orchestration, the five-source consent waterfall, the 31-key wire builder, static decisioning, five format renderers, MRC viewability, the GA4 bridge and the version watcher.

## Decision

1. **Hold the deployed bundle at a 20,480 B (`20 KiB`) gzip guard** in `sdk/scripts/build.mjs` and `sdk/test/build.test.js`. The guard is not raised beyond this, and the loader guard stays at `1,536 B` (currently 325 B).
2. **Keep every mandated feature.** No format renderer, measurement path or consent adapter is dropped to buy bytes, and nothing is minified.
3. **Record the gap rather than hide it:** `npm run build` prints the exact `sdkGzipBytes` on every run, so any growth is visible in CI output.
4. **Revisit in a dedicated size pass** with three measured options, in order of preference:
   * chunk `ga-bridge` (641 B) and `viewability` (805 B) into a second readable file the loader fetches, restoring 18,432 B for the base bundle without losing behaviour (needs a loader-contract change and a Shoptet review of two files);
   * drop those two modules entirely (1,446 B, loses GA4 promotion events and MRC viewability);
   * keep 20 KiB.

## Consequences

- **Positive:** `02d`'s consent-gated stock shield and attribution handoff ship with their full test surface, readable source, zero layout shift and no minification, and the deviation is explicit instead of an unexplained guard bump.
- **Trade-off:** the deployed SDK is 1,360 B (7.4%) above the original `18,432 B` figure until a size pass lands; `AGENTS.md` §4 now states the 20 KB guard and cites this ADR.
- **No privacy or delivery impact:** the budget is a transfer-size guard; the consent gating, `#sc=` handoff and rendered output are unaffected.
