# ADR-0003: Storefront Format Chunk and the 21 KiB Base Bundle Guard

- **Status:** Accepted (December 2026), owner-approved
- **Context:** Brief `06a` adds the five remaining storefront formats (`skyscraper`, `pdp_sponsored`,
  `thank_you_offer`, `corner_card`, `native_tile`), the MRC large-ad viewability threshold and
  single-page-app route remounting, on top of the `20,480 B` gzip guard from
  [ADR-0002](0002-sdk-bundle-gzip-budget.md).
- **Supersedes:** the `20,480 B` base guard in ADR-0002 §Decision 1 for the base bundle only. The
  loader guard stays at `1,536 B`, and the readability, no-minification and zero-dependency rules
  are unchanged.

## Context

ADR-0002 listed three measured options, in preference order. `06a` takes the first one — move work
into a second readable file the SDK fetches — and applies it to the largest new block, the five
format renderers, because they vary independently:

| Artifact | Raw B | Gzip B | Guard | Fetched |
|---|---:|---:|---:|---|
| `sc.js` (loader) | 732 | 467 | 1,536 | always |
| `sc.<hash>.js` (base bundle) | 80,175 | 20,725 | **21,504** | always |
| `sc.formats.<hash>.js` (format chunk) | 13,102 | 2,977 | **6,144** | only when a setup carries one of the five formats |

The base bundle grew by **776 B** over the `19,949 B` that `04g` shipped:

| Change | Marginal gzip B |
|---|---:|
| SPA route remount (`teardown`, `remount`, `watchNavigation`) | ~300 |
| On-demand chunk loader (`loadFormats`, `lazyRenderer`, `LAZY_FORMATS`) | ~265 |
| Large-ad viewability rename, content-page detection, `shared` wiring | ~211 |

The five renderers plus their two shared helper modules are **not** in those bytes: they ship in the
2,977 B chunk, which a page only downloads when its setup actually carries one of those formats.
A page with no such placement transfers 20,725 B of base bundle and nothing else.

Squeezing the remaining 779 B out of the base would have meant deleting observed behaviour — the
observer teardown the brief mandates, the `content` page type `native_tile` gates on, or the
large-ad threshold — which is exactly what ADR-0002 §Decision 2 forbids.

## Decision

1. **Base guard `21,504 B` (21 KiB) gzipped**, enforced in `sdk/scripts/build.mjs` and asserted by
   `sdk/test/build.test.js` against `SDK_MAX_GZIP_BYTES` in `sdk/src/constants.js`.
2. **Format chunk guard `6,144 B` (6 KiB)** gzipped (`FORMATS_MAX_GZIP_BYTES`), loaded once at most
   per page through `window.__scFormatChunk`, which the loader publishes next to the base bundle.
3. **The chunk borrows the base bundle's module registry** (`globalThis.__scRequire`), so
   `safe-dom`, `traffic` and `constants` are never shipped twice and the chunk cannot drift from the
   base module semantics.
4. **A missing or failed chunk never breaks the page:** the placement's anchor simply stays empty,
   the setup document is reused as is, and no extra request is issued for shops without those
   formats.
5. **Everything stays readable and unminified** in all three files; `assertReadable` runs on the base
   bundle and on the chunk.

## Consequences

- **Positive:** the five formats, the large-ad rule and SPA remounting ship with their full test
  surface, readable source, and no renderer on the critical path of a shop that does not use them.
- **Trade-off:** the base guard is 1,024 B above ADR-0002's ceiling, and a page that uses one of the
  five formats makes one extra request for 2,977 B.
- **No privacy or delivery impact:** the chunk contains renderers only — no identifiers, storage or
  network endpoints — and rendering still never depends on our servers being reachable.
