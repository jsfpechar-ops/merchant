# sc-creative

The offline creative pipeline (`docs/AGENTIC.md` §4): validation, saliency, smart crops, the EU
Omnibus claims check and AI Act Art. 50 metadata.

Everything here is deterministic and works with the AI provider mocked as `503`:

- `validate` rejects non-PNG/JPEG/WebP bytes, oversized files and images too small for a hero slot,
  and decodes a downscaled luma plane.
- `saliency` computes a gradient-energy map and a focal point; a vision model's subject box can be
  merged in with `cross_check`, but it is optional.
- `crop` produces exact-aspect crops for `hero_16x9`, `hero_21x9`, `mobile_4x5`, `strip`,
  `skyscraper_300x600`, `half_page_160x600` and `tile_1x1`, keeping the subject inside a safe zone
  and reporting upscales.
- `claims` reads OCR text as **untrusted data**, extracts price and discount claims, and verifies
  each one against the catalog: no compliant was-price means no discount claim.
- `provenance` carries the Art. 50 disclosure and metadata for generated or edited assets.

```sh
cargo test -p sc-creative
```

Tests build their own PNGs in memory: no fixtures, no network, no model.
