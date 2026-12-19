# Brief `11c` — Phase 2 Live Decision Completion (`CF-IPCountry` Targeting, Valkey Spend Sync & Dashboard Unlock)

*Paste everything below the line into your implementing AI on a clean branch off `main` (can run in parallel with `11a`, `11b`, `11d`, `11f`).*

---

## 1. Explicit Scope Boundary

* **Goal:** Finish the final Phase 2 live-decision gaps so turning on `sc_enable_live_decision: true` delivers end-to-end country targeting and real Valkey campaign spend enforcement:
  1. Add ISO-3166 alpha-2 `countries: Vec<String>` targeting to `sc-decision` (`Candidate`, `DecisionInput`, `select::targets`), reading Cloudflare's `CF-IPCountry` header on `POST /v1/decide` (never storing IP addresses!).
  2. Sync live campaign spend into Valkey (`sc:spend:{tenant_id}:{campaign_id}`) from `sc-workers` when `VALKEY_URL` is configured, so `sc-decision`'s existing `budget_minor` cap enforces real accumulated spend.
  3. Unlock the `country` targeting input in `crates/api/templates/line_items.html` and persist normalized uppercase ISO-3166 alpha-2 codes in `crates/api/src/routes/dashboard.rs` (`create_line_item`), clearly noting that country targeting is evaluated when Phase 2 live decisions are enabled.
* **Allowed files to edit:**
  * `crates/decision/src/catalog.rs` *(add `#[serde(default)] pub countries: Vec<String>` to `Candidate`, validate 2-letter ASCII alpha-2 codes normalized uppercase)*
  * `crates/decision/src/select.rs` *(add `pub country: Option<&'a str>` to `DecisionInput`, enforce country match in `targets()`)*
  * `crates/decision/src/http.rs` *(extract & sanitize `CF-IPCountry` header — 2 ASCII letters, ignore `"XX"`/`"T1"`/empty — and pass to `DecisionInput`)*
  * `crates/workers/Cargo.toml` *(add `redis.workspace = true`)*
  * `crates/workers/src/config.rs` *(add optional `pub valkey_url: Option<String>` from `VALKEY_URL`)*
  * `crates/workers/src/pacing.rs` *(when `valkey_url` is set, write active campaign `spend_minor` to `sc:spend:{tenant_id}:{campaign_id}` with 24h TTL on each pacing tick; fail open on Valkey errors so pacing never stalls)*
  * `crates/workers/src/main.rs` *(pass `config.valkey_url.clone()` to `pacing::run_pacing_loop`)*
  * `crates/api/templates/line_items.html` *(enable `<input id="country" name="country" placeholder="CZ, SK">` with clear Phase 2 live-decision note)*
  * `crates/api/src/routes/dashboard.rs` *(validate & store comma-separated 2-letter ISO-3166 codes in `targeting["country"]` inside `create_line_item`)*
  * `.env.example` *(document optional `VALKEY_URL` for `sc-workers`)*
* **Explicitly OUT of scope:** Do **not** enable `sc_enable_live_decision: true` by default in `deploy/ansible/group_vars/all/app.yml` (v1 lean deploy keeps `sc-decision` opt-in). Do **not** add any IP address storage or logging (`AGENTS.md` §4). Do **not** upgrade `redis` past `0.32` (`Cargo.toml` pins `0.32` for `deny.toml`).

## 2. Verbatim Contracts & Signatures

### A. `CF-IPCountry` Normalization & Matching (`crates/decision/`)

```rust
/// Normalizes Cloudflare's `CF-IPCountry` header to an uppercase ISO-3166 alpha-2 code.
/// Returns `None` for missing, malformed, or Cloudflare sentinel values (`"XX"`, `"T1"`).
pub fn normalize_country_header(raw: Option<&str>) -> Option<String>
```

* In `crates/decision/src/catalog.rs` (`Candidate`):
  ```rust
  #[serde(default)]
  pub countries: Vec<String>,
  ```
  `validate_candidate` rejects any country entry that is not 2 ASCII alphabetic characters (case-insensitive; store/compare uppercase).
* In `crates/decision/src/select.rs` (`DecisionInput` & `targets`):
  ```rust
  pub country: Option<&'a str>,
  ```
  Matching rule:
  - `candidate.countries.is_empty()` → matches every request (including requests without `CF-IPCountry`).
  - `!candidate.countries.is_empty()` → matches **only** when `input.country` is `Some(code)` and `candidate.countries.iter().any(|c| c.eq_ignore_ascii_case(code))`.
  - House fallback candidate (`is_house_fallback == true`) stays unrestricted unless explicitly targeted.

### B. Valkey Spend Key Contract (`crates/workers/src/pacing.rs` ↔ `crates/decision/src/caps.rs`)

Match the exact key format already used by `crates/decision/src/caps.rs::spend_key`:
- Key: `sc:spend:{tenant_id}:{campaign_id}` (verify exact format in `crates/decision/src/caps.rs` before editing — do not diverge!).
- Value: integer minor units (`i64`) as decimal string (`SET key spend_minor EX 86400`).
- Bounded timeout: `40 ms`–`200 ms` per Valkey write; on any error, emit `tracing::warn!` and continue the pacing loop without returning an error.

### C. Dashboard Line-Item Country Input (`crates/api/src/routes/dashboard.rs`)

- Input `LineItemForm.country` accepts empty (no country restriction) or comma-separated 2-letter codes like `"cz, sk"`.
- Normalize to uppercase `Vec<String>` (`["CZ", "SK"]`); reject any token with `len() != 2 || !chars().all(|c| c.is_ascii_alphabetic())` with `400 Bad Request`.
- Store inside `targeting` JSONB under `"country": ["CZ", "SK"]` (omit `"country"` key when empty).

## 3. Critical Traps — Do NOT Do These

* **Do NOT change the key format of `spend_key`:** Inspect `crates/decision/src/caps.rs::spend_key` verbatim and make `sc-workers` write the exact same key string!
* **Do NOT store or log raw client IP addresses:** Only read `CF-IPCountry` (coarse 2-letter country code).
* **Do NOT touch `sdk/src/decision.js` static targeting:** Static CDN setups still ignore `country` safely; `sc-decision` enforces it live.
* **Do NOT upgrade `redis` to `1.x`:** Keep `redis.workspace = true` (`0.32`).
* **Do NOT use `.unwrap()` or `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Add `countries` to `Candidate`, `country` to `DecisionInput`, `normalize_country_header` in `crates/decision/src/http.rs`, and unit tests in `crates/decision/`.
   Checkpoint: `cargo test -p sc-decision`
2. Add optional `VALKEY_URL` spend sync to `crates/workers/` matching `crates/decision/src/caps.rs::spend_key` verbatim.
   Checkpoint: `cargo test -p sc-workers`
3. Unlock & validate `country` targeting in `crates/api/templates/line_items.html` and `crates/api/src/routes/dashboard.rs`, plus unit/router tests.
   Checkpoint: `cargo test -p sc-api`
4. Run all four mandatory gates:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| Country match in `sc-decision` | Candidate `countries: ["CZ", "SK"]`, `CF-IPCountry: cz` vs `DE` vs missing vs `XX` | Serves for `cz`; skips paid candidate (falls back to house) for `DE`, missing, and `XX` |
| Untargeted candidate | Candidate `countries: []`, missing `CF-IPCountry` | Eligible as before |
| Invalid catalog country | Candidate `countries: ["CZE"]` or `[""]` | `DecisionCatalog::from_json` returns `Err(CatalogError::Invalid(_))` |
| Valkey spend sync disabled | `VALKEY_URL` unset in `sc-workers` | Pacing loop runs cleanly with zero Valkey connection attempts |
| Valkey spend sync unreachable | `VALKEY_URL=redis://127.0.0.1:1` | Logs warning and completes pacing tick without panicking or failing |
| Dashboard country form validation | `country="cz, sk"` vs `country="CZE"` | `"cz, sk"` persists `targeting.country = ["CZ", "SK"]`; `"CZE"` returns `400 Bad Request` |

## 6. Orchestrator Review Checklist

- [ ] `crates/workers/src/pacing.rs` writes the exact key format defined by `crates/decision/src/caps.rs::spend_key`.
- [ ] `crates/decision/src/http.rs` rejects `"XX"`, `"T1"`, and non-alpha-2 `CF-IPCountry` values and never reads or logs client IP addresses.
- [ ] `deploy/ansible/group_vars/all/app.yml` still defaults `sc_enable_live_decision: false`.
- [ ] `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and `cargo deny --all-features check` all exit `0`.
