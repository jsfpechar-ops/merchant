//! Bot Shield allow-lists and nightly SIVT completion tracking (`05c`).
//!
//! An allow-list entry is either a keyed digest of an address (`ip_hash`), an autonomous-system
//! number, or a user-agent substring. A raw address never reaches Postgres, ClickHouse or a log
//! line (`AGENTS.md` §4): the API hashes it with an HMAC keyed by `TOKEN_ENCRYPTION_KEY`, and the
//! digest is the only value that is stored.

use anyhow::Context;
use chrono::{DateTime, NaiveDate, Utc};
use hmac::{Hmac, KeyInit, Mac};
use sc_core::TenantId;
use sha2::Sha256;
use sqlx::PgPool;

pub const ENTRY_KIND_IP_HASH: &str = "ip_hash";
pub const ENTRY_KIND_ASN: &str = "asn";
pub const ENTRY_KIND_UA_SUBSTRING: &str = "ua_substring";

/// The three kinds `ivt_allowlists.entry_kind` accepts (`0012_`).
pub const ENTRY_KINDS: [&str; 3] = [ENTRY_KIND_IP_HASH, ENTRY_KIND_ASN, ENTRY_KIND_UA_SUBSTRING];

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AllowlistEntry {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub entry_kind: String,
    pub entry_hash: String,
    pub label: String,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SivtRunRow {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub billing_day: NaiveDate,
    pub events_scored: i64,
    pub events_flagged: i64,
    pub completed_at: DateTime<Utc>,
}

/// One shop the nightly SIVT worker must score, read across tenants through `sc_sivt_shops()`
/// because `shops` keeps `FORCE ROW LEVEL SECURITY`.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SivtShop {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub time_zone: String,
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Keyed HMAC-SHA256 of an address entry, hex encoded (64 characters).
///
/// A plain SHA-256 of an IPv4 address is reversible by enumeration; the keyed digest is not, and
/// the key never leaves the process (`AGENTS.md` §4).
pub fn hash_ip_entry(key: &[u8; 32], entry: &str) -> anyhow::Result<String> {
    let address = entry.trim();
    if address.is_empty() {
        anyhow::bail!("an address entry cannot be empty");
    }
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key)
        .context("build the HMAC-SHA256 digest for an address entry")?;
    mac.update(address.as_bytes());
    Ok(encode_hex(&mac.finalize().into_bytes()))
}

/// Canonical stored form for a non-address entry: trimmed, and ASNs normalised to `AS<n>`.
pub fn canonical_entry(kind: &str, entry: &str) -> anyhow::Result<String> {
    let value = entry.trim();
    if value.is_empty() {
        anyhow::bail!("an allow-list entry cannot be empty");
    }
    match kind {
        ENTRY_KIND_IP_HASH | ENTRY_KIND_UA_SUBSTRING => Ok(value.to_string()),
        ENTRY_KIND_ASN => {
            let digits = value
                .strip_prefix("AS")
                .or_else(|| value.strip_prefix("as"))
                .unwrap_or(value)
                .trim();
            let number: u32 = digits
                .parse()
                .context("an ASN entry must be a whole number such as 24940 or AS24940")?;
            if number == 0 {
                anyhow::bail!("an ASN entry must be greater than zero");
            }
            Ok(format!("AS{number}"))
        }
        other => anyhow::bail!("unknown allow-list entry kind `{other}`"),
    }
}

pub async fn list_allowlist_entries(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
) -> anyhow::Result<Vec<AllowlistEntry>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, AllowlistEntry>(
        "SELECT id, tenant_id, shop_id, entry_kind, entry_hash, label, created_by, created_at \
         FROM ivt_allowlists WHERE tenant_id = $1 AND shop_id = $2 \
         ORDER BY entry_kind, created_at, id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .fetch_all(&mut *tx)
    .await
    .context("list allow-list entries")?;
    tx.commit().await.context("commit list allow-list")?;
    Ok(rows)
}

/// Inserts an entry idempotently: the `UNIQUE (shop_id, entry_kind, entry_hash)` key means
/// re-submitting the same address returns the existing row instead of duplicating it.
pub async fn insert_allowlist_entry(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    entry_kind: &str,
    entry_hash: &str,
    label: &str,
    created_by: &str,
) -> anyhow::Result<i64> {
    if !ENTRY_KINDS.contains(&entry_kind) {
        anyhow::bail!("unknown allow-list entry kind `{entry_kind}`");
    }
    if entry_hash.trim().is_empty() {
        anyhow::bail!("an allow-list entry cannot be empty");
    }
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let inserted: Option<i64> = sqlx::query_scalar(
        "INSERT INTO ivt_allowlists \
         (tenant_id, shop_id, entry_kind, entry_hash, label, created_by) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (shop_id, entry_kind, entry_hash) DO NOTHING RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(entry_kind)
    .bind(entry_hash)
    .bind(label)
    .bind(created_by)
    .fetch_optional(&mut *tx)
    .await
    .context("insert allow-list entry")?;

    let id = match inserted {
        Some(id) => id,
        None => sqlx::query_scalar(
            "SELECT id FROM ivt_allowlists \
             WHERE tenant_id = $1 AND shop_id = $2 AND entry_kind = $3 AND entry_hash = $4",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .bind(entry_kind)
        .bind(entry_hash)
        .fetch_one(&mut *tx)
        .await
        .context("read the existing allow-list entry")?,
    };

    tx.commit().await.context("commit allow-list insert")?;
    Ok(id)
}

/// Removes one entry. Returns `false` when it was already gone or belongs to another shop.
pub async fn delete_allowlist_entry(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    entry_id: i64,
) -> anyhow::Result<bool> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let affected =
        sqlx::query("DELETE FROM ivt_allowlists WHERE tenant_id = $1 AND shop_id = $2 AND id = $3")
            .bind(tenant_id.as_i64())
            .bind(shop_id)
            .bind(entry_id)
            .execute(&mut *tx)
            .await
            .context("delete allow-list entry")?
            .rows_affected();
    tx.commit().await.context("commit allow-list delete")?;
    Ok(affected > 0)
}

/// Records that nightly SIVT scoring finished for one shop-day. The `UNIQUE (shop_id, billing_day)`
/// key, plus `ON CONFLICT DO NOTHING`, keeps a re-run from rewriting the first completion.
pub async fn record_sivt_run_complete(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    billing_day: NaiveDate,
    events_scored: i64,
    events_flagged: i64,
) -> anyhow::Result<bool> {
    if events_scored < 0 || events_flagged < 0 {
        anyhow::bail!("SIVT run counters cannot be negative");
    }
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let inserted: Option<i64> = sqlx::query_scalar(
        "INSERT INTO sivt_runs (tenant_id, shop_id, billing_day, events_scored, events_flagged) \
         VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (shop_id, billing_day) DO NOTHING RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(billing_day)
    .bind(events_scored)
    .bind(events_flagged)
    .fetch_optional(&mut *tx)
    .await
    .context("record SIVT run completion")?;
    tx.commit().await.context("commit SIVT run completion")?;
    Ok(inserted.is_some())
}

/// Whether nightly SIVT scoring already completed for a shop-day; the `05d` billing close gate.
pub async fn is_sivt_complete_for_day(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    billing_day: NaiveDate,
) -> anyhow::Result<bool> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM sivt_runs WHERE tenant_id = $1 AND shop_id = $2 AND billing_day = $3",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(billing_day)
    .fetch_optional(&mut *tx)
    .await
    .context("read SIVT completion for a shop-day")?;
    tx.commit().await.context("commit SIVT completion read")?;
    Ok(found.is_some())
}

pub async fn get_sivt_run(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    billing_day: NaiveDate,
) -> anyhow::Result<Option<SivtRunRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, SivtRunRow>(
        "SELECT tenant_id, shop_id, billing_day, events_scored, events_flagged, completed_at \
         FROM sivt_runs WHERE tenant_id = $1 AND shop_id = $2 AND billing_day = $3",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(billing_day)
    .fetch_optional(&mut *tx)
    .await
    .context("get SIVT run")?;
    tx.commit().await.context("commit get SIVT run")?;
    Ok(row)
}

/// Every shop with a time zone, without a tenant context (used by the nightly SIVT loop).
pub async fn load_sivt_shops(pool: &PgPool) -> anyhow::Result<Vec<SivtShop>> {
    sqlx::query_as::<_, SivtShop>("SELECT tenant_id, shop_id, time_zone FROM sc_sivt_shops()")
        .fetch_all(pool)
        .await
        .context("load SIVT shops")
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7u8; 32];

    #[test]
    fn an_address_entry_is_hashed_to_64_hex_characters() {
        let digest = hash_ip_entry(&KEY, "203.0.113.42").expect("digest");
        assert_eq!(digest.len(), 64);
        assert!(digest.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert!(!digest.contains("203.0.113.42"));
    }

    #[test]
    fn the_same_address_hashes_identically_and_a_different_key_does_not() {
        let first = hash_ip_entry(&KEY, "203.0.113.42").expect("digest");
        let again = hash_ip_entry(&KEY, " 203.0.113.42 ").expect("digest");
        assert_eq!(first, again, "the digest is deterministic for one key");

        let other = hash_ip_entry(&[9u8; 32], "203.0.113.42").expect("digest");
        assert_ne!(
            first, other,
            "the key is what makes the digest non-reversible"
        );
    }

    #[test]
    fn an_empty_address_is_refused() {
        assert!(hash_ip_entry(&KEY, "   ").is_err());
    }

    #[test]
    fn asn_entries_are_canonicalised_and_validated() {
        assert_eq!(canonical_entry("asn", "24940").expect("asn"), "AS24940");
        assert_eq!(canonical_entry("asn", " AS24940 ").expect("asn"), "AS24940");
        assert!(canonical_entry("asn", "0").is_err());
        assert!(canonical_entry("asn", "google").is_err());
    }

    #[test]
    fn user_agent_substrings_are_stored_trimmed_and_untouched() {
        assert_eq!(
            canonical_entry("ua_substring", " HeadlessChrome ").expect("ua"),
            "HeadlessChrome"
        );
        assert_eq!(canonical_entry("ip_hash", "abc").expect("ip"), "abc");
    }

    #[test]
    fn every_documented_entry_kind_is_known() {
        assert_eq!(ENTRY_KINDS.len(), 3);
        assert!(ENTRY_KINDS.contains(&ENTRY_KIND_IP_HASH));
        assert!(ENTRY_KINDS.contains(&ENTRY_KIND_ASN));
        assert!(ENTRY_KINDS.contains(&ENTRY_KIND_UA_SUBSTRING));
        assert!(canonical_entry("cidr", "10.0.0.0/8").is_err());
    }
}
