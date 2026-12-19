# Brief `09a` — Auth Hardening, Full Merchant RBAC, Two-Step Magic Link, CSRF & RLS Test Alignment

*Paste everything below the line into your implementing AI on a clean branch off `main`.*

---

## 1. Explicit Scope Boundary

* **Allowed files to edit or create:**
  * `crates/db/migrations/0017_harden_session_resolver.sql` *(new file)*
  * `crates/db/src/repos/reports.rs` *(throttle `touch_api_key` only)*
  * `crates/db/tests/rls_isolation.rs` *(migrate session-resolver RLS test from dropped `resolve_session` to `sc_resolve_session` + add revoked-membership & unbound-sponsor assertions)*
  * `crates/api/Cargo.toml` *(promote `reqwest.workspace = true` from `[dev-dependencies]` to `[dependencies]`)*
  * `crates/api/src/config.rs`
  * `crates/api/src/auth.rs`
  * `crates/api/src/lib.rs`
  * `crates/api/src/main.rs`
  * `crates/api/src/templates.rs`
  * `crates/api/templates/magic_confirm.html` *(new file)*
  * `crates/api/src/routes/session.rs`
  * `crates/api/src/routes/mod.rs`
  * `crates/api/src/routes/dashboard.rs` *(add `require_merchant` to merchant GET pages only)*
  * `crates/api/src/routes/creatives.rs` *(add `require_merchant` to `page` and tenant-ownership check to `serve_media`)*
  * `crates/api/src/routes/llms.rs`
  * `crates/api/src/routes/publishes.rs`
  * `.env.example`
* **Explicitly out of scope:** `crates/analytics`, `crates/collector`, `crates/creative`, `crates/autopilot`, `crates/workers`, `crates/shopify`, `crates/shoptet`, `crates/web-embed`, `crates/event-sink`, `crates/mcp`, `sdk/`, `deploy/`.

## 2. Verbatim Contracts (Verified Against `main`)

### A. Migration `crates/db/migrations/0017_harden_session_resolver.sql`

```sql
DROP FUNCTION IF EXISTS resolve_session(BYTEA);

DROP FUNCTION IF EXISTS sc_resolve_session(BYTEA);
CREATE FUNCTION sc_resolve_session(token BYTEA)
RETURNS TABLE (
    id UUID,
    tenant_id BIGINT,
    user_id BIGINT,
    expires_at TIMESTAMPTZ,
    role TEXT,
    sponsor_id BIGINT
)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public, pg_temp AS $$
    SELECT s.id, s.tenant_id, s.user_id, s.expires_at, m.role, m.sponsor_id
    FROM sessions s
    INNER JOIN memberships m
        ON m.tenant_id = s.tenant_id AND m.user_id = s.user_id
    WHERE s.token_hash = token
      AND s.expires_at > NOW()
      AND (m.role <> 'sponsor' OR m.sponsor_id IS NOT NULL)
    LIMIT 1;
$$;
REVOKE ALL ON FUNCTION sc_resolve_session(BYTEA) FROM PUBLIC;

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'sc_app') THEN
        GRANT EXECUTE ON FUNCTION sc_resolve_session(BYTEA) TO sc_app;
    END IF;
END
$$;
```

* Update `sessions_are_tenant_scoped_and_expire` in `crates/db/tests/rls_isolation.rs` to `GRANT EXECUTE ON FUNCTION sc_resolve_session(BYTEA) TO sc_rls_tester`, query `sc_resolve_session($1)` (6 columns), and assert that deleting the user's `memberships` row immediately makes `sc_resolve_session($1)` return `None` under `sc_rls_tester`.

### B. Strict `APP_ENV` Allow-List, Pool & Mailer Config (`crates/api/src/config.rs`, `main.rs`, `.env.example`)

* Add to `AppConfig`:
  * `pub db_max_connections: u32` (`DB_MAX_CONNECTIONS`, default `25`, clamped `2..=100`; `for_tests` sets `4`). Pass `config.db_max_connections` to `PgPoolOptions::new().max_connections(...)` in `crates/api/src/main.rs`.
  * `pub resend_api_key: Option<String>` (`RESEND_API_KEY`, trimmed, `None` if empty; never logged).
  * `pub mail_from: String` (`MAIL_FROM`, default `"ads@merchant.example.eu"`).
  * `pub public_base_url: String` (`PUBLIC_BASE_URL`, default `"http://127.0.0.1:8080"`).
* Enforce strict environment allow-listing:

```rust
pub fn validate_app_env(app_env: &str) -> anyhow::Result<()> {
    if !matches!(app_env.to_ascii_lowercase().as_str(), "dev" | "staging" | "production") {
        anyhow::bail!("APP_ENV must be dev, staging, or production; got {app_env}");
    }
    Ok(())
}
```

* Update `validate_auth_config` and `validate_loopback_config` to call `validate_app_env(app_env)?` and reject `dev_auth_bypass` or `shoptet_allow_loopback` whenever `!app_env.eq_ignore_ascii_case("dev")`.

### C. Session Role Guard, Persistent Cookie, CSRF & Security Headers (`crates/api/src/auth.rs`, `lib.rs`)

* Add `pub const SESSION_MAX_AGE_SECS: i64 = 30 * 24 * 60 * 60;` and append `; Max-Age=2592000` in `session_cookie`.
* Add on `AuthContext`:
  * `pub fn is_merchant(&self) -> bool { MERCHANT_READ_ROLES.contains(&self.role.as_str()) }`
  * `pub fn audit_actor(&self) -> String { format!("user:{}:{}", self.user_id, self.role) }`
* In `context_from_headers`, return `None` if:
  * `resolved.role == "sponsor" && resolved.sponsor_id.is_none()`, OR
  * `resolved.role != "sponsor" && !MERCHANT_READ_ROLES.contains(&resolved.role.as_str())`.
* Update `CSP` to:
  `"default-src 'self'; img-src 'self' https:; style-src 'self' 'unsafe-inline'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'"`.
* Wire `security_headers` via `axum::middleware::from_fn_with_state(state.clone(), auth::security_headers)` in `crates/api/src/lib.rs`:
  * For any request whose method is NOT `GET | HEAD | OPTIONS` and whose path does NOT start with `"/v1/webhooks/"`, `"/v1/orders"`, or `"/api/v1/mcp"`:
    * If `sec-fetch-site` header is present and not `"same-origin"` or `"none"`, return `403 Forbidden`.
    * If both `origin` and `host` headers are present and `origin` stripped of `"https://"` / `"http://"` != `host`, return `403 Forbidden`.
  * Set `Strict-Transport-Security: max-age=31536000; includeSubDomains` when `state.secure_cookies()` is `true`.
  * Set `Cache-Control: no-store` on responses whose path does NOT start with `"/static/"` and does NOT already carry a `Cache-Control` header (or override on HTML/JSON routes so authenticated pages are never cached by intermediaries).

### D. Two-Step Magic-Link Consumption, Send Cooldown & Resend Delivery (`routes/session.rs`, `templates.rs`, `magic_confirm.html`, `lib.rs`)

* `GET /auth/magic?token=...` renders `MagicConfirmTemplate { token: String }` (`crates/api/templates/magic_confirm.html` containing a `<form method="post" action="/auth/magic/consume"><input type="hidden" name="token" value="{{ token }}"><button type="submit">Sign in</button></form>`) **without** consuming the DB row on `GET` (prevents email security scanners from burning single-use tokens). Keep the dev bypass fallback when `token` is empty and `state.config.dev_auth_bypass` is `true`.
* Add route `.route("/auth/magic/consume", post(routes::session::consume_magic_link_post))` consuming `Form<MagicLinkConsumeForm>` (`token: String`), calling `consume_magic_link`, and setting `sc_session`.
* In `send_magic_link`:
  1. Verify `sc_db::repos::auth::lookup_login(&state.pool, &email).await?` is `Some(_)` before creating a `magic_links` row (always redirect `303` to `/login?sent=1` for unknown emails so account existence is never leaked).
  2. Enforce a per-email send cooldown: query `SELECT COUNT(*) FROM magic_links WHERE email = $1 AND created_at > NOW() - INTERVAL '15 minutes'`; if `>= 3`, redirect `303` to `/login?sent=1` without inserting or sending another email.
  3. If `state.config.app_env.eq_ignore_ascii_case("dev") && state.config.resend_api_key.is_none()`, log the `/auth/magic?token={token}` link at `INFO`.
  4. Otherwise, if `resend_api_key` is `Some(key)`, send via `POST https://api.resend.com/emails` using a `reqwest::Client` with `connect_timeout(3s)` and `timeout(5s)` (`from: mail_from`, `to: [email]`, link `{public_base_url}/auth/magic?token={token}`). Never log `token` outside `dev`. If `resend_api_key` is `None` outside `dev`, return `503 Service Unavailable`.

### E. Full Merchant RBAC, Tenant-Scoped `/media/{hash}`, Audit Actor, MCP Host Guard & API-Key Throttle

* In `crates/api/src/routes/mod.rs`:
  * Add `pub fn require_merchant(ctx: &AuthContext) -> ApiResult<()>` returning `403 Forbidden` when `!ctx.is_merchant()`.
  * Update `record_audit` to pass `&ctx.audit_actor()` instead of `&ctx.role`.
* Call `require_merchant(&ctx)?;` at the top of:
  * `crates/api/src/routes/dashboard.rs`: `shops`, `placements`
  * `crates/api/src/routes/creatives.rs`: `page`
  * `crates/api/src/routes/publishes.rs`: `page`
  * `crates/api/src/routes/llms.rs`: `advisor_ask` (also validate `body.shop_id` via `require_shop`)
* In `crates/api/src/routes/creatives.rs` (`serve_media`): verify the requested `hash` belongs to `ctx.tenant_id` (`SELECT 1 FROM creatives WHERE tenant_id = $1 AND content_hash = $2 LIMIT 1` inside `begin_tenant_tx`) before reading from disk; return `404 Not Found` if not owned by `ctx.tenant_id`, and set `Cache-Control: private, max-age=3600` (not `public`).
* In `crates/api/src/lib.rs` (`mcp_state`): return `None` (refuse to mount MCP) when `state.config.mcp_allowed_hosts.is_empty() && state.secure_cookies()`.
* In `crates/db/src/repos/reports.rs` (`touch_api_key`): append `AND (last_used_at IS NULL OR last_used_at < NOW() - INTERVAL '5 minutes')`.

## 3. Critical Traps — Do NOT Do These

* **Do NOT forget `crates/db/tests/rls_isolation.rs`:** `0017` drops `resolve_session(BYTEA)`; leaving `rls_isolation.rs` pointing at `resolve_session` breaks the `integration` CI job immediately.
* **Do NOT forget `crates/api/Cargo.toml`:** `reqwest` is currently in `[dev-dependencies]` only; move it to `[dependencies]` before importing `reqwest` in `routes/session.rs`.
* **Do NOT reject requests with absent `Origin` and absent `Sec-Fetch-Site` in CSRF middleware:** Non-browser Rust integration tests (`crates/api/tests/*`) omit those headers; block only when present and mismatched.
* **No `sqlx::query!` macros and no `.unwrap()` / `.expect()` outside `#[cfg(test)]`** (`AGENTS.md` §5).
* **Do NOT leak `token` or `resend_api_key` in logs or `Debug` output.**

## 4. Ordered Implementation Steps with Checkpoints

1. Create `0017_harden_session_resolver.sql`, update `crates/db/tests/rls_isolation.rs`, and throttle `touch_api_key` in `crates/db/src/repos/reports.rs`.
   Checkpoint: `cargo check --workspace --all-targets`
2. Promote `reqwest` in `crates/api/Cargo.toml`; update `config.rs`, `main.rs`, `auth.rs`, and `lib.rs`.
   Checkpoint: `cargo test -p sc-api config::tests auth::tests`
3. Create `crates/api/templates/magic_confirm.html`; update `templates.rs`, `routes/session.rs`, `routes/mod.rs`, `routes/dashboard.rs`, `routes/creatives.rs`, `routes/llms.rs`, `routes/publishes.rs`, and `.env.example`.
4. Run all four verification gates:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| Non-dev `APP_ENV` bypass blocked | `validate_auth_config("staging", true)` / `validate_auth_config("prod", false)` / `validate_loopback_config("staging", true)` | All return `Err` |
| Cross-site POST blocked | `POST /shops` with `Sec-Fetch-Site: cross-site` or mismatched `Origin` vs `Host` | `403 Forbidden` |
| Webhook & MCP exempt from browser CSRF | `POST /v1/webhooks/shoptet` with `Origin: https://evil.example` | Not blocked by CSRF middleware (proceeds to HMAC check) |
| Two-step magic link | `GET /auth/magic?token=<t>` then `POST /auth/magic/consume` | `GET` returns `200` with form and does NOT burn token; `POST` returns `303` + `Max-Age=2592000` cookie |
| Magic-link send cooldown | 4 `POST /auth/magic` calls for the same known email within 15 min | 4th call redirects `303` without inserting a 4th row or sending a 4th email |
| Removed membership lockout | Delete row from `memberships`, call `sc_resolve_session` / `GET /shops` | `None` / `303` to `/login` |
| Sponsor blocked from merchant pages | Sponsor session `GET /shops`, `GET /placements`, `GET /creatives`, `GET /publishes` | `403 Forbidden` |
| Cross-tenant `/media/{hash}` blocked | Tenant B requests Tenant A's valid creative hash at `GET /media/{hash}` | `404 Not Found` |

## 6. Orchestrator Review Checklist

- [ ] `0017_harden_session_resolver.sql` uses `INNER JOIN memberships`, `REVOKE ALL ... FROM PUBLIC`, and conditional `GRANT EXECUTE ... TO sc_app`.
- [ ] `crates/db/tests/rls_isolation.rs` tests `sc_resolve_session` (zero remaining references to legacy `resolve_session`).
- [ ] `git grep -n 'eq_ignore_ascii_case("production")' crates/api/` returns **0 matches**.
- [ ] `git grep -n "token=" crates/api/src/routes/session.rs` appears strictly inside the `dev`-only branch.
- [ ] `require_merchant` guards `/shops`, `/placements`, `/creatives`, `/publishes`, and `/api/v1/advisor/ask`; `serve_media` checks tenant ownership in Postgres.
- [ ] All four verification commands (`fmt`, `clippy`, `test`, `deny`) pass with exit code `0`.
