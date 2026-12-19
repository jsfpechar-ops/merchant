# Brief `11e` — Merchant Self-Serve Launch Pack (Onboarding Checklist, CZ/SK Seasonal Calendar, Legal/DPA & Help Center)

*Paste everything below the line into your implementing AI on a clean branch off `main` (run after `11a` so `base.html` and `crates/api/src/lib.rs` merge cleanly; parallel with `11b`, `11c`, `11d`, `11f`).*

---

## 1. Explicit Scope Boundary

* **Goal:** Close the remaining merchant-facing self-serve UX, CZ/SK localization, and marketplace-review legal/support items from `docs/PLAN.md` §1 & §4:
  1. **CZ/SK Seasonal Calendar presets on `/campaigns`:** Deterministic `Europe/Prague` seasonal calendar presets (New Year Sales, Valentine's Day, Easter, Summer Sale, Back to School, Black Friday, Cyber Monday, Christmas) rendered as zero-JS preset buttons/links (`/campaigns?preset=black_friday`) that pre-fill `name`, `start_at`, and `end_at` in Prague time.
  2. **Public Legal & Privacy pages (`/legal/privacy`, `/legal/terms`, `/legal/dpa`):** Required for Shoptet Doplňky & Shopify App Store review; accessible without login, documenting data processor role, zero IP storage, consent modes (`strict`/`aggregate`/`full`), 60-day raw event TTL, and sub-processors (Hetzner EU, Cloudflare R2/Tunnel, Sentry, Resend, Stripe).
  3. **Merchant Help & Support page (`/help?lang=en|cs|sk`):** Setup walkthroughs for Shoptet, Shopify, WordPress/WooCommerce, and Web-Embed, plus a "Send us your shop link" diagnostic form (`POST /help/support` → logs an audit/support diagnostic event with shop URL & platform; never exposes secrets).
  4. **Actionable Onboarding Checklist on `/` + Platform Connect shortcuts on `/shops`:** On `GET /` (overview/wizard) show live progress steps (1. Connect Shop → 2. Create Placement → 3. Create Campaign → 4. Publish Setup), and on `GET /shops` add direct "Connect Shoptet" (`/connectors/shoptet/install`), "Connect Shopify" (`/connectors/shopify/install`), and "Install / Embed" links.
* **Allowed files to edit:**
  * `crates/core/src/seasonal.rs` *(new pure-Rust CZ/SK seasonal calendar module: `SeasonalPreset`, `upcoming_cz_sk_presets(now: DateTime<Utc>) -> Vec<SeasonalPreset>` computed in Prague CET/CEST without external calendar crates)*
  * `crates/core/src/lib.rs` *(export `pub mod seasonal;`)*
  * `crates/api/src/routes/legal.rs` *(new module: public `GET /legal/privacy`, `GET /legal/terms`, `GET /legal/dpa`, plus authenticated `GET /help` & `POST /help/support`)*
  * `crates/api/src/routes/mod.rs` *(export `pub mod legal;`)*
  * `crates/api/src/routes/dashboard.rs` *(wire `?preset=<slug>` seasonal pre-fill on `GET /campaigns`; add onboarding progress flags to `WizardTemplate` / overview; pass platform connect URLs to `ShopsTemplate`)*
  * `crates/api/src/lib.rs` *(mount `/legal/privacy`, `/legal/terms`, `/legal/dpa`, `/help`, `/help/support`)*
  * `crates/api/src/templates.rs` *(add `LegalTemplate`, `HelpTemplate`, `OnboardingSteps`, and seasonal preset fields on `CampaignsTemplate`)*
  * `crates/api/templates/base.html` *(add `Help` nav link + subtle footer links to Privacy / Terms / DPA)*
  * `crates/api/templates/legal.html`, `crates/api/templates/help.html` *(new Askama templates)*
  * `crates/api/templates/campaigns.html`, `crates/api/templates/shops.html`, `crates/api/templates/wizard.html` *(seasonal preset bar, connect buttons, onboarding checklist)*
  * `crates/api/tests/launch_pack.rs` *(new router/unit tests)*
* **Explicitly OUT of scope:** Do **not** add Postgres migrations or new Cargo dependencies. Do **not** add inline `<script>` tags (`CSP` `script-src` stays strict). Do **not** hardcode personal legal entity numbers/addresses (keep clean configurable env vars `LEGAL_ENTITY_NAME`, `LEGAL_SUPPORT_EMAIL`, `LEGAL_DPO_EMAIL` with clear safe defaults documented in `.env.example`).

## 2. Verbatim Contracts & Signatures

### A. CZ/SK Seasonal Calendar (`crates/core/src/seasonal.rs`)

```rust
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SeasonalPreset {
    pub slug: &'static str,
    pub label_en: &'static str,
    pub label_cs: &'static str,
    /// RFC-3339 / HTML `datetime-local` strings in `Europe/Prague` local time (`YYYY-MM-DDTHH:MM`).
    pub start_local: String,
    pub end_local: String,
}

/// Returns the next upcoming occurrence (current or next calendar year) of each CZ/SK e-commerce
/// seasonal event relative to `now`, ordered chronologically.
pub fn upcoming_cz_sk_presets(now: chrono::DateTime<chrono::Utc>) -> Vec<SeasonalPreset>
```

Included slugs (8 deterministic dates, using Meeus/Jones/Butcher Gregorian Easter algorithm and last-Friday-of-November Black Friday):
1. `new_year_sales` (Jan 1 – Jan 15)
2. `valentines` (Feb 7 – Feb 14)
3. `easter` (Easter Sunday − 10 days – Easter Monday)
4. `summer_sale` (Jul 1 – Jul 31)
5. `back_to_school` (Aug 20 – Sep 5)
6. `black_friday` (4th Thursday of Nov + 1 day − 4 days – Cyber Monday)
7. `christmas` (Dec 1 – Dec 23)
8. `post_christmas` (Dec 26 – Dec 31)

### B. Public Legal & Help Routes (`crates/api/src/routes/legal.rs`)

| Method & Path | Auth | Behavior |
|---|---|---|
| `GET /legal/privacy` | Public (no login) | Renders Privacy Policy (processor role, zero IP storage, consent modes, 60-day raw event TTL, sub-processors, DPO contact). |
| `GET /legal/terms` | Public (no login) | Renders Terms of Service (Shoptet/Shopify/Stripe billing models, acceptable use, prohibited checkout ad injection). |
| `GET /legal/dpa` | Public (no login) | Renders GDPR Art. 28 Data Processing Agreement & sub-processor list (Hetzner EU, Cloudflare, Sentry, Resend, Stripe). |
| `GET /help` | `AuthContext` + `require_merchant` | Supports `?lang=en\|cs\|sk` (default `en`), renders platform setup guides + "Send us your shop link" form. |
| `POST /help/support` | `AuthContext` + `require_merchant` | Validates `shop_url` (`https://` only via `sc_core::ad_rules::validate_safe_href`) and `note` (`<= 1000` chars), records `support.shop_link_submitted` in `audit_log` via `record_audit`, redirects `303` to `/help?submitted=1`. |

## 3. Critical Traps — Do NOT Do These

* **Keep `/legal/*` strictly public (no `AuthContext` extractor):** Shoptet & Shopify app reviewers and merchants must be able to open Privacy/Terms/DPA URLs without signing in.
* **Validate `shop_url` with `https://` only:** Reject `javascript:`, `http://`, or empty URLs with `400 Bad Request` (`AGENTS.md` §4).
* **Zero `|safe` and zero inline `<script>` tags** in all new/edited Askama templates.
* **Do NOT use `.unwrap()` or `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Implement `crates/core/src/seasonal.rs` (including Gregorian Easter + Black Friday calculation + unit tests across leap years & year boundaries).
   Checkpoint: `cargo test -p sc-core seasonal`
2. Add `LEGAL_ENTITY_NAME`, `LEGAL_SUPPORT_EMAIL`, `LEGAL_DPO_EMAIL` to `crates/api/src/config.rs` and `.env.example`, implement `crates/api/src/routes/legal.rs`, templates (`legal.html`, `help.html`), and mount routes in `crates/api/src/lib.rs`.
   Checkpoint: `cargo test -p sc-api`
3. Wire `?preset=<slug>` on `/campaigns`, Connect Shoptet/Shopify shortcuts on `/shops`, onboarding steps on `/`, and footer legal links in `base.html`.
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
| Easter & Black Friday calculation (`seasonal.rs`) | `2026-01-01`, `2027-01-01`, `2027-12-28` | 2026 Easter = Apr 5, 2027 Easter = Mar 28; 2026 Black Friday = Nov 27, 2027 = Nov 26; chronological order wraps cleanly into next year |
| Public legal routes | Unauthenticated `GET /legal/privacy`, `/legal/terms`, `/legal/dpa` | All return `200 OK` with sub-processor names and zero `Set-Cookie` redirect to `/login` |
| Help localization | Authenticated `GET /help?lang=cs`, `?lang=sk`, `?lang=en`, `?lang=invalid` | `200 OK` in Czech, Slovak, English; invalid lang falls back cleanly to English |
| Support shop-link validation | `POST /help/support` with `javascript:alert(1)` vs `https://shop.cz` | `400 Bad Request` on `javascript:`; `303 See Other` + audit log row on `https://shop.cz` |
| Campaign seasonal pre-fill | `GET /campaigns?preset=black_friday` | `200 OK`, HTML contains pre-filled Black Friday title/dates; unknown preset renders cleanly without error |

## 6. Orchestrator Review Checklist

- [ ] `/legal/privacy`, `/legal/terms`, and `/legal/dpa` return `200 OK` without authentication.
- [ ] `git grep -n "|safe" crates/api/templates/legal.html crates/api/templates/help.html` returns `0` matches.
- [ ] `crates/core/src/seasonal.rs` contains zero `.unwrap()` / `.expect()` outside `#[cfg(test)]`.
- [ ] `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and `cargo deny --all-features check` all exit `0`.
