# ADR-0004: Storefront Base Bundle Guard at 22 KiB

- **Status:** Accepted (December 2026), owner-approved
- **Context:** Brief `09f` (PCI DSS checkout exclusion on SPA navigation, line-item
  `targeting.page_type` plus compiled creative copy, the consented first-party frequency-cap mirror
  and the live-chunk/format-chunk fallbacks) needs more gzip than the `21,504 B` guard from
  [ADR-0003](0003-sdk-format-chunk-and-base-guard.md) had left.
- **Supersedes:** the `21,504 B` base guard in ADR-0003 §Decision 1 for the base bundle only. The
  loader guard stays at `1,536 B`, the format chunk guard stays at `6,144 B`, and the readability,
  no-minification and zero-dependency rules are unchanged.

## Context

ADR-0003 budgeted a `21,504 B` base guard against the `20,725 B` that `06a` shipped, i.e. `779 B` of
headroom. Steps `07a`–`09e` then spent that headroom: `main` at `00b3126` ships **21,481 B gzip /
83,414 B raw**, leaving **23 B**.

`09f` cannot fit in 23 B. Measured on the deployed bundle as `gzip(bundle) - gzip(bundle without the
change)`, the four mandated behaviours cost:

| Change | Marginal gzip B |
|---|---:|
| PCI `isPaymentStep` in `remount()`/`mount()` (keeping the declared `checkout` page-type block) + the `loadLive`/`loadFormats` fallbacks | ~54 |
| Consented `__sc_fc` frequency-cap mirror (`sessionStorage`, 24 h expiry) | ~219 |
| Line-item `targeting.page_type` filter + compiled `headline`/`cta` text overlays | ~144 |
| **Total** | **~417** |

Even the smallest sub-set — the PCI and fallback fixes alone, `54 B` — overruns the `23 B` that is
left, so no ordering of the brief's items fits.

The alternatives were considered and rejected:

- **Delete existing behaviour to buy bytes.** ADR-0002 §Decision 2 forbids it: the observers, the
  outbox/GA4 path and the viewability thresholds are observed behaviour, not slack.
- **Move `hero_carousel` and `strip` into the on-demand format chunk** (`~1,100 B`). That moves the
  two most-used formats behind a second request and a blank slot, a delivery regression ADR-0003
  §Decision 3 deliberately avoided, and it needs a loader-contract change.
- **Minify anything.** Forbidden by `AGENTS.md` §4 (Shoptet reviews the readable source).

## Decision

1. **Base guard `22,528 B` (22 KiB) gzipped**, enforced in `sdk/scripts/build.mjs` and asserted by
   `sdk/test/build.test.js` against `SDK_MAX_GZIP_BYTES` in `sdk/src/constants.js`.
2. **Keep every mandated `09f` behaviour.** No renderer, measurement path, consent gate or fallback
   is dropped to buy bytes, and nothing is minified: the bundle stays readable and unminified.
3. **Record the gap rather than hide it.** `npm run build` prints the exact `sdkGzipBytes` on every
   run, so any growth stays visible in CI output; the base bundle ships at **21,898 B**.
4. **The guard is not a target.** The next step that needs more than `22,528 B` must either run the
   size pass ADR-0002 §Decision 4 lists (chunking `ga-bridge`/`viewability`) or supersede this ADR.

## Consequences

- **Positive:** the four `09f` behaviours ship with their full test surface, readable unminified
  source, zero new requests and no layout shift; the loader (`661 B`), format chunk (`2,968 B`),
  live-decision chunk (`1,170 B`) and picker (`2,311 B`) guards are untouched.
- **Trade-off:** the base guard is `1,024 B` above ADR-0003's ceiling and the remaining headroom
  drops to `630 B`, so the next base-bundle feature will likely need the ADR-0002 §Decision 4 size
  pass rather than another guard bump.

## Dedicated size pass result

The required size pass ships GA4 and MRC viewability in `sc.core.<hash>.js` (**2,509 B gzip /
8,346 B raw**, guard `4,096 B`) with their protocol constants. The readable base falls to **21,099 B
gzip / 82,276 B raw**, and the loader remains within its guard at **749 B gzip**. The loader fetches
base and core in parallel; either execution order boots exactly once. Core failure preserves static
rendering with no-op GA4/viewability fallbacks. The browser fixture serves the real loader so this
contract is exercised end to end.
- **No privacy or delivery impact:** the only new device storage is the `__sc_fc` mirror, written
  solely when `consent.personalDataAllowed === true` and deleted on withdrawal or denial; rendering
  still never depends on our servers being reachable.
