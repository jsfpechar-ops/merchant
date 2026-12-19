# Brief `09m` — MCP Write-Scope Gate Fix, `writes.rs` Client Binding, Constant-Time Verifier & Shop-Scope Enforcement

*Paste everything below the line into your implementing AI on a clean branch off `main` (Phase 2 — independent of Shoptet v1 launch; required before setting `MCP_ISSUER`).*

---

## 1. Explicit Scope Boundary

* **Allowed files to edit:**
  * `crates/mcp/Cargo.toml` *(add `sha2.workspace = true` and `subtle.workspace = true` — both already in root `Cargo.toml` `[workspace.dependencies]`)*
  * `crates/mcp/src/auth.rs`
  * `crates/mcp/src/server.rs`
  * `crates/mcp/src/http.rs`
  * `crates/mcp/src/writes.rs`
* **Explicitly out of scope:** Changing any registered action name or risk class in `crates/actions/src/registry.rs`.

## 2. Verbatim Contracts (Verified Against `main`)

### A. Fix Read-Only Scope Privilege Escalation (`required_scope_for_tool` in `crates/mcp/src/auth.rs`)

* **Bug (GAP-38):** `"set_product_rule"` and `"swap_out_of_stock"` are mutating write tools (`!action.is_read` in `ActionRegistry`), yet `required_scope_for_tool` currently maps them to `Scope::CatalogRead`, letting strictly read-only tokens mutate product rules and swap SKUs! Meanwhile `"propose_publish"` mints a row in `mcp_confirmation_tokens` while requiring only `Scope::CampaignsRead`.
* Replace `required_scope_for_tool` with this **exact, contradiction-free** mapping (note: `"propose_publish"` maps to `Scope::CampaignsWriteDraft`, which requires a non-read grant while keeping `read_tools_never_require_a_write_scope` green!):

```rust
pub fn required_scope_for_tool(tool: &str) -> Option<Scope> {
    match tool {
        "get_shop_overview"
        | "run_report"
        | "explain_metric"
        | "export_csv"
        | "get_recommendations" => Some(Scope::ReportsRead),
        "search_catalog" => Some(Scope::CatalogRead),
        "list_placements"
        | "list_campaigns"
        | "get_campaign"
        | "preview"
        | "get_activity_log" => Some(Scope::CampaignsRead),
        "set_product_rule"
        | "swap_out_of_stock"
        | "propose_publish"
        | "pause"
        | "pause_line_item"
        | "undo_change"
        | "create_campaign_draft"
        | "update_campaign_draft"
        | "schedule_season" => Some(Scope::CampaignsWriteDraft),
        "publish" | "publish_campaign" | "rollback_publish" => Some(Scope::CampaignsPublish),
        "upload_creative" | "approve_creative_variant" => Some(Scope::CreativesWrite),
        "set_placement_enabled" | "run_experiment" => Some(Scope::SettingsWrite),
        "adjust_sponsor_budget" | "set_reserve_price" => Some(Scope::SponsorsWrite),
        _ => None,
    }
}
```

* Add a unit test asserting that **every** action in `ActionRegistry::all()` with `!action.is_read` maps to a scope `s` where `!ScopeSet::of([s]).is_read_only()`.

### B. Enforce `claims.covers_shop(shop_id)` at HTTP Gate & `record.client_id == claims.client_id` in `writes.rs`

* In `crates/mcp/src/auth.rs`:
  * Extend `RpcEnvelope` with `pub shop_id: Option<i64>` extracted from `value.get("params").and_then(|p| p.get("arguments")).and_then(|a| a.get("shop_id")).and_then(Value::as_i64)`.
  * In `McpAuthorizer::check`: when `envelope.method == "tools/call"` and `let Some(shop_id) = envelope.shop_id`, enforce:
    `if !claims.covers_shop(shop_id) { return Err(AuthError::ShopNotGranted { shop_id }); }`
    so `ShopNotGranted` is enforced structurally for **every** read and write tool before dispatch!
* In `crates/mcp/src/writes.rs` (`confirmed_call`, lines ~629-647):
  * **Bug (GAP-50):** `mcp_confirmation_tokens` records `client_id`, but `confirmed_call` never checks `record.client_id == claims.client_id`.
  * Verify `if record.client_id != claims.client_id` before executing the confirmed publish and return a clear denial (`403` / `WriteError::ConfirmationClientMismatch`) without consuming or executing another OAuth client's token!

### C. SHA-256 Constant-Time `StaticTokenVerifier`, Safe `WWW-Authenticate` & `400` vs `401` Separation (`crates/mcp/src/auth.rs`)

* In `StaticTokenVerifier`:
  * Store `Vec<([u8; 32], TokenClaims)>` (SHA-256 digests computed via `sha2::Sha256::digest`) instead of plaintext `BTreeMap<String, TokenClaims>`.
  * In `verify(&self, bearer: &str)`: hash `bearer.as_bytes()` with `Sha256` and iterate over **all** entries comparing digests with `subtle::ConstantTimeEq::ct_eq` (without early-return short-circuiting) so raw bearer tokens are not kept in heap keys and lookup is constant-time.
* In `McpRejection::from_auth`: sanitize `resource_metadata` by stripping `"`, `\`, `\r`, and `\n` before interpolating into `WWW-Authenticate`.
* Add `AuthError::MalformedRpc(&'static str)` returning `StatusCode::BAD_REQUEST` (`400`) with `www_authenticate: None` for syntactically invalid JSON-RPC bodies so OAuth 2.1 clients never discard a valid bearer token on a `400` syntax error. (Keep unknown tool names returning `400 Bad Request` and update `unknown_tools_are_rejected_before_dispatch` in `auth.rs` accordingly.)

### D. Clean Read-Only `list_tools` Filtering & Accurate Server Info (`crates/mcp/src/server.rs`, `http.rs`, `writes.rs`)

* In `ScMcpServer::list_tools` (`crates/mcp/src/server.rs`):
  * Check `self.authorized(&context)`:
    * If `self.writes.is_some()` AND `authorized.is_some_and(|a| !a.claims.scopes.is_read_only())`, return `read_tools() + write_tools()` (sorted).
    * Otherwise (either `self.writes.is_none()` OR the token is strictly read-only `is_read_only() == true`), return only pure read tools (omit `write_tools()` and omit `"propose_publish"` when the token lacks `Scope::CampaignsWriteDraft`).
  * This cleanly keeps `a_write_enabled_endpoint_lists_the_write_tools` in `crates/mcp/src/http.rs` green (its token holds `Scope::CampaignsPublish`, which is `!is_read_only()`) while ensuring strictly read-only tokens never see mutating tools!
* In `ScMcpServer::get_info()`:
  * When `self.writes.is_some()`: `"Authenticated MCP access to a merchant shop (policy-gated writes enabled)"`.
  * When `self.writes.is_none()`: `"Read-only MCP access to a merchant shop"`.
* Update any unit test fixtures in `crates/mcp/src/writes.rs` / `http.rs` that previously called `set_product_rule`, `swap_out_of_stock`, or `propose_publish` with only `CatalogRead`/`CampaignsRead` so those tests explicitly grant `Scope::CampaignsWriteDraft`.

## 3. Critical Traps — Do NOT Do These

* **Do NOT forget `crates/mcp/Cargo.toml`:** `sha2` and `subtle` are currently absent from `crates/mcp/Cargo.toml` (both exist in root `Cargo.toml` `[workspace.dependencies]`).
* **Do NOT map `"propose_publish"` to `Scope::CampaignsPublish`:** `"propose_publish"` has `is_read: true` in `ActionRegistry`; mapping it to `Scope::CampaignsWriteDraft` prevents read-only minting AND keeps `read_tools_never_require_a_write_scope` passing.
* **No `.unwrap()` / `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Add `sha2.workspace = true` and `subtle.workspace = true` to `crates/mcp/Cargo.toml`; update `crates/mcp/src/auth.rs` (`required_scope_for_tool`, SHA-256 + `ConstantTimeEq` verifier, `covers_shop` HTTP gate, `MalformedRpc` `400`, header sanitization).
   Checkpoint: `cargo test -p sc-mcp auth::tests`
2. Add `record.client_id == claims.client_id` check in `crates/mcp/src/writes.rs`, update `ScMcpServer::list_tools` + `get_info` in `crates/mcp/src/server.rs`, and update affected test token scopes in `writes.rs` / `http.rs`.
   Checkpoint: `cargo test -p sc-mcp`
3. Run all four verification gates:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| Read-only token blocked from writes | Token `[CatalogRead, CampaignsRead, ReportsRead]` calling `set_product_rule`, `swap_out_of_stock`, or `propose_publish` | `403 Forbidden` (`insufficient_scope`) at `McpAuthorizer` |
| Every `!is_read` action needs write scope | Iterate `ActionRegistry::all().filter(|a| !a.is_read)` | `!ScopeSet::of([scope]).is_read_only()` holds for every action |
| Shop scope enforced at HTTP gate | Token `shop_ids: [9]` calling `pause_line_item` on `shop_id: 10` | `403 Forbidden` (`ShopNotGranted`) before reaching `McpWriteService` |
| Confirmation token `client_id` binding | Client A runs `propose_publish`, Client B (same tenant+shop) submits token to `publish` | Rejected without executing publish |
| Read-only `tools/list` | Token `[ReportsRead]` on write-enabled server | Lists only pure read tools (no write tools, no `propose_publish`) |
| Malformed JSON-RPC with valid token | Valid bearer token + `{not-json` body | `400 Bad Request` with **no** `WWW-Authenticate: Bearer error="invalid_token"` |
| Constant-time `StaticTokenVerifier` | Valid vs invalid token | Valid -> `Ok(claims)`; invalid -> `Err(InvalidToken)` (`401`) |

## 6. Orchestrator Review Checklist

- [ ] `crates/mcp/Cargo.toml` adds `sha2.workspace = true` and `subtle.workspace = true`.
- [ ] Every action with `!action.is_read` in `ActionRegistry` requires a non-read scope; `"propose_publish"` requires `Scope::CampaignsWriteDraft`.
- [ ] `McpAuthorizer::check` enforces `claims.covers_shop(shop_id)` when `params.arguments.shop_id` is present.
- [ ] `crates/mcp/src/writes.rs` rejects confirmation tokens where `record.client_id != claims.client_id`.
- [ ] `StaticTokenVerifier` stores `[u8; 32]` SHA-256 digests and compares with `subtle::ConstantTimeEq`.
- [ ] All four verification commands (`fmt`, `clippy`, `test`, `deny`) pass with exit code `0`.
