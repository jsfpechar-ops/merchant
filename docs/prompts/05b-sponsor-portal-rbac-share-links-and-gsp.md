# Brief `05b` — Sponsor Portal RBAC, Revocable Share Links & Integer GSP Sponsored-Product Auction

*Paste everything below the line into your implementing AI on a clean branch off `main` after `05a` (`0010_`) is merged.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `crates/db/migrations/0011_sponsor_portal_and_gsp.sql` (adds `memberships.sponsor_id`, RLS-enforced `share_links` + `SECURITY DEFINER` `sc_resolve_share_link(BYTEA)`, `placements.reserve_price_minor`, `line_items.bid_minor`, and `line_items.relevance_score_bp`)
  * `crates/db/src/repos/sponsors.rs` and `crates/db/src/repos/mod.rs` (sponsor CRUD, share-link creation/revocation/resolution with SHA-256 token hashing)
  * `crates/api/src/auth.rs` (enforce strict RBAC across `owner`, `admin`, `editor`, `viewer`, `agency`, `sponsor`; attach `sponsor_id: Option<i64>` to `AuthContext` for `sponsor` role)
  * `crates/api/src/routes/sponsors.rs`, `crates/api/src/routes/reports.rs`, `crates/api/src/routes/dashboard.rs`, `crates/api/src/lib.rs`, and `crates/api/templates/sponsor_share.html` (Sponsor Portal views, automatic `sponsor_id` filter injection on both Postgres & ClickHouse queries, read-only `/share/{token}` + `/share/{token}/export.csv`)
  * `crates/workers/src/gsp.rs`, `crates/workers/src/publisher.rs`, and `crates/workers/src/lib.rs` (pure integer Generalized Second Price sponsored-product auction + reserve price + relevance floor wired into setup compilation)
* **Explicitly out of scope**
  * SIVT streaming/nightly pipeline (`05c`).
  * Invoice generation and `BillingDayState` (`05d`).
  * Floating-point bids, reserves, or clearing prices (strictly forbidden by `AGENTS.md` §4).

## 2. Verbatim Contracts (Verified Against `main`)

### A. Postgres Migration `crates/db/migrations/0011_sponsor_portal_and_gsp.sql`

```sql
-- Step 5b: sponsor RBAC binding, signed revocable share links, and integer GSP auction terms.
ALTER TABLE memberships
    ADD COLUMN IF NOT EXISTS sponsor_id BIGINT REFERENCES sponsors(id) ON DELETE CASCADE;

ALTER TABLE memberships
    ADD CONSTRAINT memberships_sponsor_role_requires_sponsor_id
    CHECK (role <> 'sponsor' OR sponsor_id IS NOT NULL);

ALTER TABLE placements
    ADD COLUMN IF NOT EXISTS reserve_price_minor BIGINT NOT NULL DEFAULT 0
        CHECK (reserve_price_minor >= 0),
    ADD COLUMN IF NOT EXISTS relevance_floor_bp INTEGER NOT NULL DEFAULT 0
        CHECK (relevance_floor_bp BETWEEN 0 AND 10000);

ALTER TABLE line_items
    ADD COLUMN IF NOT EXISTS bid_minor BIGINT NOT NULL DEFAULT 0
        CHECK (bid_minor >= 0),
    ADD COLUMN IF NOT EXISTS relevance_score_bp INTEGER NOT NULL DEFAULT 10000
        CHECK (relevance_score_bp BETWEEN 0 AND 10000);

CREATE TABLE share_links (
    id          BIGSERIAL PRIMARY KEY,
    tenant_id   BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id     BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    sponsor_id  BIGINT NOT NULL REFERENCES sponsors(id) ON DELETE CASCADE,
    campaign_id BIGINT REFERENCES campaigns(id) ON DELETE CASCADE,
    token_hash  BYTEA NOT NULL UNIQUE, -- SHA-256 of URL token
    date_from   DATE NOT NULL,
    date_to     DATE NOT NULL,
    expires_at  TIMESTAMPTZ NOT NULL,
    revoked_at  TIMESTAMPTZ,
    created_by  TEXT NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CHECK (date_to >= date_from)
);

ALTER TABLE share_links ENABLE ROW LEVEL SECURITY;
ALTER TABLE share_links FORCE ROW LEVEL SECURITY;
CREATE POLICY share_links_tenant_isolation ON share_links
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT);

CREATE OR REPLACE FUNCTION sc_resolve_share_link(p_token_hash BYTEA)
RETURNS TABLE (
    id BIGINT, tenant_id BIGINT, shop_id BIGINT, sponsor_id BIGINT,
    campaign_id BIGINT, date_from DATE, date_to DATE
)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public, pg_temp
AS $$
    SELECT sl.id, sl.tenant_id, sl.shop_id, sl.sponsor_id, sl.campaign_id, sl.date_from, sl.date_to
    FROM share_links sl
    WHERE sl.token_hash = p_token_hash
      AND sl.revoked_at IS NULL
      AND sl.expires_at > NOW()
    LIMIT 1;
$$;
REVOKE ALL ON FUNCTION sc_resolve_share_link(BYTEA) FROM PUBLIC;
```

### B. Strict RBAC Matrix (`crates/api/src/auth.rs`)

| Role | Dashboard Read | Campaign / Placement Write | Audit / API Keys | Sponsor Scope |
| :--- | :--- | :--- | :--- | :--- |
| `owner`, `admin` | All shops in tenant | Yes | Yes | Unrestricted within tenant |
| `editor`, `agency` | All shops in tenant | Yes | Read-only audit | Unrestricted within tenant |
| `viewer` | All shops in tenant | No (`403`) | No (`403`) | Unrestricted within tenant |
| `sponsor` | **Only own `sponsor_id`** | No (`403`) | No (`403`) | **Mandatory `sponsor_id = AuthContext.sponsor_id`** injected into every Postgres query and ClickHouse `ReportSpec` (overriding any caller-supplied `sponsor_id` filter!) |

### C. Integer GSP Auction (`crates/workers/src/gsp.rs`, `docs/AD-SERVING.md` §3)

```rust
/// Minimum clearing step above the next-ranked competitor (1 minor unit).
pub const GSP_MIN_STEP_MINOR: i64 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuctionBid {
    pub line_item_id: i64,
    pub sponsor_id: i64,
    pub bid_minor: i64,           // integer minor units (>= 0)
    pub relevance_score_bp: u32,  // basis points 0..=10_000 (10_000 = 1.0000)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuctionWinner {
    pub line_item_id: i64,
    pub sponsor_id: i64,
    pub rank_score: i128,         // bid_minor as i128 * relevance_score_bp as i128
    pub clearing_price_minor: i64,
}

/// Deterministic integer GSP auction (zero floats):
/// 1. Filter out bids with `relevance_score_bp < relevance_floor_bp` or `bid_minor < reserve_price_minor`.
/// 2. Sort descending by `(rank_score, bid_minor, -line_item_id)` for deterministic tie-breaking.
/// 3. Take at most `max_slots` winners (preserving `n + 2` backups via caller's slot budget).
/// 4. For winner `i`, compute integer second-price clearing:
///    - If runner-up `i + 1` exists: `next_equiv = ceil(next.rank_score / winner.relevance_score_bp)`
///      then `clearing = clamp(max(reserve_price_minor, next_equiv + GSP_MIN_STEP_MINOR), reserve_price_minor, winner.bid_minor)`.
///    - If no runner-up exists: `clearing = reserve_price_minor.min(winner.bid_minor)`.
pub fn run_gsp_auction(
    bids: &[AuctionBid],
    reserve_price_minor: i64,
    relevance_floor_bp: u32,
    max_slots: usize,
) -> Vec<AuctionWinner>;
```

### D. Share Link Routes (`crates/api/src/routes/sponsors.rs`)

| Method | Path | Auth | Behavior | Status |
| :--- | :--- | :--- | :--- | :--- |
| `POST` | `/sponsors/{sponsor_id}/share-links` | `owner`/`admin`/`editor` | Generates 32 random bytes, stores SHA-256 `token_hash`, returns share URL once | `201`, `403`, `422` |
| `POST` | `/share-links/{id}/revoke` | `owner`/`admin`/`editor` | Sets `revoked_at = NOW()` | `200`, `403`, `404` |
| `GET` | `/share/{token}` | Unauthenticated (token-scoped) | Resolves via `sc_resolve_share_link(sha256(token))`; renders read-only proof report strictly scoped to `(tenant_id, shop_id, sponsor_id, campaign_id?, date_from..date_to)` showing billed vs. filtered impressions/clicks & plain-language IVT reasons | `200`, `404` |
| `GET` | `/share/{token}/export.csv` | Unauthenticated (token-scoped) | Streams CSV for the exact same locked scope (ignores any query-string `sponsor_id`/`date_from`/`date_to` overrides!) | `200`, `404` |

## 3. Critical Traps — Do NOT Do These

* **Do NOT trust a `sponsor_id` query/body parameter when `AuthContext.role == "sponsor"`** — unconditionally overwrite/inject `sponsor_id = ctx.sponsor_id` in both Postgres and ClickHouse queries.
* **Do NOT use `f32` or `f64` in `crates/workers/src/gsp.rs`** — all rank scores use `i128` and basis points (`0..=10_000`).
* **Do NOT allow a share link URL query string to widen its stored `date_from..date_to`, `sponsor_id`, or `campaign_id` scope.**
* **Do NOT return `403` vs `404` differently for expired vs. nonexistent share tokens** — always return `404` so callers cannot enumerate valid tokens.
* **Do NOT use `sqlx::query!` macros or `.unwrap()` outside tests.**

## 4. Ordered Implementation Steps With Checkpoints

1. **Migration & Sponsor/Share Repo (`0011_`, `crates/db/src/repos/sponsors.rs`):** Add migration, update `sc_resolve_session` / auth session loader to include `memberships.sponsor_id`, implement share-link repo, and add live-PG + RLS coverage.
   * *Checkpoint:* `cargo test -p sc-db`
2. **Integer GSP Engine (`crates/workers/src/gsp.rs` + `publisher.rs`):** Implement `run_gsp_auction` with unit + `proptest` invariants (`reserve <= clearing <= bid` for every winner, deterministic tie-breaks) and wire into `compile_setup` for sponsored-product placements.
   * *Checkpoint:* `cargo test -p sc-workers`
3. **Sponsor RBAC & Share Links (`crates/api`):** Enforce RBAC in `auth.rs` + routes, inject mandatory `sponsor_id` filter on ClickHouse reports for `sponsor` users, implement `/share/{token}` + `/share/{token}/export.csv`, and add cross-sponsor isolation integration tests.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **Cross-sponsor RBAC isolation** | Sponsor A calls `/campaigns`, `/api/v1/reports/run` with `filters: { sponsor_id: sponsor_b }`, and `/api/v1/exports/reports/campaigns` | Only Sponsor A's rows returned; Sponsor B rows count = `0`; write endpoints return `403` |
| **Revoked & expired share links** | `GET /share/{token}` after revocation or past `expires_at` | `404 Not Found` |
| **Share link scope lock** | `GET /share/{token}/export.csv?sponsor_id=999&from=2020-01-01` | Ignores query params; exports strictly the token's stored sponsor & date range |
| **GSP clearing price & floors** | Bid A `(500, 8000 bp)`, Bid B `(400, 10000 bp)`, Bid C `(100, 10000 bp)`, Bid D `(900, 2000 bp)` with `reserve=200`, `floor=5000 bp`, `max_slots=2` | Bid C (< reserve) & Bid D (< floor) excluded; A & B tie on rank `4_000_000` (broken by higher `bid_minor`: A wins slot 1, B slot 2); every winner satisfies `reserve <= clearing_price_minor <= bid_minor` |
| **Single bidder pays reserve** | 1 eligible bid `(500, 10000 bp)`, `reserve=200` | `clearing_price_minor == 200` |

## 6. Orchestrator Review Checklist

- [ ] `git grep -nE "f32|f64" crates/workers/src/gsp.rs` returns **0 matches**.
- [ ] `0011_sponsor_portal_and_gsp.sql` enforces `FORCE ROW LEVEL SECURITY` on `share_links` and revokes `PUBLIC` on `sc_resolve_share_link(BYTEA)`.
- [ ] Automated cross-sponsor isolation test proves Sponsor A cannot read or export Sponsor B's data via dashboard, Reporting API, or share links.
- [ ] Share-link tokens are stored exclusively as SHA-256 `token_hash` (zero plaintext tokens in Postgres).
- [ ] All four checks (`fmt`, `clippy`, `test`, `deny`) and live `integration` tests pass.
