# Brief `04d` — Shoptet REST Client, OAuth Install Flow & `addon:uninstall` Lifecycle

*Paste everything below the line into your implementing AI on a clean branch off `main`.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `crates/shoptet/Cargo.toml` (only if `wiremock` dev-dependency is needed; check `deny.toml` before adding any crate)
  * `crates/shoptet/src/client.rs` (typed, rate-limit-aware Shoptet REST API client with `X-RateLimit-*` / `429 Retry-After` backoff, explicit timeouts, and OTel tracing spans)
  * `crates/shoptet/src/oauth.rs` (OAuth install URL builder, code → token exchange, token refresh, shop-info & webhook registration calls)
  * `crates/shoptet/src/webhooks.rs` (extend `ShoptetEvent` with `AddonUninstall` for `addon:uninstall`)
  * `crates/shoptet/src/lib.rs` (export `client`, `oauth`)
  * `crates/db/src/repos/connectors.rs` and `crates/db/src/repos/mod.rs` (tenant-scoped `connector_installs` + `shop_domains` CRUD, driving `ConnectorInstallState` with optimistic locking, `state_transitions`, and AEAD-encrypted tokens via `sc_db::crypto`)
  * `crates/api/src/routes/connectors.rs`, `crates/api/src/routes/mod.rs`, `crates/api/src/routes/webhooks.rs`, and `crates/api/src/lib.rs` (`GET /connectors/shoptet/install`, `GET /connectors/shoptet/callback`, and `addon:uninstall` webhook handling)
  * `.env.example` (document `SHOPTET_CLIENT_ID`, `SHOPTET_CLIENT_SECRET`, `SHOPTET_OAUTH_BASE_URL`, `SHOPTET_API_BASE_URL`, `SHOPTET_REDIRECT_URI`)
* **Explicitly out of scope**
  * New Postgres migrations (`connector_installs`, `shops`, and `shop_domains` already exist in `0001_init.sql`).
  * `/template-include` HTML/CSS rendering and template presets (`04e`).
  * `order:create` / ClickHouse attribution (`04f`).
  * Any Shoptet type or HTTP dependency inside `crates/core`.

## 2. Verbatim Contracts (Verified Against `main`)

### A. Existing Tables & State Machine (Do Not Alter `0001_init.sql`)

* `connector_installs`: `(id, tenant_id, shop_id, platform, encrypted_token BYTEA, token_expires_at TIMESTAMPTZ, state, state_version, state_changed_at, created_at)`, `UNIQUE (shop_id, platform)`.
* `shop_domains`: `(id, tenant_id, shop_id, domain TEXT UNIQUE, lang TEXT, created_at)`.
* `sc_core::state_machines::ConnectorInstallState`:
  * `PendingAuth` —(`OAuthCompleted`)→ `Installed` —(`StartInitialSync`)→ `Syncing` —(`SyncCompleted`)→ `Active`
  * `Syncing` / `Active` —(`ApiError`)→ `Degraded` —(`Recovered`)→ `Active`
  * `Active` / `Degraded` —(`UninstallWebhook`)→ `Uninstalled` —(`RetentionElapsed`)→ `Purged`
  * `PendingAuth` —(`AuthTimedOut`)→ `Abandoned`
* Token encryption: **must** use `sc_db::crypto::encrypt_with_env_key` / `sc_db::crypto::decrypt_with_env_key` (`TOKEN_ENCRYPTION_KEY`, 64 hex chars = 32 bytes AES-256-GCM).

### B. Shoptet REST Client (`crates/shoptet/src/client.rs`)

```rust
use chrono::{DateTime, Utc};
use std::time::Duration;

pub const SHOPTET_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const SHOPTET_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
pub const SHOPTET_MAX_RETRIES: u32 = 3;

#[derive(Debug, Clone)]
pub struct ShoptetClientConfig {
    pub api_base_url: String,      // default "https://api.myshoptet.com"
    pub oauth_base_url: String,    // default "https://my.shoptet.com"
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct ShopInfo {
    pub eshop_id: String,
    pub domain: String,
    pub template: Option<String>,
    pub currency: String,
    pub time_zone: String,
    pub languages: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct OAuthToken {
    pub access_token: String,
    pub expires_at: DateTime<Utc>,
}

pub struct ShoptetClient { /* reqwest::Client + ShoptetClientConfig */ }

impl ShoptetClient {
    pub fn new(config: ShoptetClientConfig) -> anyhow::Result<Self>;
    pub fn authorize_url(&self, state_token: &str) -> anyhow::Result<String>;
    pub async fn exchange_code(&self, code: &str) -> anyhow::Result<OAuthToken>;
    pub async fn fetch_shop_info(&self, access_token: &str) -> anyhow::Result<ShopInfo>;
    pub async fn register_webhooks(
        &self,
        access_token: &str,
        callback_url: &str,
        events: &[&str],
    ) -> anyhow::Result<()>;
}
```

* **Rate-limit & retry rules:**
  1. Parse `Retry-After` (delta seconds, capped at `30s`) on HTTP `429` or `503`; fall back to exponential backoff (`250ms`, `500ms`, `1000ms`), up to `SHOPTET_MAX_RETRIES`.
  2. Read `X-RateLimit-Remaining` and emit a `tracing::warn!` span event when remaining calls drop below `5`.
  3. **Never** log `access_token`, `client_secret`, or raw `Authorization` headers.
  4. Validate all configured base URLs with `sc_core::ad_rules::validate_safe_href` (loopback `http://127.0.0.1` / `http://localhost` allowed only inside `#[cfg(test)]` constructor helper).

### C. Connector Install Repository (`crates/db/src/repos/connectors.rs`)

```rust
use chrono::{DateTime, Utc};
use sc_core::state_machines::{ConnectorInstallEvent, ConnectorInstallState};
use sc_core::{Platform, TenantId};
use sqlx::PgPool;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ConnectorInstallRow {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub platform: String,
    pub encrypted_token: Option<Vec<u8>>,
    pub token_expires_at: Option<DateTime<Utc>>,
    pub state: String,
    pub state_version: i64,
}

pub async fn upsert_pending_install(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    platform: Platform,
) -> anyhow::Result<ConnectorInstallRow>;

pub async fn store_encrypted_token_and_transition(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    platform: Platform,
    encrypted_token: &[u8],
    expires_at: DateTime<Utc>,
    actor: &str,
) -> anyhow::Result<ConnectorInstallState>;

pub async fn transition_install_state(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    platform: Platform,
    event: ConnectorInstallEvent,
    actor: &str,
    reason: Option<&str>,
) -> anyhow::Result<(ConnectorInstallState, ConnectorInstallState)>;

pub async fn upsert_shop_metadata_and_domains(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    template: Option<&str>,
    time_zone: &str,
    currency: &str,
    domains: &[(String, Option<String>)],
) -> anyhow::Result<()>;
```

* Every transition **must** use `ConnectorInstallState::transition(current, event)` + `UPDATE connector_installs SET state = $1, state_version = state_version + 1, state_changed_at = NOW() WHERE tenant_id = $2 AND shop_id = $3 AND platform = $4 AND state_version = $5` + append a row to `state_transitions` in the same `begin_tenant_tx`.
* On `UninstallWebhook`: clear `encrypted_token = NULL`, `token_expires_at = NULL`, set `shops.kill_switch = TRUE`, and transition `Active`/`Degraded` → `Uninstalled` atomically.

### D. HTTP Routes (`crates/api/src/routes/connectors.rs` & `webhooks.rs`)

| Method | Path | Auth | Behavior | Status |
| :--- | :--- | :--- | :--- | :--- |
| `GET` | `/connectors/shoptet/install` | Authenticated `AuthContext` (`owner`/`admin`) + query `?shop_id=<i64>` | Creates/fetches `PendingAuth` install row, sets `HttpOnly; SameSite=Lax` signed CSRF `state` cookie bound to `(tenant_id, shop_id)`, redirects to Shoptet OAuth authorize URL | `303`, `400`, `403`, `404` |
| `GET` | `/connectors/shoptet/callback` | Authenticated `AuthContext` + `?code=...&state=...` | Verifies CSRF `state` cookie in constant time (`subtle::ConstantTimeEq`), exchanges code **outside** any Postgres transaction, encrypts token via `sc_db::crypto::encrypt_with_env_key`, stores token + transitions `PendingAuth → Installed → Syncing`, fetches `ShopInfo`, saves `#TEMPLATE#` / timezone / currency / `shop_domains`, registers webhooks (`product:update`, `stock:update`, `order:create`, `order:cancel`, `addon:uninstall`), transitions `Syncing → Active` (or `Syncing → Degraded` on upstream API error), redirects to `/shops` | `303`, `400`, `403`, `502` |
| `POST` | `/v1/webhooks/shoptet` | Existing HMAC verification | When `event == "addon:uninstall"`, transitions install → `Uninstalled`, wipes `encrypted_token`, sets `shops.kill_switch = TRUE`, enqueues immediate `publishes.v1.requested` | `200`, `401` |

## 3. Critical Traps — Do NOT Do These

* **Do NOT import `sc-shoptet` or any Shoptet type into `crates/core`.**
* **Do NOT log or store plaintext OAuth tokens** — wrap tokens in a struct whose `Debug` impl prints `[REDACTED]` and encrypt immediately with `sc_db::crypto::encrypt_with_env_key`.
* **Do NOT hold a `sqlx::Transaction` open across any `reqwest` call** (`exchange_code`, `fetch_shop_info`, `register_webhooks`).
* **Do NOT mutate `connector_installs.state` without `ConnectorInstallState::transition` + `state_version` optimistic locking + `state_transitions` insert.**
* **Do NOT use `sqlx::query!` macros or `.unwrap()` outside tests.**
* **Do NOT add unreviewed crates that violate `deny.toml`** — check `cargo deny --all-features check` after any `Cargo.toml` edit.

## 4. Ordered Implementation Steps With Checkpoints

1. **Connector DB Repo (`crates/db/src/repos/connectors.rs`):** Implement `upsert_pending_install`, `store_encrypted_token_and_transition`, `transition_install_state`, `upsert_shop_metadata_and_domains`, and add live-Postgres coverage to `crates/db/tests/repos_full_coverage.rs` + cross-tenant isolation check in `crates/db/tests/rls_isolation.rs`.
   * *Checkpoint:* `cargo test -p sc-db`
2. **Shoptet REST Client & OAuth (`crates/shoptet/src/client.rs`, `oauth.rs`, `webhooks.rs`):** Implement rate-limited client with `429 Retry-After` retry, `authorize_url`, `exchange_code`, `fetch_shop_info`, `register_webhooks`, and `ShoptetEvent::AddonUninstall`. Write loopback HTTP tests covering `429` retry, timeout, token redaction, and happy-path OAuth.
   * *Checkpoint:* `cargo test -p sc-shoptet`
3. **API Routes & Uninstall Webhook (`crates/api/src/routes/connectors.rs`, `webhooks.rs`, `lib.rs`):** Wire `/connectors/shoptet/install`, `/connectors/shoptet/callback`, and `addon:uninstall`, plus `.env.example` documentation.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **OAuth CSRF state mismatch** | `GET /connectors/shoptet/callback?code=abc&state=wrong` | `400 Bad Request`; zero DB writes, zero upstream HTTP calls |
| **Happy-path OAuth install** | Valid `state` cookie + mocked Shoptet token/shop-info/webhooks endpoints | `303` to `/shops`; `connector_installs.state = 'active'`; `encrypted_token` decrypts to access token (never plaintext in DB); `shops.template` and `shop_domains` populated; `state_transitions` records `pending_auth → installed → syncing → active` |
| **429 Retry-After backoff** | Mocked Shoptet endpoint returns `429` with `Retry-After: 0` twice then `200` | Client retries and succeeds on attempt 3; after `SHOPTET_MAX_RETRIES + 1` failures returns typed error and transitions install to `degraded` |
| **Token debug redaction** | `format!("{token:?}")` on `OAuthToken` | Output does **not** contain the secret token string |
| **`addon:uninstall` webhook** | Valid HMAC-signed `{"event":"addon:uninstall","eshopId":123}` | `200 OK`; `connector_installs.state = 'uninstalled'`; `encrypted_token IS NULL`; `shops.kill_switch = TRUE`; `publishes.v1.requested` outbox row written |
| **Cross-tenant isolation** | Tenant B calls `GET /connectors/shoptet/install?shop_id=<tenant_a_shop>` | `404 Not Found`; zero rows modified |

## 6. Orchestrator Review Checklist

- [ ] `git grep -ni shoptet crates/core/` matches only `Platform::Shoptet`.
- [ ] `git grep -n "sqlx::query!" crates/` returns **0 matches**.
- [ ] `git grep -nE "\.unwrap\(\)|\.expect\(|panic!\(|todo!\(" crates/shoptet/src crates/db/src crates/api/src` returns **0 matches** outside `#[cfg(test)]`.
- [ ] `connector_installs.encrypted_token` is always encrypted via `sc_db::crypto::encrypt_with_env_key` and wiped to `NULL` on `addon:uninstall`.
- [ ] Zero `reqwest` calls occur while holding a `sqlx::Transaction`.
- [ ] All four checks (`fmt`, `clippy`, `test`, `deny`) and live-PG `sc-db` + `sc-api` integration tests pass.
