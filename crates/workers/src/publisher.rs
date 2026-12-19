//! Setup compiler and its CDN target (`docs/RUNTIME-PROTOCOL.md` §3.3, §5.3).
//!
//! The compiler is a pure function over a [`Bundle`] so the published document can be tested
//! without a database; only loading the bundle and driving the publish state machine touch
//! Postgres and the CDN.

use anyhow::Context;
use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use sc_core::ad_rules::{validate_placement_fallback, validate_safe_href};
use sc_core::limits::{PLACEMENT_BACKUP_PRODUCTS, SETUP_VALIDITY};
pub use sc_core::setup::aspect_for_format;
use sc_core::setup::{SetupDocument, VersionCheckPayload};
use sc_core::state_machines::{PublishEvent, PublishState};
use sc_core::TenantId;
use sc_db::repos::products::ProductRow;
use sc_shoptet::purge::CloudflarePurger;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::catalog_drift::PlatformPublishers;

/// Setup documents stay small enough that the browser parses them in one tick.
pub const MAX_SETUP_BYTES: usize = 256 * 1024;
/// `docs/RUNTIME-PROTOCOL.md` §3.3 schema version this compiler emits.
pub const SETUP_SCHEMA: u16 = 3;
pub const PUSH_ATTEMPTS: u32 = 3;
pub const DEFAULT_COLLECTOR_URL: &str = "https://collector.merchant.example.eu/v1/e";
pub const DEFAULT_CONSENT_MODE: &str = "aggregate";

/// Line items inherit readiness from their `Live` campaign, but an explicitly stopped line item
/// must never be published — even though only campaigns carry a full state machine.
const BLOCKED_LINE_ITEM_STATES: [&str; 4] = ["paused", "exhausted", "archived", "retired"];
/// Only approved creatives may reach a shopper.
const PUBLISHABLE_CREATIVE_STATES: [&str; 2] = ["approved", "in_use"];
/// Creatives whose slot is filled from the merchant's catalogue instead of an uploaded asset.
const PRODUCT_CREATIVE_KINDS: [&str; 2] = ["product_list", "product_rule"];

#[derive(Debug, Clone)]
pub struct CreativeInput {
    pub id: i64,
    pub kind: String,
    pub content_hash: String,
    pub href: Option<String>,
    pub alt_text: String,
    pub asset_urls: Value,
    pub state: String,
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub line_item_id: i64,
    pub campaign_id: i64,
    pub sponsor_id: Option<i64>,
    pub placement_id: i64,
    pub tier: i16,
    pub weight: i32,
    pub pacing_probability: f32,
    pub requires_consent: bool,
    pub frequency_cap: Option<Value>,
    pub campaign_kind: String,
    pub starts_at: Option<DateTime<Utc>>,
    pub ends_at: Option<DateTime<Utc>>,
    pub advertiser_name: Option<String>,
    pub payer_name: Option<String>,
    pub line_item_state: String,
    /// Integer GSP bid in minor units; `0` means "no bid", so nothing changes for an unpriced
    /// sponsor (`05b`).
    pub bid_minor: i64,
    /// Relevance in basis points, `0..=10_000`.
    pub relevance_score_bp: u32,
    pub targeting: Value,
    pub creatives: Vec<CreativeInput>,
}

impl Candidate {
    pub fn is_sponsor(&self) -> bool {
        self.campaign_kind == "sponsor"
    }

    pub fn is_blocked(&self) -> bool {
        BLOCKED_LINE_ITEM_STATES.contains(&self.line_item_state.as_str()) || self.is_exhausted()
    }

    pub fn is_exhausted(&self) -> bool {
        self.pacing_probability <= 0.0
    }

    /// A sponsored candidate may only enter the auction when it clears the placement's reserve price
    /// and relevance floor. House candidates are unaffected.
    pub fn clears_auction_terms(&self, reserve_price_minor: i64, relevance_floor_bp: u32) -> bool {
        !self.is_sponsor()
            || (self.bid_minor >= reserve_price_minor
                && self.relevance_score_bp >= relevance_floor_bp
                && self.relevance_score_bp <= crate::gsp::RELEVANCE_SCALE_BP)
    }

    /// How many sponsored product slots this line item asks for (`n`). Product creatives carry
    /// `count` (or an explicit `product_ids` list) in `asset_urls`; anything else asks for none.
    pub fn product_slot_count(&self) -> usize {
        self.product_slot_creative()
            .map(creative_slot_count)
            .unwrap_or(0)
    }

    /// The SKUs this line item pins, in the merchant's order, when its widest product creative is
    /// a `product_list` carrying an explicit `product_ids` list. `None` means the slot is filled
    /// from the ranked in-stock catalogue (`product_rule`, or `product_list` without a list).
    fn pinned_products(&self) -> Option<Vec<String>> {
        let creative = self.product_slot_creative()?;
        if creative.kind != "product_list" {
            return None;
        }
        creative
            .asset_urls
            .get("product_ids")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| id.as_str().map(str::to_string))
                    .collect()
            })
            .filter(|ids: &Vec<String>| !ids.is_empty())
    }

    fn product_slot_creative(&self) -> Option<&CreativeInput> {
        self.publishable_creatives()
            .into_iter()
            .filter(|creative| PRODUCT_CREATIVE_KINDS.contains(&creative.kind.as_str()))
            .max_by_key(|creative| creative_slot_count(creative))
    }

    fn publishable_creatives(&self) -> Vec<&CreativeInput> {
        self.creatives
            .iter()
            .filter(|creative| PUBLISHABLE_CREATIVE_STATES.contains(&creative.state.as_str()))
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct PlacementInput {
    pub id: i64,
    pub format: String,
    pub page_types: Value,
    pub anchor: Value,
    pub active: bool,
    /// Integer reserve price in minor units (`05b`); `0` disables the reserve.
    pub reserve_price_minor: i64,
    /// Minimum relevance in basis points; `0` admits every bid.
    pub relevance_floor_bp: u32,
}

#[derive(Debug, Clone)]
pub struct Bundle {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub shop_external_id: String,
    pub kill_switch: bool,
    pub platform: String,
    pub time_zone: String,
    pub currency: String,
    pub placements: Vec<PlacementInput>,
    pub candidates: Vec<Candidate>,
    /// In-stock catalogue rows for the shop, ranked by `ext_id`: out-of-stock SKUs never enter the
    /// document and every product slot is packed from this list with `n + 2` backups.
    pub products: Vec<ProductRow>,
}

/// Integer-only money formatting for the browser: never a float.
pub fn format_money_minor(minor: i64, currency: &str) -> String {
    sc_core::money::format_money_minor(minor, currency)
}

/// How many SKUs one product creative asks for: `count`, else the length of its `product_ids`
/// list, else a single slot.
fn creative_slot_count(creative: &CreativeInput) -> usize {
    if let Some(count) = creative.asset_urls.get("count").and_then(Value::as_u64) {
        return usize::try_from(count).unwrap_or(usize::MAX);
    }
    creative
        .asset_urls
        .get("product_ids")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(1)
}

/// Up to `n + PLACEMENT_BACKUP_PRODUCTS` in-stock items for one product slot.
///
/// A pinned list keeps the merchant's exact SKUs in the merchant's order, so two
/// `product_list` creatives never share each other's products; only an unpinned
/// `product_rule` falls back to the ranked in-stock catalogue.
fn packed_products(
    products: &[ProductRow],
    pinned: Option<&[String]>,
    slots: usize,
) -> Vec<ProductRow> {
    if slots == 0 {
        return Vec::new();
    }
    let wanted = slots.saturating_add(PLACEMENT_BACKUP_PRODUCTS);
    match pinned {
        Some(ids) => ids
            .iter()
            .filter_map(|id| products.iter().find(|product| &product.ext_id == id))
            .filter(|product| product.in_stock)
            .take(wanted)
            .cloned()
            .collect(),
        None => products
            .iter()
            .filter(|product| product.in_stock)
            .take(wanted)
            .cloned()
            .collect(),
    }
}

fn string_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn asset_url(assets: &Value, key: &str) -> Option<String> {
    assets
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|url| url.starts_with('/') || url.starts_with("https://"))
}

/// Rotation share inside one line item, so `p` in the document is the full published
/// probability (pacing × rotation) that `sdk/src/decision.js` multiplies out.
fn creative_entry(creative: &CreativeInput, share: f64, sponsored: bool) -> Value {
    let desktop = asset_url(&creative.asset_urls, "desktop");
    let tablet = asset_url(&creative.asset_urls, "tablet");
    let mobile = asset_url(&creative.asset_urls, "mobile");
    let headline = creative
        .asset_urls
        .get("headline")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let cta = creative
        .asset_urls
        .get("cta")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let title = creative
        .asset_urls
        .get("headline")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&creative.alt_text);
    let mut img = serde_json::Map::new();
    img.insert("d".to_string(), json!(desktop));
    // Only dual-mode studio uploads carry tablet art; legacy creatives omit "t" so older SDKs
    // keep falling back to "d" unchanged.
    if let Some(tablet) = tablet {
        img.insert("t".to_string(), json!(tablet));
    }
    img.insert("m".to_string(), json!(mobile));
    json!({
        "id": creative.id,
        "hash": creative.content_hash,
        "p": share,
        "img": Value::Object(img),
        "href": creative.href,
        "alt": creative.alt_text,
        "rel": if sponsored { "sponsored" } else { "" },
        "headline": headline,
        "cta": cta,
        "title": title,
    })
}

/// Builds the exact document `sdk/src/decision.js`, `sdk/src/entry.js`, and `version-check.js` expect.
pub fn compile_setup(
    bundle: &Bundle,
    version: i64,
    published_at: DateTime<Utc>,
    collector: &str,
) -> anyhow::Result<Value> {
    Ok(compile_setup_with_catalog(bundle, version, published_at, collector)?.0)
}

/// Runs the integer GSP auction for one placement and returns its winners. A placement serves one
/// sponsored slot at a time in the compiled document, so the auction takes at most one winner; the
/// caller's `n + 2` product backups are unaffected.
fn gsp_outcome(
    placement: &PlacementInput,
    candidates: &[&Candidate],
) -> Vec<crate::gsp::AuctionWinner> {
    let bids: Vec<crate::gsp::AuctionBid> = candidates
        .iter()
        .filter(|candidate| candidate.is_sponsor())
        .map(|candidate| crate::gsp::AuctionBid {
            line_item_id: candidate.line_item_id,
            sponsor_id: candidate.sponsor_id.unwrap_or(0),
            bid_minor: candidate.bid_minor,
            relevance_score_bp: candidate.relevance_score_bp,
        })
        .collect();
    crate::gsp::run_gsp_auction(
        &bids,
        placement.reserve_price_minor,
        placement.relevance_floor_bp,
        1,
    )
}

/// [`compile_setup`] plus every advertised `(ext_id, line_item_id)` pair, primary and backup
/// slots included, so `04a`'s O(1) webhook filter can never miss a live or backup SKU.
pub fn compile_setup_with_catalog(
    bundle: &Bundle,
    version: i64,
    published_at: DateTime<Utc>,
    collector: &str,
) -> anyhow::Result<(Value, Vec<(String, i64)>)> {
    let valid_until = published_at + chrono::Duration::seconds(SETUP_VALIDITY.as_secs() as i64);
    let mut placements = Vec::new();
    let mut advertised: Vec<(String, i64)> = Vec::new();

    for placement in bundle
        .placements
        .iter()
        .filter(|placement| placement.active)
    {
        let eligible: Vec<&Candidate> = bundle
            .candidates
            .iter()
            .filter(|candidate| candidate.placement_id == placement.id)
            .filter(|candidate| !candidate.is_blocked())
            .filter(|candidate| !candidate.publishable_creatives().is_empty())
            .collect();

        // Out-of-stock hard exclusion: a product candidate with no in-stock SKU left is dropped,
        // so a sold-out sponsored slot falls back to the live House creative instead of shipping
        // an empty box to the storefront.
        let mut candidates: Vec<&Candidate> = eligible
            .iter()
            .copied()
            .filter(|candidate| {
                let slots = candidate.product_slot_count();
                slots == 0
                    || !packed_products(
                        &bundle.products,
                        candidate.pinned_products().as_deref(),
                        slots,
                    )
                    .is_empty()
            })
            .filter(|candidate| {
                candidate.clears_auction_terms(
                    placement.reserve_price_minor,
                    placement.relevance_floor_bp,
                )
            })
            .collect();
        candidates.sort_by_key(|candidate| (candidate.tier, candidate.line_item_id));
        let auction = gsp_outcome(placement, &candidates);

        if candidates.is_empty() && !eligible.is_empty() {
            anyhow::bail!(
                "placement {} lost every candidate to out-of-stock products and has no live House fallback",
                placement.id
            );
        }

        if candidates.is_empty() {
            placements.push(json!({
                "id": placement.id,
                "format": placement.format,
                "page_types": string_list(&placement.page_types),
                "anchor": placement.anchor,
                "aspect": aspect_for_format(&placement.format),
                "fallback": Value::Null,
                "collapsed": true,
                "candidates": [],
            }));
            continue;
        }

        let house_fallback = candidates
            .iter()
            .filter(|candidate| !candidate.is_sponsor())
            .max_by_key(|candidate| candidate.tier);

        let fallback = house_fallback
            .map(|candidate| candidate.line_item_id)
            .ok_or_else(|| {
                anyhow::anyhow!("placement {} has no live House fallback", placement.id)
            })?;

        let compiled = candidates
            .iter()
            .map(|candidate| {
                let creatives = candidate.publishable_creatives();
                let total: f64 = creatives
                    .iter()
                    .map(|creative| f64::from(creative_weight(creative)))
                    .sum();
                let entries = creatives
                    .iter()
                    .map(|creative| {
                        let share = if total > 0.0 {
                            f64::from(creative_weight(creative)) / total
                        } else {
                            1.0 / creatives.len().max(1) as f64
                        };
                        creative_entry(creative, share, candidate.is_sponsor())
                    })
                    .collect::<Vec<Value>>();

                let sponsor = if candidate.is_sponsor() {
                    json!({
                        "advertiser": candidate.advertiser_name.clone().unwrap_or_default(),
                        "paid_by": candidate.payer_name.clone().unwrap_or_default(),
                    })
                } else {
                    Value::Null
                };

                let mut entry = json!({
                    "li": candidate.line_item_id,
                    "campaign_id": candidate.campaign_id,
                    "sponsor_id": candidate.sponsor_id.unwrap_or(0),
                    "tier": candidate.tier,
                    "weight": candidate.weight,
                    "start": candidate.starts_at,
                    "end": candidate.ends_at,
                    "pacing": candidate.pacing_probability,
                    "requires_consent": candidate.requires_consent,
                    "exhausted": candidate.is_exhausted(),
                    "freq_cap": candidate.frequency_cap,
                    "targeting": candidate.targeting,
                    "sponsor": sponsor,
                    "creatives": entries,
                });

                if candidate.is_sponsor() {
                    let winner = auction
                        .iter()
                        .find(|winner| winner.line_item_id == candidate.line_item_id);
                    if let Some(object) = entry.as_object_mut() {
                        object.insert(
                            "gsp_rank".to_string(),
                            match winner {
                                Some(_) => json!(1),
                                None => Value::Null,
                            },
                        );
                        object.insert(
                            "clearing_price_minor".to_string(),
                            match winner {
                                Some(winner) => json!(winner.clearing_price_minor),
                                None => json!(candidate.bid_minor),
                            },
                        );
                        object.insert("bid_minor".to_string(), json!(candidate.bid_minor));
                        object.insert(
                            "relevance_score_bp".to_string(),
                            json!(candidate.relevance_score_bp),
                        );
                    }
                }

                let slots = candidate.product_slot_count();
                if slots > 0 {
                    let packed = packed_products(
                        &bundle.products,
                        candidate.pinned_products().as_deref(),
                        slots,
                    );
                    let payload = sc_db::repos::products::product_candidate_json(
                        slots,
                        &packed,
                        format_money_minor,
                    );
                    if let (Some(object), Value::Object(fields)) = (entry.as_object_mut(), payload)
                    {
                        for (key, value) in fields {
                            object.insert(key, value);
                        }
                    }
                    for product in packed {
                        advertised.push((product.ext_id.clone(), candidate.line_item_id));
                    }
                }
                entry
            })
            .collect::<Vec<Value>>();

        placements.push(json!({
            "id": placement.id,
            "format": placement.format,
            "page_types": string_list(&placement.page_types),
            "anchor": placement.anchor,
            "aspect": aspect_for_format(&placement.format),
            "fallback": fallback,
            "collapsed": false,
            "reserve_price_minor": placement.reserve_price_minor,
            "relevance_floor_bp": placement.relevance_floor_bp,
            "auction_winner_minor": auction
                .first()
                .map(|winner| winner.clearing_price_minor)
                .unwrap_or(0),
            "candidates": compiled,
        }));
    }

    for placement in &placements {
        let collapsed = placement
            .get("collapsed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if collapsed {
            continue;
        }
        let has_fallback = placement.get("fallback").and_then(Value::as_i64).is_some();
        validate_placement_fallback(has_fallback)
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    }

    let document = json!({
        "schema": SETUP_SCHEMA,
        "shop": if bundle.shop_external_id.is_empty() {
            format!("shp_{}", bundle.shop_id)
        } else {
            bundle.shop_external_id.clone()
        },
        "shop_id": bundle.shop_id,
        "tenant_id": bundle.tenant_id,
        "version": version,
        "published_at": published_at,
        "valid_until": valid_until,
        "server_time": published_at,
        "kill": bundle.kill_switch,
        "consent": {
            "mode": DEFAULT_CONSENT_MODE,
            "adapters": ["shoptet", "gpp", "tcf", "gcm"],
        },
        "collector": collector,
        "placements": placements,
        "sponsored_products": {},
    });

    let bytes = serde_json::to_vec(&document).context("serialize setup document")?;
    if bytes.len() > MAX_SETUP_BYTES {
        anyhow::bail!(
            "setup document is {} bytes, over the {MAX_SETUP_BYTES}-byte budget",
            bytes.len()
        );
    }

    advertised.sort();
    advertised.dedup();
    Ok((document, advertised))
}

fn creative_weight(creative: &CreativeInput) -> f32 {
    creative
        .asset_urls
        .get("weight")
        .and_then(Value::as_f64)
        .map(|weight| weight as f32)
        .filter(|weight| weight.is_finite() && *weight > 0.0)
        .unwrap_or(1.0)
}

/// Rejects any document that would leak an unsafe link or an anonymous paid placement.
pub fn validate_setup(bundle: &Bundle, document: &Value) -> anyhow::Result<()> {
    for candidate in &bundle.candidates {
        for creative in candidate.publishable_creatives() {
            if let Some(href) = creative.href.as_deref() {
                validate_safe_href(href).map_err(|error| anyhow::anyhow!(error.to_string()))?;
            }
            // Product slots are filled from the catalogue, so they carry no uploaded asset.
            if PRODUCT_CREATIVE_KINDS.contains(&creative.kind.as_str()) {
                continue;
            }
            if asset_url(&creative.asset_urls, "desktop").is_none() {
                anyhow::bail!("creative {} has no desktop asset", creative.id);
            }
        }
        if candidate.is_sponsor()
            && candidate.pacing_probability > 0.0
            && (candidate
                .advertiser_name
                .as_deref()
                .unwrap_or_default()
                .trim()
                .is_empty()
                || candidate
                    .payer_name
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .is_empty())
        {
            anyhow::bail!(
                "sponsor line item {} must name the advertiser and the payer",
                candidate.line_item_id
            );
        }
    }

    let bytes = serde_json::to_vec(document).context("measure setup document")?;
    if bytes.len() > MAX_SETUP_BYTES {
        anyhow::bail!("setup document exceeds the {MAX_SETUP_BYTES}-byte budget");
    }
    Ok(())
}

pub fn version_payload(
    shop_id: i64,
    version: i64,
    kill: bool,
    now: DateTime<Utc>,
) -> anyhow::Result<VersionCheckPayload> {
    Ok(VersionCheckPayload {
        shop_id,
        version: u64::try_from(version).context("publish version must be positive")?,
        kill,
        server_time: now,
    })
}

/// Where a compiled setup is published. R2/S3 with a Cloudflare purge plugs in here.
#[async_trait]
pub trait CdnTarget: Send + Sync {
    async fn put_setup(&self, shop_id: i64, bytes: &[u8]) -> anyhow::Result<()>;
    async fn verify_setup_readable(
        &self,
        shop_id: i64,
        expected_version: u64,
    ) -> anyhow::Result<()>;
    async fn put_version(&self, shop_id: i64, bytes: &[u8]) -> anyhow::Result<()>;
    async fn current_version(&self, _shop_id: i64) -> anyhow::Result<Option<u64>> {
        Ok(None)
    }
}

fn version_from_json(bytes: &[u8]) -> anyhow::Result<u64> {
    let document: Value = serde_json::from_slice(bytes).context("parse published version")?;
    document
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("published version has no version"))
}

#[derive(Debug, Clone)]
pub struct LocalFileCdnTarget {
    root: PathBuf,
}

impl LocalFileCdnTarget {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn setup_path(&self, shop_id: i64) -> PathBuf {
        self.root.join("s").join(format!("{shop_id}.json"))
    }

    pub fn version_path(&self, shop_id: i64) -> PathBuf {
        self.root.join("v").join(format!("{shop_id}.json"))
    }

    /// Writes `<file>.tmp`, flushes it to disk and only then renames, so a reader never sees a
    /// partial file (`docs/RUNTIME-PROTOCOL.md` §5.3).
    pub fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
        sc_core::artifacts::write_atomic(path, bytes)
    }
}

#[async_trait]
impl CdnTarget for LocalFileCdnTarget {
    async fn put_setup(&self, shop_id: i64, bytes: &[u8]) -> anyhow::Result<()> {
        let incoming: Value =
            serde_json::from_slice(bytes).context("parse the setup document being published")?;
        let incoming_version = incoming
            .get("version")
            .and_then(Value::as_u64)
            .context("the setup document being published has no version")?;
        if let Ok(raw) = std::fs::read(self.version_path(shop_id)) {
            if let Ok(existing) = serde_json::from_slice::<Value>(&raw) {
                if let Some(existing_version) = existing.get("version").and_then(Value::as_u64) {
                    if existing_version > incoming_version {
                        anyhow::bail!(
                            "refusing to publish setup version {incoming_version} over the \
                             already published version {existing_version} of shop {shop_id}"
                        );
                    }
                }
            }
        }
        Self::write_atomic(&self.setup_path(shop_id), bytes)
    }

    async fn verify_setup_readable(
        &self,
        shop_id: i64,
        expected_version: u64,
    ) -> anyhow::Result<()> {
        let raw = std::fs::read(self.setup_path(shop_id)).context("read published setup")?;
        if raw.is_empty() {
            anyhow::bail!("published setup for shop {shop_id} is empty");
        }
        let document: Value = serde_json::from_slice(&raw).context("parse published setup")?;
        let version = document
            .get("version")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow::anyhow!("published setup has no version"))?;
        if version != expected_version {
            anyhow::bail!(
                "published setup version {version} does not match expected {expected_version}"
            );
        }
        let schema = document
            .get("schema")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow::anyhow!("published setup has no schema"))?;
        if schema != u64::from(SETUP_SCHEMA) {
            anyhow::bail!("published setup schema {schema} is not {SETUP_SCHEMA}");
        }
        Ok(())
    }

    async fn put_version(&self, shop_id: i64, bytes: &[u8]) -> anyhow::Result<()> {
        let incoming_version = version_from_json(bytes)?;
        if let Some(existing_version) = self.current_version(shop_id).await? {
            if existing_version > incoming_version {
                anyhow::bail!(
                    "refusing to publish version {incoming_version} over the already published \
                     version {existing_version} of shop {shop_id}"
                );
            }
        }
        Self::write_atomic(&self.version_path(shop_id), bytes)
    }

    async fn current_version(&self, shop_id: i64) -> anyhow::Result<Option<u64>> {
        match std::fs::read(self.version_path(shop_id)) {
            Ok(raw) => Ok(Some(version_from_json(&raw)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("read published version"),
        }
    }
}

/// The Cloudflare R2 target: `PUT /s/` → read-back → `PUT /v/` → Cloudflare purge.
///
/// The order is the protocol, not an implementation detail (`docs/RUNTIME-PROTOCOL.md` §5.3):
/// `/v/{shop}.json` is what every storefront polls, so it may only advance once the setup it
/// points at is proven readable from the object store. The trailing purge is what stops the
/// Cloudflare edge from serving the previous pair after a publish.
pub struct R2CdnTarget {
    store: Arc<dyn sc_storage::ObjectStore>,
    purger: CloudflarePurger,
}

impl std::fmt::Debug for R2CdnTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("R2CdnTarget")
            .finish_non_exhaustive()
    }
}

impl R2CdnTarget {
    pub fn new(store: Arc<dyn sc_storage::ObjectStore>, purger: CloudflarePurger) -> Self {
        Self { store, purger }
    }

    pub fn store(&self) -> &Arc<dyn sc_storage::ObjectStore> {
        &self.store
    }
}

#[async_trait]
impl CdnTarget for R2CdnTarget {
    async fn put_setup(&self, shop_id: i64, bytes: &[u8]) -> anyhow::Result<()> {
        let key = sc_storage::setup_object_key(shop_id);
        let incoming: Value =
            serde_json::from_slice(bytes).context("parse the setup document being published")?;
        let incoming_version = incoming
            .get("version")
            .and_then(Value::as_u64)
            .context("the setup document being published has no version")?;
        if let Some(existing_version) = self.current_version(shop_id).await? {
            if existing_version > incoming_version {
                anyhow::bail!(
                    "refusing to publish setup version {incoming_version} over the \
                     already published version {existing_version} of shop {shop_id}"
                );
            }
        }
        // Same downgrade guard as the local target: a stale publish must never overwrite a newer
        // setup, whatever Cloudflare already serves.
        if let Some(raw) = self.store.get_object(&key).await? {
            if let Ok(existing) = serde_json::from_slice::<Value>(&raw) {
                if let Some(existing_version) = existing.get("version").and_then(Value::as_u64) {
                    if existing_version > incoming_version {
                        anyhow::bail!(
                            "refusing to publish setup version {incoming_version} over the \
                             already published version {existing_version} of shop {shop_id}"
                        );
                    }
                }
            }
        }
        self.store
            .put_object(
                &key,
                Bytes::copy_from_slice(bytes),
                sc_storage::CONTENT_TYPE_JSON,
                sc_storage::CACHE_CONTROL_SETUP,
            )
            .await
    }

    async fn verify_setup_readable(
        &self,
        shop_id: i64,
        expected_version: u64,
    ) -> anyhow::Result<()> {
        let key = sc_storage::setup_object_key(shop_id);
        let raw = self.store.get_object(&key).await?.ok_or_else(|| {
            anyhow::anyhow!("published setup for shop {shop_id} is missing from the object store")
        })?;
        if raw.is_empty() {
            anyhow::bail!("published setup for shop {shop_id} is empty");
        }
        let document: Value = serde_json::from_slice(&raw).context("parse published setup")?;
        let version = document
            .get("version")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow::anyhow!("published setup has no version"))?;
        if version != expected_version {
            anyhow::bail!(
                "published setup version {version} does not match expected {expected_version}"
            );
        }
        let schema = document
            .get("schema")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow::anyhow!("published setup has no schema"))?;
        if schema != u64::from(SETUP_SCHEMA) {
            anyhow::bail!("published setup schema {schema} is not {SETUP_SCHEMA}");
        }
        Ok(())
    }

    async fn put_version(&self, shop_id: i64, bytes: &[u8]) -> anyhow::Result<()> {
        let incoming_version = version_from_json(bytes)?;
        if let Some(existing_version) = self.current_version(shop_id).await? {
            if existing_version > incoming_version {
                anyhow::bail!(
                    "refusing to publish version {incoming_version} over the already published \
                     version {existing_version} of shop {shop_id}"
                );
            }
        }
        self.store
            .put_object(
                &sc_storage::version_object_key(shop_id),
                Bytes::copy_from_slice(bytes),
                sc_storage::CONTENT_TYPE_JSON,
                sc_storage::CACHE_CONTROL_VERSION,
            )
            .await?;
        // Until the edge is purged a storefront keeps polling the previous `/v/` and therefore
        // never sees the setup that was just published.
        self.purger.purge_shop(shop_id).await?;
        Ok(())
    }

    async fn current_version(&self, shop_id: i64) -> anyhow::Result<Option<u64>> {
        self.store
            .get_object(&sc_storage::version_object_key(shop_id))
            .await?
            .map(|raw| version_from_json(&raw))
            .transpose()
    }
}

/// The target the workers publish through: R2 with a Cloudflare purge when R2 is configured, else
/// the local directory that development and CI use.
pub fn cdn_target_from_config(
    config: &crate::config::WorkerConfig,
) -> anyhow::Result<Arc<dyn CdnTarget>> {
    let Some(r2) = config.r2.clone() else {
        return Ok(Arc::new(LocalFileCdnTarget::new(&config.cdn_dir)));
    };
    let store: Arc<dyn sc_storage::ObjectStore> = Arc::new(sc_storage::R2ObjectStore::new(r2)?);
    let purger = CloudflarePurger::from_env()?;
    Ok(Arc::new(R2CdnTarget::new(store, purger)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishOutcome {
    Live,
    Invalid,
    Failed,
    Skipped,
}

struct PublishRow {
    shop_id: i64,
    version: i64,
    state: PublishState,
    setup_json: Value,
}

struct PreparedPublish {
    platform_target: Option<(sc_core::Shop, SetupDocument)>,
    setup_bytes: Vec<u8>,
    version_bytes: Vec<u8>,
}

async fn load_publish(
    pool: &PgPool,
    tenant_id: TenantId,
    publish_id: i64,
) -> anyhow::Result<Option<PublishRow>> {
    let mut tx = sc_db::begin_tenant_tx(pool, tenant_id).await?;
    let row: Option<(i64, i64, String, Value)> = sqlx::query_as(
        "SELECT shop_id, version, state, setup_json FROM publishes WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(publish_id)
    .fetch_optional(&mut *tx)
    .await
    .context("load publish request")?;
    tx.commit().await.context("commit load publish")?;
    let Some((shop_id, version, state, setup_json)) = row else {
        return Ok(None);
    };
    Ok(Some(PublishRow {
        shop_id,
        version,
        state: sc_db::repos::publishes::parse_publish_state(&state)?,
        setup_json,
    }))
}

/// One live line item plus its campaign and sponsor terms, as loaded for a setup compile.
#[derive(Debug, sqlx::FromRow)]
struct LiveLineItemRow {
    id: i64,
    campaign_id: i64,
    sponsor_id: Option<i64>,
    placement_id: i64,
    tier: i16,
    weight: i32,
    pacing_probability: f32,
    uses_visitor_data: bool,
    frequency_cap: Option<Value>,
    kind: String,
    starts_at: Option<DateTime<Utc>>,
    ends_at: Option<DateTime<Utc>>,
    advertiser_name: Option<String>,
    payer_name: Option<String>,
    state: String,
    bid_minor: i64,
    relevance_score_bp: i32,
    targeting: Value,
}

async fn load_bundle(pool: &PgPool, tenant_id: TenantId, shop_id: i64) -> anyhow::Result<Bundle> {
    let mut tx = sc_db::begin_tenant_tx(pool, tenant_id).await?;

    let shop: Option<(String, bool, String, String, String)> = sqlx::query_as(
        "SELECT external_id, kill_switch, platform, time_zone, currency FROM shops \
         WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .fetch_optional(&mut *tx)
    .await
    .context("load shop for setup")?;
    let (shop_external_id, kill_switch, platform, time_zone, currency) =
        shop.ok_or_else(|| anyhow::anyhow!("shop {shop_id} not found for this tenant"))?;

    let placement_rows: Vec<(i64, String, Value, Value, bool, i64, i32)> = sqlx::query_as(
        "SELECT id, format, page_types, anchor, active, reserve_price_minor, relevance_floor_bp \
         FROM placements WHERE tenant_id = $1 AND shop_id = $2 ORDER BY id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .fetch_all(&mut *tx)
    .await
    .context("load placements for setup")?;

    let candidate_rows: Vec<LiveLineItemRow> = sqlx::query_as(
        "SELECT li.id, li.campaign_id, c.sponsor_id, li.placement_id, li.tier, li.weight, \
                li.pacing_probability, li.uses_visitor_data, li.frequency_cap, \
                c.kind, c.starts_at, c.ends_at, s.advertiser_name, s.payer_name, li.state, \
                li.bid_minor, li.relevance_score_bp, li.targeting \
         FROM line_items li \
         JOIN campaigns c ON c.id = li.campaign_id AND c.tenant_id = li.tenant_id \
         LEFT JOIN sponsors s ON s.id = c.sponsor_id AND s.tenant_id = c.tenant_id \
         JOIN placements p ON p.id = li.placement_id AND p.tenant_id = li.tenant_id \
         WHERE li.tenant_id = $1 AND p.shop_id = $2 AND c.state = 'live' \
         ORDER BY li.placement_id, li.tier, li.id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .fetch_all(&mut *tx)
    .await
    .context("load live line items for setup")?;

    type CreativeRow = (
        i64,
        i64,
        String,
        String,
        Value,
        Option<String>,
        String,
        String,
    );
    let creative_rows: Vec<CreativeRow> = sqlx::query_as(
        "SELECT id, line_item_id, kind, content_hash, asset_urls, href, alt_text, state FROM creatives \
         WHERE tenant_id = $1 AND line_item_id = ANY($2) ORDER BY id",
    )
    .bind(tenant_id.as_i64())
    .bind(candidate_rows.iter().map(|row| row.id).collect::<Vec<i64>>())
    .fetch_all(&mut *tx)
    .await
    .context("load creatives for setup")?;

    // Only in-stock rows are loaded: an out-of-stock SKU can never reach a product slot.
    let products: Vec<ProductRow> = sqlx::query_as(
        "SELECT tenant_id, shop_id, ext_id, lang, title, url, image_url, price_minor, \
         was_price_minor, currency, in_stock FROM products \
         WHERE tenant_id = $1 AND shop_id = $2 AND in_stock ORDER BY ext_id, lang",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .fetch_all(&mut *tx)
    .await
    .context("load in-stock products for setup")?;

    tx.commit().await.context("commit setup bundle read")?;

    let mut candidates = candidate_rows
        .into_iter()
        .map(|row| Candidate {
            line_item_id: row.id,
            campaign_id: row.campaign_id,
            sponsor_id: row.sponsor_id,
            placement_id: row.placement_id,
            tier: row.tier,
            weight: row.weight,
            pacing_probability: row.pacing_probability,
            requires_consent: row.uses_visitor_data,
            frequency_cap: row.frequency_cap,
            campaign_kind: row.kind,
            starts_at: row.starts_at,
            ends_at: row.ends_at,
            advertiser_name: row.advertiser_name,
            payer_name: row.payer_name,
            line_item_state: row.state,
            bid_minor: row.bid_minor,
            relevance_score_bp: u32::try_from(row.relevance_score_bp)
                .unwrap_or(0)
                .min(crate::gsp::RELEVANCE_SCALE_BP),
            targeting: row.targeting,
            creatives: Vec::new(),
        })
        .collect::<Vec<Candidate>>();

    for creative in creative_rows {
        if let Some(candidate) = candidates
            .iter_mut()
            .find(|candidate| candidate.line_item_id == creative.1)
        {
            candidate.creatives.push(CreativeInput {
                id: creative.0,
                kind: creative.2,
                content_hash: creative.3,
                asset_urls: creative.4,
                href: creative.5,
                alt_text: creative.6,
                state: creative.7,
            });
        }
    }

    Ok(Bundle {
        tenant_id: tenant_id.as_i64(),
        shop_id,
        shop_external_id,
        kill_switch,
        platform,
        time_zone,
        currency,
        placements: placement_rows
            .into_iter()
            .map(|row| PlacementInput {
                id: row.0,
                format: row.1,
                page_types: row.2,
                anchor: row.3,
                active: row.4,
                reserve_price_minor: row.5,
                relevance_floor_bp: u32::try_from(row.6)
                    .unwrap_or(0)
                    .min(crate::gsp::RELEVANCE_SCALE_BP),
            })
            .collect(),
        candidates,
        products,
    })
}

/// Records a validation failure through the state machine, so `state_version` optimistic locking
/// and the `state_transitions` audit row stay intact.
async fn mark_invalid(
    pool: &PgPool,
    tenant_id: TenantId,
    publish_id: i64,
    reason: &str,
) -> anyhow::Result<()> {
    tracing::warn!(publish_id, reason, "publish validation failed");
    sc_db::repos::publishes::transition_publish_state_with_reason(
        pool,
        tenant_id,
        publish_id,
        PublishEvent::ValidationFailed,
        "sc-workers",
        Some(reason),
    )
    .await
    .context("mark publish invalid")?;
    Ok(())
}

async fn supersede_previous_live(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    publish_id: i64,
) -> anyhow::Result<()> {
    let mut tx = sc_db::begin_tenant_tx(pool, tenant_id).await?;
    let previous: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM publishes WHERE tenant_id = $1 AND shop_id = $2 \
         AND state = 'live' AND id <> $3 ORDER BY version DESC",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(publish_id)
    .fetch_all(&mut *tx)
    .await
    .context("load previous live publishes")?;
    tx.commit().await.context("commit previous live lookup")?;

    for id in previous {
        sc_db::repos::publishes::transition_publish_state(
            pool,
            tenant_id,
            id,
            PublishEvent::Supersede,
            "sc-workers",
        )
        .await
        .context("supersede previous publish")?;
    }
    Ok(())
}

/// Pushes `/s/{shop}.json`, proves it readable, and only then advances `/v/{shop}.json`.
async fn push_setup(
    cdn: &dyn CdnTarget,
    shop_id: i64,
    version: i64,
    setup_bytes: &[u8],
    version_bytes: &[u8],
) -> anyhow::Result<()> {
    cdn.put_setup(shop_id, setup_bytes).await?;
    let expected = u64::try_from(version).context("publish version must be positive")?;
    cdn.verify_setup_readable(shop_id, expected).await?;
    cdn.put_version(shop_id, version_bytes).await
}

fn persisted_compiled_setup(publish: &PublishRow) -> Option<Value> {
    let document = &publish.setup_json;
    (document.get("version").and_then(Value::as_i64) == Some(publish.version)
        && document
            .get("placements")
            .and_then(Value::as_array)
            .is_some()
        && document.get("published_at").is_some()
        && document.get("valid_until").is_some()
        && document.get("server_time").is_some())
    .then(|| document.clone())
}

fn advertised_products(document: &Value) -> Vec<(String, i64)> {
    let mut advertised = Vec::new();
    if let Some(placements) = document.get("placements").and_then(Value::as_array) {
        for placement in placements {
            if let Some(candidates) = placement.get("candidates").and_then(Value::as_array) {
                for candidate in candidates {
                    let Some(line_item_id) = candidate.get("li").and_then(Value::as_i64) else {
                        continue;
                    };
                    if let Some(items) = candidate.get("items").and_then(Value::as_array) {
                        for item in items {
                            if let Some(ext_id) = item.get("product_id").and_then(Value::as_str) {
                                advertised.push((ext_id.to_string(), line_item_id));
                            }
                        }
                    }
                }
            }
        }
    }
    advertised.sort();
    advertised.dedup();
    advertised
}

fn document_server_time(document: &Value, fallback: DateTime<Utc>) -> DateTime<Utc> {
    document
        .get("server_time")
        .cloned()
        .and_then(|value| serde_json::from_value::<DateTime<Utc>>(value).ok())
        .unwrap_or(fallback)
}

async fn publish_is_stale(
    pool: &PgPool,
    cdn: &dyn CdnTarget,
    tenant_id: TenantId,
    publish: &PublishRow,
) -> anyhow::Result<bool> {
    let mut tx = sc_db::begin_tenant_tx(pool, tenant_id).await?;
    let newer_live: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(version) FROM publishes WHERE tenant_id = $1 AND shop_id = $2 \
         AND version > $3 AND state = 'live'",
    )
    .bind(tenant_id.as_i64())
    .bind(publish.shop_id)
    .bind(publish.version)
    .fetch_one(&mut *tx)
    .await
    .context("check for a newer live publish")?;
    tx.commit()
        .await
        .context("commit newer live publish check")?;
    if newer_live.is_some() {
        return Ok(true);
    }

    let version = u64::try_from(publish.version).context("publish version must be positive")?;
    Ok(cdn
        .current_version(publish.shop_id)
        .await?
        .is_some_and(|current| current > version))
}

/// Drives one publish request from `Requested` to its terminal state.
pub async fn compile_and_publish(
    pool: &PgPool,
    cdn: &dyn CdnTarget,
    tenant_id: TenantId,
    publish_id: i64,
) -> anyhow::Result<PublishOutcome> {
    compile_and_publish_with_platforms(pool, cdn, None, tenant_id, publish_id).await
}

/// [`compile_and_publish`] plus the platform-specific publisher (Shoptet `/api/template-include`
/// + Cloudflare purge, Web-Embed 3-gate publish + purge) when one is supplied.
///
/// The platform publish runs inside the same retry loop as the CDN push, so a rejected Shoptet
/// include or kill delete (audit P0-05) fails the attempt before [`PublishEvent::AllTargetsAcked`]
/// can mark the publish `Live`: a shop whose storefront loader was never accepted by Shoptet never
/// shows as live on the dashboard.
pub async fn compile_and_publish_with_platforms(
    pool: &PgPool,
    cdn: &dyn CdnTarget,
    publishers: Option<&PlatformPublishers>,
    tenant_id: TenantId,
    publish_id: i64,
) -> anyhow::Result<PublishOutcome> {
    let Some(initial) = load_publish(pool, tenant_id, publish_id).await? else {
        return Ok(PublishOutcome::Skipped);
    };
    let mut lock_tx = pool.begin().await.context("begin publish shop lock")?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(initial.shop_id)
        .execute(&mut *lock_tx)
        .await
        .context("lock publish shop")?;

    let result = compile_and_publish_locked(pool, cdn, publishers, tenant_id, publish_id).await;
    let unlock = lock_tx
        .rollback()
        .await
        .context("release publish shop lock");
    match (result, unlock) {
        (Ok(outcome), Ok(())) => Ok(outcome),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(unlock_error)) => {
            tracing::warn!(%unlock_error, publish_id, "could not release publish shop lock");
            Err(error)
        }
    }
}

async fn compile_and_publish_locked(
    pool: &PgPool,
    cdn: &dyn CdnTarget,
    publishers: Option<&PlatformPublishers>,
    tenant_id: TenantId,
    publish_id: i64,
) -> anyhow::Result<PublishOutcome> {
    let publish = match load_publish(pool, tenant_id, publish_id).await? {
        Some(row) => row,
        None => return Ok(PublishOutcome::Skipped),
    };
    if publish.state == PublishState::Live || publish.state.is_terminal() {
        return Ok(PublishOutcome::Skipped);
    }
    if publish_is_stale(pool, cdn, tenant_id, &publish).await? {
        return Ok(PublishOutcome::Skipped);
    }

    let mut state = publish.state;
    if state == PublishState::Requested {
        sc_db::repos::publishes::transition_publish_state(
            pool,
            tenant_id,
            publish_id,
            PublishEvent::StartCompile,
            "sc-workers",
        )
        .await
        .context("start publish compile")?;
        state = PublishState::Compiling;
    }
    if state == PublishState::PartiallyLive {
        sc_db::repos::publishes::transition_publish_state(
            pool,
            tenant_id,
            publish_id,
            PublishEvent::RetryPush,
            "sc-workers",
        )
        .await
        .context("resume interrupted publish push")?;
        state = PublishState::Pushing;
    }

    let bundle = match load_bundle(pool, tenant_id, publish.shop_id).await {
        Ok(bundle) => bundle,
        Err(error) if state == PublishState::Compiling => {
            mark_invalid(pool, tenant_id, publish_id, &error.to_string()).await?;
            return Ok(PublishOutcome::Invalid);
        }
        Err(error) => return Err(error.context("load publish bundle")),
    };
    let now = Utc::now();
    let valid_until = now + chrono::Duration::seconds(SETUP_VALIDITY.as_secs() as i64);

    let prepared: anyhow::Result<PreparedPublish> = async {
        let persisted = persisted_compiled_setup(&publish);
        let rollback_snapshot = publish
            .setup_json
            .get("placements")
            .and_then(Value::as_array)
            .is_some();
        let (document, save_compiled) = if let Some(document) = persisted {
            (document, false)
        } else if rollback_snapshot {
            let mut snapshot = publish.setup_json.clone();
            if let Some(object) = snapshot.as_object_mut() {
                object.insert("version".to_string(), json!(publish.version));
                object.insert("published_at".to_string(), json!(now));
                object.insert("valid_until".to_string(), json!(valid_until));
                object.insert("server_time".to_string(), json!(now));
                object.insert("kill".to_string(), json!(bundle.kill_switch));
            }
            (snapshot, true)
        } else {
            let (document, _) =
                compile_setup_with_catalog(&bundle, publish.version, now, &collector_url())?;
            validate_setup(&bundle, &document)?;
            (document, true)
        };

        let advertised = advertised_products(&document);
        sc_db::repos::products::sync_advertised_products(
            pool,
            tenant_id,
            bundle.shop_id,
            &advertised,
        )
        .await?;
        if save_compiled {
            sc_db::repos::publishes::save_compiled_setup(pool, tenant_id, publish_id, &document)
                .await?;
        }

        let platform_target = if publishers.is_some() {
            let setup_doc: SetupDocument = serde_json::from_value(document.clone())
                .context("compiled setup does not fit SetupDocument")?;
            let platform = sc_db::repos::outbox::parse_platform(&bundle.platform)?;
            let shop = sc_core::Shop {
                id: bundle.shop_id,
                tenant_id,
                platform,
                time_zone: bundle.time_zone.clone(),
                currency: bundle.currency.clone(),
            };
            Some((shop, setup_doc))
        } else {
            None
        };
        let setup_bytes = serde_json::to_vec(&document).context("serialize setup for push")?;
        let server_time = document_server_time(&document, now);
        let kill = document
            .get("kill")
            .and_then(Value::as_bool)
            .unwrap_or(bundle.kill_switch);
        let version_payload = version_payload(bundle.shop_id, publish.version, kill, server_time)?;
        let version_bytes =
            serde_json::to_vec(&version_payload).context("serialize version payload")?;
        Ok(PreparedPublish {
            platform_target,
            setup_bytes,
            version_bytes,
        })
    }
    .await;
    let PreparedPublish {
        platform_target,
        setup_bytes,
        version_bytes,
    } = match prepared {
        Ok(prepared) => prepared,
        Err(error) if state == PublishState::Compiling => {
            mark_invalid(pool, tenant_id, publish_id, &error.to_string()).await?;
            return Ok(PublishOutcome::Invalid);
        }
        Err(error) => return Err(error.context("prepare publish push")),
    };

    if state == PublishState::Compiling {
        sc_db::repos::publishes::transition_publish_state(
            pool,
            tenant_id,
            publish_id,
            PublishEvent::Compiled,
            "sc-workers",
        )
        .await
        .context("mark publish compiled")?;
    }

    let mut attempt: u32 = 1;
    loop {
        let push_result = async {
            push_setup(
                cdn,
                bundle.shop_id,
                publish.version,
                &setup_bytes,
                &version_bytes,
            )
            .await?;
            if let (Some(publishers), Some((shop, setup_doc))) = (publishers, &platform_target) {
                publishers
                    .for_platform(shop.platform)
                    .publish(shop, setup_doc)
                    .await
                    .context("platform publish failed")?;
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;

        match push_result {
            Ok(()) => {
                sc_db::repos::publishes::transition_publish_state(
                    pool,
                    tenant_id,
                    publish_id,
                    PublishEvent::AllTargetsAcked,
                    "sc-workers",
                )
                .await
                .context("mark publish live")?;
                supersede_previous_live(pool, tenant_id, bundle.shop_id, publish_id).await?;
                return Ok(PublishOutcome::Live);
            }
            Err(error) if attempt < PUSH_ATTEMPTS => {
                tracing::warn!(
                    publish_id,
                    attempt,
                    %error,
                    "CDN push or platform publish failed; retrying after backoff"
                );
                sc_db::repos::publishes::transition_publish_state(
                    pool,
                    tenant_id,
                    publish_id,
                    PublishEvent::SomeTargetsFailed,
                    "sc-workers",
                )
                .await
                .context("mark publish partially live")?;

                let backoff = std::time::Duration::from_millis(250u64 * u64::from(1u32 << attempt));
                tokio::time::sleep(backoff).await;

                sc_db::repos::publishes::transition_publish_state(
                    pool,
                    tenant_id,
                    publish_id,
                    PublishEvent::RetryPush,
                    "sc-workers",
                )
                .await
                .context("retry publish push")?;
                attempt += 1;
            }
            Err(error) => {
                tracing::error!(publish_id, %error, "CDN push or platform publish exhausted its retries");
                let reason = error.to_string();
                sc_db::repos::publishes::exhaust_publish_retries(
                    pool,
                    tenant_id,
                    publish_id,
                    "sc-workers",
                    Some(&reason),
                )
                .await
                .context("mark publish failed")?;
                return Ok(PublishOutcome::Failed);
            }
        }
    }
}

pub fn collector_url() -> String {
    std::env::var("COLLECTOR_PUBLIC_URL").unwrap_or_else(|_| DEFAULT_COLLECTOR_URL.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn creative(id: i64, state: &str, href: Option<&str>) -> CreativeInput {
        CreativeInput {
            id,
            kind: "banner_image".to_string(),
            content_hash: format!("{id:032x}"),
            href: href.map(str::to_string),
            alt_text: format!("creative {id}"),
            asset_urls: json!({
                "desktop": format!("/media/{id:032}"),
                "mobile": format!("/media/{id:032}"),
            }),
            state: state.to_string(),
        }
    }

    fn candidate(
        line_item_id: i64,
        tier: i16,
        kind: &str,
        state: &str,
        pacing: f32,
        creatives: Vec<CreativeInput>,
    ) -> Candidate {
        Candidate {
            line_item_id,
            campaign_id: 90,
            sponsor_id: if kind == "sponsor" { Some(55) } else { None },
            placement_id: 1,
            tier,
            weight: 1,
            pacing_probability: pacing,
            requires_consent: false,
            frequency_cap: None,
            campaign_kind: kind.to_string(),
            starts_at: None,
            ends_at: None,
            advertiser_name: Some("Brand X".to_string()),
            payer_name: Some("Brand X".to_string()),
            line_item_state: state.to_string(),
            bid_minor: 0,
            relevance_score_bp: crate::gsp::RELEVANCE_SCALE_BP,
            targeting: json!({}),
            creatives,
        }
    }

    fn bundle(candidates: Vec<Candidate>) -> Bundle {
        Bundle {
            tenant_id: 42,
            shop_id: 7,
            shop_external_id: "shp_test".to_string(),
            kill_switch: false,
            platform: "shoptet".to_string(),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
            placements: vec![PlacementInput {
                id: 1,
                format: "hero_carousel".to_string(),
                page_types: json!(["home"]),
                anchor: json!({ "preset": "shoptet.step.home.top" }),
                active: true,
                reserve_price_minor: 0,
                relevance_floor_bp: 0,
            }],
            candidates,
            products: Vec::new(),
        }
    }

    fn published_line_item_ids(document: &Value) -> Vec<i64> {
        document["placements"][0]["candidates"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item["li"].as_i64())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn bundle_with_auction_terms(
        candidates: Vec<Candidate>,
        reserve_price_minor: i64,
        relevance_floor_bp: u32,
    ) -> Bundle {
        let mut value = bundle(candidates);
        if let Some(placement) = value.placements.first_mut() {
            placement.reserve_price_minor = reserve_price_minor;
            placement.relevance_floor_bp = relevance_floor_bp;
        }
        value
    }

    #[test]
    fn the_gsp_auction_drops_ineligible_sponsors_and_stamps_the_winner() {
        let mut winner = candidate(
            11,
            3,
            "sponsor",
            "live",
            1.0,
            vec![creative(11, "approved", None)],
        );
        winner.bid_minor = 500;
        winner.relevance_score_bp = 8_000;
        let mut below_floor = candidate(
            12,
            3,
            "sponsor",
            "live",
            1.0,
            vec![creative(12, "approved", None)],
        );
        below_floor.bid_minor = 900;
        below_floor.relevance_score_bp = 1_000;
        let house = candidate(
            90,
            4,
            "house",
            "live",
            1.0,
            vec![creative(90, "approved", None)],
        );

        let document = compile_setup(
            &bundle_with_auction_terms(vec![winner, below_floor, house], 200, 5_000),
            9,
            Utc::now(),
            "/v1/e",
        )
        .expect("compile");

        let published = published_line_item_ids(&document);
        assert_eq!(
            published,
            vec![11, 90],
            "the below-floor sponsor is excluded and the house candidate stays"
        );
        let candidates = document["placements"][0]["candidates"]
            .as_array()
            .expect("candidates");
        let sponsor = candidates
            .iter()
            .find(|entry| entry["li"] == 11)
            .expect("sponsored candidate");
        assert_eq!(sponsor["gsp_rank"], 1);
        assert_eq!(sponsor["clearing_price_minor"], 200);
        assert_eq!(sponsor["bid_minor"], 500);
        assert_eq!(sponsor["relevance_score_bp"], 8_000);
        assert_eq!(document["placements"][0]["auction_winner_minor"], 200);
        assert_eq!(document["placements"][0]["reserve_price_minor"], 200);
    }

    #[test]
    fn a_placement_without_a_reserve_leaves_the_auction_unchanged() {
        let mut sponsor = candidate(
            11,
            3,
            "sponsor",
            "live",
            1.0,
            vec![creative(11, "approved", None)],
        );
        sponsor.bid_minor = 0;
        sponsor.relevance_score_bp = crate::gsp::RELEVANCE_SCALE_BP;
        let house = candidate(
            90,
            4,
            "house",
            "live",
            1.0,
            vec![creative(90, "approved", None)],
        );

        let document =
            compile_setup(&bundle(vec![sponsor, house]), 4, Utc::now(), "/v1/e").expect("compile");
        assert_eq!(published_line_item_ids(&document), vec![11, 90]);
        assert_eq!(document["placements"][0]["auction_winner_minor"], 0);
    }

    #[test]
    fn published_document_only_contains_publishable_campaigns_and_creatives() {
        let document = compile_setup(
            &bundle(vec![
                candidate(
                    1,
                    4,
                    "house",
                    "live",
                    1.0,
                    vec![creative(10, "approved", Some("/x/"))],
                ),
                candidate(
                    2,
                    2,
                    "house",
                    "paused",
                    1.0,
                    vec![creative(20, "approved", Some("/y/"))],
                ),
                candidate(
                    3,
                    2,
                    "house",
                    "live",
                    1.0,
                    vec![creative(30, "draft", Some("/z/"))],
                ),
                candidate(
                    4,
                    2,
                    "house",
                    "live",
                    1.0,
                    vec![creative(40, "in_use", Some("/w/"))],
                ),
            ]),
            11,
            Utc::now(),
            DEFAULT_COLLECTOR_URL,
        )
        .expect("compile");

        let ids = published_line_item_ids(&document);
        assert!(ids.contains(&1), "live house fallback published");
        assert!(ids.contains(&4), "in-use creative published");
        assert!(!ids.contains(&2), "paused line item excluded");
        assert!(
            !ids.contains(&3),
            "line item without an approved creative excluded"
        );
        assert_eq!(document["schema"], 3);
        assert_eq!(document["version"], 11);
        assert_eq!(document["placements"][0]["id"], 1);
        assert_eq!(document["placements"][0]["fallback"], 1);
        assert_eq!(
            document["placements"][0]["candidates"][0]["creatives"][0]["id"],
            40
        );
        assert_eq!(
            document["placements"][0]["candidates"][0]["creatives"][0]["hash"],
            format!("{:032x}", 40)
        );
        assert_eq!(document["placements"][0]["candidates"][0]["sponsor_id"], 0);
    }

    /// `10a` matrix row: a creative with `desktop`, `tablet`, `mobile` URLs compiles to
    /// `img` with `"d"`, `"t"`, `"m"`; a legacy creative without `tablet` omits `"t"` cleanly.
    #[test]
    fn compiled_img_includes_tablet_only_when_the_creative_has_one() {
        let mut studio = creative(10, "approved", None);
        studio.asset_urls = json!({
            "desktop": "/media/aaaa",
            "tablet": "/media/bbbb",
            "mobile": "/media/cccc",
        });
        let entry = creative_entry(&studio, 1.0, false);
        assert_eq!(entry["img"]["d"], json!("/media/aaaa"));
        assert_eq!(entry["img"]["t"], json!("/media/bbbb"));
        assert_eq!(entry["img"]["m"], json!("/media/cccc"));

        let legacy = creative(11, "approved", None);
        let entry = creative_entry(&legacy, 1.0, false);
        assert!(
            entry["img"].get("t").is_none(),
            "legacy creatives omit \"t\" cleanly"
        );
        assert_eq!(entry["img"]["d"], legacy.asset_urls["desktop"]);
        assert_eq!(entry["img"]["m"], legacy.asset_urls["mobile"]);
    }

    #[test]
    fn a_placement_without_a_house_fallback_is_a_validation_error() {
        let error = compile_setup(
            &bundle(vec![candidate(
                5,
                1,
                "sponsor",
                "live",
                1.0,
                vec![creative(50, "approved", Some("https://brand.example/"))],
            )]),
            1,
            Utc::now(),
            DEFAULT_COLLECTOR_URL,
        )
        .expect_err("sponsor-only placement has no house fallback");
        assert!(error.to_string().contains("House fallback"));
    }

    #[test]
    fn unsafe_creative_links_are_rejected_by_validation() {
        let mut unsafe_bundle = bundle(vec![candidate(
            1,
            4,
            "house",
            "live",
            1.0,
            vec![creative(10, "approved", Some("http://brand.example/"))],
        )]);
        let document = compile_setup(&unsafe_bundle, 1, Utc::now(), DEFAULT_COLLECTOR_URL)
            .expect("compile succeeds; validation is a separate gate");
        assert!(validate_setup(&unsafe_bundle, &document).is_err());

        unsafe_bundle.candidates[0].creatives[0].href = Some("https://brand.example/".to_string());
        assert!(validate_setup(&unsafe_bundle, &document).is_ok());
    }

    #[test]
    fn sponsor_candidates_must_name_the_advertiser_and_payer() {
        let mut sponsor_bundle = bundle(vec![
            candidate(
                1,
                4,
                "house",
                "live",
                1.0,
                vec![creative(10, "approved", Some("/x/"))],
            ),
            candidate(
                2,
                1,
                "sponsor",
                "live",
                1.0,
                vec![creative(20, "approved", Some("https://paid.example/"))],
            ),
        ]);
        let document =
            compile_setup(&sponsor_bundle, 1, Utc::now(), DEFAULT_COLLECTOR_URL).expect("compile");
        assert!(validate_setup(&sponsor_bundle, &document).is_ok());

        sponsor_bundle.candidates[1].payer_name = Some("   ".to_string());
        assert!(validate_setup(&sponsor_bundle, &document).is_err());
    }

    #[test]
    fn persisted_setup_resume_preserves_its_timestamp_and_catalog_entries() {
        let now = Utc::now();
        let document = json!({
            "schema": SETUP_SCHEMA,
            "shop_id": 7,
            "version": 3,
            "published_at": now,
            "valid_until": now + chrono::Duration::hours(1),
            "server_time": now,
            "kill": false,
            "placements": [{
                "candidates": [
                    {"li": 11, "items": [{"product_id": "sku-B"}, {"product_id": "sku-A"}]},
                    {"li": 12, "items": [{"product_id": "sku-A"}]}
                ]
            }]
        });
        let publish = PublishRow {
            shop_id: 7,
            version: 3,
            state: PublishState::Pushing,
            setup_json: document.clone(),
        };
        assert_eq!(persisted_compiled_setup(&publish), Some(document.clone()));
        assert_eq!(document_server_time(&document, Utc::now()), now);
        assert_eq!(
            advertised_products(&document),
            vec![
                ("sku-A".to_string(), 11),
                ("sku-A".to_string(), 12),
                ("sku-B".to_string(), 11),
            ]
        );

        let stale = PublishRow {
            shop_id: 7,
            version: 4,
            state: PublishState::Compiling,
            setup_json: document,
        };
        assert!(persisted_compiled_setup(&stale).is_none());
    }

    #[derive(Default)]
    struct RecordingCdn {
        calls: Mutex<Vec<String>>,
        setup: Mutex<Option<Vec<u8>>>,
        fail_verify: bool,
    }

    #[async_trait]
    impl CdnTarget for RecordingCdn {
        async fn put_setup(&self, _shop_id: i64, bytes: &[u8]) -> anyhow::Result<()> {
            self.calls
                .lock()
                .expect("lock")
                .push("put_setup".to_string());
            *self.setup.lock().expect("lock") = Some(bytes.to_vec());
            Ok(())
        }

        async fn verify_setup_readable(
            &self,
            _shop_id: i64,
            _expected_version: u64,
        ) -> anyhow::Result<()> {
            self.calls
                .lock()
                .expect("lock")
                .push("verify_setup_readable".to_string());
            if self.fail_verify {
                anyhow::bail!("setup not readable yet");
            }
            Ok(())
        }

        async fn put_version(&self, _shop_id: i64, bytes: &[u8]) -> anyhow::Result<()> {
            self.calls
                .lock()
                .expect("lock")
                .push("put_version".to_string());
            let payload: VersionCheckPayload = serde_json::from_slice(bytes)?;
            assert!(payload.version >= 1);
            Ok(())
        }
    }

    #[tokio::test]
    async fn setup_is_verified_readable_before_the_version_file_is_written() {
        let cdn = RecordingCdn::default();
        let payload = version_payload(7, 3, false, Utc::now()).expect("payload");
        push_setup(
            &cdn,
            7,
            3,
            br#"{"schema":3,"version":3}"#,
            &serde_json::to_vec(&payload).expect("bytes"),
        )
        .await
        .expect("push");

        assert_eq!(
            cdn.calls.lock().expect("lock").as_slice(),
            [
                "put_setup".to_string(),
                "verify_setup_readable".to_string(),
                "put_version".to_string()
            ]
        );
        assert_eq!(
            cdn.setup.lock().expect("lock").as_deref(),
            Some(br#"{"schema":3,"version":3}"#.as_slice())
        );
    }

    #[tokio::test]
    async fn the_version_file_is_never_written_when_verification_fails() {
        let cdn = RecordingCdn {
            fail_verify: true,
            ..RecordingCdn::default()
        };
        let payload = version_payload(7, 3, false, Utc::now()).expect("payload");
        let error = push_setup(
            &cdn,
            7,
            3,
            br#"{"schema":3,"version":3}"#,
            &serde_json::to_vec(&payload).expect("bytes"),
        )
        .await
        .expect_err("verification fails");
        assert!(error.to_string().contains("not readable"));
        assert_eq!(
            cdn.calls.lock().expect("lock").as_slice(),
            ["put_setup".to_string(), "verify_setup_readable".to_string()]
        );
    }

    #[tokio::test]
    async fn local_target_writes_atomically_and_leaves_no_temporary_files() {
        let root = std::env::temp_dir().join(format!("sc-cdn-{}", uuid::Uuid::new_v4()));
        let cdn = LocalFileCdnTarget::new(&root);
        let document = json!({ "schema": 3, "version": 5, "kill": false });

        cdn.put_setup(9, &serde_json::to_vec(&document).expect("bytes"))
            .await
            .expect("put setup");
        cdn.verify_setup_readable(9, 5).await.expect("readable");

        let payload = version_payload(9, 5, false, Utc::now()).expect("payload");
        cdn.put_version(9, &serde_json::to_vec(&payload).expect("bytes"))
            .await
            .expect("put version");

        let parsed: VersionCheckPayload =
            serde_json::from_slice(&std::fs::read(cdn.version_path(9)).expect("version file"))
                .expect("version payload parses");
        assert_eq!(parsed.version, 5);
        assert_eq!(parsed.shop_id, 9);

        let leftovers = std::fs::read_dir(root.join("s"))
            .expect("list dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0, "atomic writes leave no .tmp files");

        assert!(cdn.verify_setup_readable(9, 4).await.is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn version_payload_parses_into_the_sdk_contract() {
        let now = Utc::now();
        let payload = version_payload(3, 12, true, now).expect("payload");
        let json = serde_json::to_string(&payload).expect("serialize");
        let parsed: VersionCheckPayload = serde_json::from_str(&json).expect("parse");
        assert_eq!(parsed, payload);
        assert!(parsed.kill);
    }

    #[test]
    fn oversized_documents_are_rejected() {
        let mut big = bundle(vec![candidate(
            1,
            4,
            "house",
            "live",
            1.0,
            vec![creative(10, "approved", Some("/x/"))],
        )]);
        big.candidates[0].creatives = (0..4_000)
            .map(|index| CreativeInput {
                id: index,
                kind: "banner_image".to_string(),
                content_hash: format!("{index:032x}"),
                href: Some("/x/".to_string()),
                alt_text: "a".repeat(80),
                asset_urls: json!({
                    "desktop": format!("/media/{index:032}"),
                    "mobile": format!("/media/{index:032}"),
                }),
                state: "approved".to_string(),
            })
            .collect();

        let error = compile_setup(&big, 1, Utc::now(), DEFAULT_COLLECTOR_URL)
            .expect_err("document is over budget");
        assert!(error.to_string().contains("budget"));
    }

    fn catalog_row(ext_id: &str, in_stock: bool) -> ProductRow {
        ProductRow {
            tenant_id: 42,
            shop_id: 7,
            ext_id: ext_id.to_string(),
            lang: "cs".to_string(),
            title: format!("Product {ext_id}"),
            url: format!("https://shop.example.cz/p/{ext_id}"),
            image_url: Some(format!("https://cdn.shop.example.cz/{ext_id}.jpg")),
            price_minor: 129_900,
            was_price_minor: Some(149_900),
            currency: "CZK".to_string(),
            in_stock,
        }
    }

    fn product_creative(id: i64, count: u64) -> CreativeInput {
        CreativeInput {
            id,
            kind: "product_list".to_string(),
            content_hash: format!("{id:032x}"),
            href: None,
            alt_text: format!("slot {id}"),
            asset_urls: json!({ "count": count }),
            state: "approved".to_string(),
        }
    }

    fn pinned_product_creative(id: i64, product_ids: &[&str]) -> CreativeInput {
        CreativeInput {
            id,
            kind: "product_list".to_string(),
            content_hash: format!("{id:032x}"),
            href: None,
            alt_text: format!("slot {id}"),
            asset_urls: json!({ "product_ids": product_ids }),
            state: "approved".to_string(),
        }
    }

    fn compiled_product_ids(document: &Value, index: usize) -> Vec<String> {
        document["placements"][0]["candidates"][index]["items"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item["product_id"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn pinned_product_lists_never_borrow_each_others_skus() {
        let mut product_bundle = bundle(vec![
            candidate(
                1,
                4,
                "house",
                "live",
                1.0,
                vec![creative(10, "approved", Some("/x/"))],
            ),
            candidate(
                2,
                1,
                "sponsor",
                "live",
                1.0,
                vec![pinned_product_creative(20, &["sku-B", "sku-A"])],
            ),
            candidate(
                3,
                2,
                "sponsor",
                "live",
                1.0,
                vec![pinned_product_creative(21, &["sku-C", "sku-D"])],
            ),
        ]);
        product_bundle.products = vec![
            catalog_row("sku-A", true),
            catalog_row("sku-B", true),
            catalog_row("sku-C", false),
            catalog_row("sku-D", true),
            catalog_row("sku-E", true),
        ];

        let (document, advertised) =
            compile_setup_with_catalog(&product_bundle, 1, Utc::now(), DEFAULT_COLLECTOR_URL)
                .expect("compile");

        assert_eq!(
            compiled_product_ids(&document, 0),
            vec!["sku-B".to_string(), "sku-A".to_string()],
            "a pinned product_list keeps the merchant's order and borrows nothing from the pool"
        );
        assert_eq!(
            compiled_product_ids(&document, 1),
            vec!["sku-D".to_string()],
            "only the out-of-stock pinned SKU is dropped, not topped up from sku-E"
        );
        assert_eq!(
            advertised,
            vec![
                ("sku-A".to_string(), 2),
                ("sku-B".to_string(), 2),
                ("sku-D".to_string(), 3),
            ]
        );
    }

    #[test]
    fn sold_out_skus_never_reach_the_compiled_document() {
        let mut product_bundle = bundle(vec![
            candidate(
                1,
                4,
                "house",
                "live",
                1.0,
                vec![creative(10, "approved", Some("/x/"))],
            ),
            candidate(2, 1, "sponsor", "live", 1.0, vec![product_creative(20, 2)]),
        ]);
        product_bundle.products = vec![
            catalog_row("sku-A", false),
            catalog_row("sku-B", true),
            catalog_row("sku-C", true),
        ];

        let (document, advertised) =
            compile_setup_with_catalog(&product_bundle, 1, Utc::now(), DEFAULT_COLLECTOR_URL)
                .expect("compile");
        let items = document["placements"][0]["candidates"][0]["items"]
            .as_array()
            .expect("items array");
        let ids: Vec<&str> = items
            .iter()
            .filter_map(|item| item["product_id"].as_str())
            .collect();
        assert_eq!(ids, vec!["sku-B", "sku-C"]);
        assert_eq!(
            document["placements"][0]["candidates"][0]["primary_count"],
            2
        );
        assert_eq!(
            items[0]["price_formatted"], "1299,00 CZK",
            "money stays integer minor units formatted without floats"
        );
        assert_eq!(items[0]["was_price_compliant"], true);
        assert_eq!(items[0]["was_price_formatted"], "1499,00 CZK");
        assert_eq!(
            advertised,
            vec![("sku-B".to_string(), 2), ("sku-C".to_string(), 2),]
        );
        assert!(
            document["placements"][0]["candidates"][1]
                .get("items")
                .is_none(),
            "a banner candidate carries no product payload"
        );
    }

    #[test]
    fn product_slots_pack_n_plus_two_backups() {
        let mut product_bundle = bundle(vec![
            candidate(
                1,
                4,
                "house",
                "live",
                1.0,
                vec![creative(10, "approved", Some("/x/"))],
            ),
            candidate(2, 1, "sponsor", "live", 1.0, vec![product_creative(20, 2)]),
        ]);
        product_bundle.products = (0..5)
            .map(|index| catalog_row(&format!("sku-{index}"), true))
            .collect();

        let (document, advertised) =
            compile_setup_with_catalog(&product_bundle, 1, Utc::now(), DEFAULT_COLLECTOR_URL)
                .expect("compile");
        let candidate = &document["placements"][0]["candidates"][0];
        assert_eq!(candidate["primary_count"], 2);
        assert_eq!(
            candidate["items"].as_array().map(Vec::len),
            Some(4),
            "n + PLACEMENT_BACKUP_PRODUCTS items"
        );
        assert_eq!(advertised.len(), 4);
    }

    #[test]
    fn a_product_slot_with_no_stock_falls_back_to_the_house_creative() {
        let mut product_bundle = bundle(vec![
            candidate(
                1,
                4,
                "house",
                "live",
                1.0,
                vec![creative(10, "approved", Some("/x/"))],
            ),
            candidate(2, 1, "sponsor", "live", 1.0, vec![product_creative(20, 3)]),
        ]);
        product_bundle.products = vec![catalog_row("sku-A", false)];

        let (document, advertised) =
            compile_setup_with_catalog(&product_bundle, 1, Utc::now(), DEFAULT_COLLECTOR_URL)
                .expect("compile");
        assert_eq!(published_line_item_ids(&document), vec![1]);
        assert_eq!(document["placements"][0]["fallback"], 1);
        assert!(advertised.is_empty());
    }

    #[test]
    fn a_sold_out_sponsor_without_house_fallback_is_invalid() {
        let mut product_bundle = bundle(vec![candidate(
            2,
            1,
            "sponsor",
            "live",
            1.0,
            vec![product_creative(20, 3)],
        )]);
        product_bundle.products = vec![catalog_row("sku-A", false)];
        let error = compile_setup(&product_bundle, 1, Utc::now(), DEFAULT_COLLECTOR_URL)
            .expect_err("no house fallback remains");
        assert!(error.to_string().contains("House fallback"));
    }

    #[test]
    fn cdn_paths_are_stable() {
        let cdn = LocalFileCdnTarget::new("/tmp/cdn");
        assert!(cdn.setup_path(5).ends_with(Path::new("s/5.json")));
        assert!(cdn.version_path(5).ends_with(Path::new("v/5.json")));
    }

    #[test]
    fn targeting_and_creative_copy_are_compiled_into_the_document() {
        let mut creative = creative(10, "approved", Some("/x/"));
        creative.asset_urls = json!({
            "desktop": format!("/media/{:032}", 10),
            "mobile": format!("/media/{:032}", 10),
            "headline": "Summer Sale",
            "cta": "Shop now",
        });
        let mut cand = candidate(1, 4, "house", "live", 1.0, vec![creative]);
        cand.targeting = json!({ "page_type": "category" });

        let document = compile_setup(&bundle(vec![cand]), 1, Utc::now(), DEFAULT_COLLECTOR_URL)
            .expect("compile");

        let compiled = &document["placements"][0]["candidates"][0];
        assert_eq!(compiled["targeting"], json!({ "page_type": "category" }));
        let entry = &compiled["creatives"][0];
        assert_eq!(entry["headline"], "Summer Sale");
        assert_eq!(entry["cta"], "Shop now");
        assert_eq!(
            entry["title"], "Summer Sale",
            "title falls back to the headline so format JS renders the real copy"
        );
    }

    #[test]
    fn creative_title_falls_back_to_alt_text_when_no_headline() {
        let creative = creative(10, "approved", Some("/x/"));
        let cand = candidate(1, 4, "house", "live", 1.0, vec![creative]);
        let document = compile_setup(&bundle(vec![cand]), 1, Utc::now(), DEFAULT_COLLECTOR_URL)
            .expect("compile");
        let entry = &document["placements"][0]["candidates"][0]["creatives"][0];
        assert_eq!(entry["headline"], "");
        assert_eq!(entry["cta"], "");
        assert_eq!(
            entry["title"], "creative 10",
            "title falls back to alt_text"
        );
    }

    #[test]
    fn aspect_ratios_are_format_accurate() {
        assert_eq!(
            aspect_for_format("hero_carousel"),
            json!({ "d": "21:9", "t": "16:9", "m": "4:5" })
        );
        assert_eq!(
            aspect_for_format("strip"),
            json!({ "d": "8:1", "t": "6:1", "m": "4:1" })
        );
        assert_eq!(
            aspect_for_format("skyscraper"),
            json!({ "d": "1:2", "t": "1:2", "m": "1:2" })
        );
        assert_eq!(
            aspect_for_format("corner_card"),
            json!({ "d": "1:1", "t": "1:1", "m": "1:1" })
        );
        assert_eq!(
            aspect_for_format("native_tile"),
            json!({ "d": "1:1", "t": "1:1", "m": "1:1" })
        );
        assert_eq!(
            aspect_for_format("unknown_format"),
            json!({ "d": "16:9", "t": "16:9", "m": "1:1" })
        );

        // The compiled document carries the format-accurate aspect, not a hardcoded one.
        let mut strip_bundle = bundle(vec![candidate(
            1,
            4,
            "house",
            "live",
            1.0,
            vec![creative(10, "approved", Some("/x/"))],
        )]);
        strip_bundle.placements[0].format = "strip".to_string();
        let document =
            compile_setup(&strip_bundle, 1, Utc::now(), DEFAULT_COLLECTOR_URL).expect("compile");
        assert_eq!(
            document["placements"][0]["aspect"],
            json!({ "d": "8:1", "t": "6:1", "m": "4:1" })
        );

        let mut sky_bundle = bundle(vec![candidate(
            1,
            4,
            "house",
            "live",
            1.0,
            vec![creative(10, "approved", Some("/x/"))],
        )]);
        sky_bundle.placements[0].format = "skyscraper".to_string();
        let document =
            compile_setup(&sky_bundle, 1, Utc::now(), DEFAULT_COLLECTOR_URL).expect("compile");
        assert_eq!(
            document["placements"][0]["aspect"],
            json!({ "d": "1:2", "t": "1:2", "m": "1:2" })
        );
    }

    #[tokio::test]
    async fn cdn_version_non_regression_refuses_older_versions() {
        let root = std::env::temp_dir().join(format!("sc-cdn-nonreg-{}", uuid::Uuid::new_v4()));
        let cdn = LocalFileCdnTarget::new(&root);

        let v5 = json!({ "schema": 3, "version": 5, "kill": false });
        cdn.put_setup(9, &serde_json::to_vec(&v5).expect("bytes"))
            .await
            .expect("put v5");
        let payload_v5 = version_payload(9, 5, false, Utc::now()).expect("payload");
        cdn.put_version(9, &serde_json::to_vec(&payload_v5).expect("bytes"))
            .await
            .expect("put v5 version");

        // Attempting v4 must be refused and v5 must remain on disk.
        let v4 = json!({ "schema": 3, "version": 4, "kill": false });
        let result = cdn
            .put_setup(9, &serde_json::to_vec(&v4).expect("bytes"))
            .await;
        assert!(result.is_err(), "v4 must be rejected over v5");
        assert!(
            result
                .expect_err("v4 rejected")
                .to_string()
                .contains("refusing"),
            "the error explains the non-regression refusal"
        );

        let on_disk: Value =
            serde_json::from_slice(&std::fs::read(cdn.setup_path(9)).expect("read setup"))
                .expect("parse setup");
        assert_eq!(on_disk["version"], 5, "v5 remains on disk");

        let payload_v4 = version_payload(9, 4, false, Utc::now()).expect("payload");
        assert!(cdn
            .put_version(9, &serde_json::to_vec(&payload_v4).expect("bytes"))
            .await
            .is_err());
        let on_disk_version: VersionCheckPayload =
            serde_json::from_slice(&std::fs::read(cdn.version_path(9)).expect("read version"))
                .expect("parse version");
        assert_eq!(on_disk_version.version, 5);

        // Republishing the same version stays allowed (idempotent retries).
        assert!(cdn
            .put_setup(9, &serde_json::to_vec(&v5).expect("bytes"))
            .await
            .is_ok());
        assert!(cdn
            .put_version(9, &serde_json::to_vec(&payload_v5).expect("bytes"))
            .await
            .is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Records every object-store call so the publish order can be asserted, and answers the
    /// setup read-back from a scripted body (or nothing, for a missing object).
    #[derive(Default)]
    struct MockStore {
        calls: Mutex<Vec<String>>,
        setup_object: Mutex<Option<Vec<u8>>>,
    }

    impl MockStore {
        fn with_setup(document: Value) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                setup_object: Mutex::new(Some(serde_json::to_vec(&document).expect("setup bytes"))),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().expect("lock").clone()
        }
    }

    #[async_trait]
    impl sc_storage::ObjectStore for MockStore {
        async fn put_object(
            &self,
            key: &str,
            bytes: Bytes,
            content_type: &str,
            cache_control: &str,
        ) -> anyhow::Result<()> {
            self.calls.lock().expect("lock").push(format!(
                "put {key} {content_type} {cache_control} {}",
                bytes.len()
            ));
            Ok(())
        }

        async fn get_object(&self, key: &str) -> anyhow::Result<Option<Bytes>> {
            self.calls.lock().expect("lock").push(format!("get {key}"));
            Ok(self
                .setup_object
                .lock()
                .expect("lock")
                .clone()
                .map(Bytes::from))
        }

        async fn head_object(&self, key: &str) -> anyhow::Result<bool> {
            self.calls.lock().expect("lock").push(format!("head {key}"));
            Ok(false)
        }

        fn public_url(&self, key: &str) -> String {
            format!("https://cdn.merchant.example.eu/{key}")
        }
    }

    /// The `09p` ordering row: a setup that does not read back with the expected version must fail
    /// verification and never advance `/v/{shop}.json` (and therefore never purge).
    #[tokio::test]
    async fn a_setup_that_does_not_read_back_never_advances_the_version() {
        let stale = json!({ "schema": SETUP_SCHEMA, "version": 6, "kill": false });
        let store = Arc::new(MockStore::with_setup(stale));
        let target = R2CdnTarget::new(store.clone(), CloudflarePurger::disabled());

        let setup =
            json!({ "schema": SETUP_SCHEMA, "version": 7, "kill": false, "placements": [] });
        let payload = version_payload(7, 7, false, Utc::now()).expect("payload");
        let error = push_setup(
            &target,
            7,
            7,
            &serde_json::to_vec(&setup).expect("bytes"),
            &serde_json::to_vec(&payload).expect("bytes"),
        )
        .await
        .expect_err("verification must fail");

        assert!(error.to_string().contains("does not match expected 7"));
        let calls = store.calls();
        assert!(
            calls.iter().any(|call| call.starts_with("put s/7.json")),
            "the setup object is written first: {calls:?}"
        );
        assert!(
            calls.iter().any(|call| call == "get s/7.json"),
            "the setup is read back before the version advances: {calls:?}"
        );
        assert!(
            !calls.iter().any(|call| call.starts_with("put v/7.json")),
            "the version object must not be written: {calls:?}"
        );
    }

    #[tokio::test]
    async fn the_r2_target_writes_the_documented_cache_controls_and_purges_after_the_version() {
        let store = Arc::new(MockStore::with_setup(
            json!({ "schema": SETUP_SCHEMA, "version": 7, "kill": false }),
        ));
        let (port, recorded) = scripted_purge_server();
        let purger = CloudflarePurger::for_loopback(
            "zone-9",
            "cloudflare-api-token-do-not-leak",
            "https://cdn.merchant.example.eu",
            format!("http://127.0.0.1:{port}"),
        )
        .expect("loopback purger");
        let target = R2CdnTarget::new(store.clone(), purger);

        let setup =
            json!({ "schema": SETUP_SCHEMA, "version": 7, "kill": false, "placements": [] });
        let payload = version_payload(7, 7, false, Utc::now()).expect("payload");
        push_setup(
            &target,
            7,
            7,
            &serde_json::to_vec(&setup).expect("bytes"),
            &serde_json::to_vec(&payload).expect("bytes"),
        )
        .await
        .expect("push");

        let calls = store.calls();
        let setup_put = calls
            .iter()
            .find(|call| call.starts_with("put s/7.json"))
            .unwrap_or_else(|| panic!("the setup object is written: {calls:?}"));
        assert!(
            setup_put.contains("application/json; charset=utf-8"),
            "{calls:?}"
        );
        assert!(
            setup_put.contains("public, max-age=300, s-maxage=3600, stale-while-revalidate=86400"),
            "{calls:?}"
        );
        let version_put = calls
            .iter()
            .find(|call| call.starts_with("put v/7.json"))
            .unwrap_or_else(|| panic!("the version object is written: {calls:?}"));
        assert!(
            version_put.contains("application/json; charset=utf-8"),
            "{calls:?}"
        );
        assert!(
            version_put.contains("public, max-age=30, s-maxage=60"),
            "{calls:?}"
        );

        let requests = recorded.join().expect("purge requests");
        assert_eq!(requests.len(), 1);
        let body = requests[0]
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.to_string())
            .expect("purge body");
        assert!(
            body.contains("https://cdn.merchant.example.eu/s/7.json"),
            "{body}"
        );
        assert!(
            body.contains("https://cdn.merchant.example.eu/v/7.json"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn the_r2_target_refuses_to_publish_an_older_setup_over_a_newer_one() {
        let store = Arc::new(MockStore::with_setup(
            json!({ "schema": SETUP_SCHEMA, "version": 5, "kill": false }),
        ));
        let target = R2CdnTarget::new(store.clone(), CloudflarePurger::disabled());
        let older = json!({ "schema": SETUP_SCHEMA, "version": 4, "kill": false });
        let error = target
            .put_setup(7, &serde_json::to_vec(&older).expect("bytes"))
            .await
            .expect_err("v4 must be refused over v5");
        assert!(error.to_string().contains("refusing"));
        assert!(!store
            .calls()
            .iter()
            .any(|call| call.starts_with("put s/7.json")));
    }

    /// The `09p` cross-origin row: the absolute R2 URL `sc-api` stores for a banner must survive
    /// `validate_setup`, so a Shoptet storefront loads it from the CDN rather than its own host.
    #[tokio::test]
    async fn an_absolute_r2_cdn_banner_url_passes_validate_setup() {
        let url = "https://cdn.merchant.example.eu/m/0123456789abcdef0123456789abcdef.png";
        let mut banner = creative(1, "approved", None);
        banner.asset_urls = json!({ "desktop": url, "mobile": url, "content_type": "image/png" });
        let bundle = bundle(vec![candidate(10, 1, "house", "live", 1.0, vec![banner])]);

        let document =
            compile_setup(&bundle, 1, Utc::now(), DEFAULT_COLLECTOR_URL).expect("compile");
        validate_setup(&bundle, &document).expect("absolute CDN asset URL is valid");
        assert!(serde_json::to_string(&document)
            .expect("serialize")
            .contains(url));
    }

    async fn interruption_pool() -> anyhow::Result<PgPool> {
        let url = std::env::var("DATABASE_URL")?;
        let pool = sc_db::connect(&url, 8).await?;
        sc_db::run_migrations(&pool).await?;
        Ok(pool)
    }

    async fn interruption_shop(pool: &PgPool, label: &str) -> anyhow::Result<(TenantId, i64)> {
        let suffix = uuid::Uuid::new_v4();
        let tenant_id: i64 =
            sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $2) RETURNING id")
                .bind(label)
                .bind(format!("{label}-{suffix}"))
                .fetch_one(pool)
                .await?;
        let tenant_id = TenantId(tenant_id);
        let mut tx = sc_db::begin_tenant_tx(pool, tenant_id).await?;
        let shop_id: i64 = sqlx::query_scalar(
            "INSERT INTO shops (tenant_id, platform, external_id) VALUES ($1, 'shoptet', $2) \
             RETURNING id",
        )
        .bind(tenant_id.as_i64())
        .bind(format!("shop-{suffix}"))
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok((tenant_id, shop_id))
    }

    async fn interruption_request(
        pool: &PgPool,
        tenant_id: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<(i64, i64)> {
        sc_db::repos::publishes::request_publish(
            pool,
            tenant_id,
            shop_id,
            &json!({ "schema": SETUP_SCHEMA, "reason": "interruption-test" }),
            "test",
        )
        .await
    }

    async fn prepare_interrupted_push(
        pool: &PgPool,
        tenant_id: TenantId,
        publish_id: i64,
        shop_id: i64,
        version: i64,
        partially_live: bool,
    ) -> anyhow::Result<Value> {
        sc_db::repos::publishes::transition_publish_state(
            pool,
            tenant_id,
            publish_id,
            PublishEvent::StartCompile,
            "test",
        )
        .await?;
        let bundle = load_bundle(pool, tenant_id, shop_id).await?;
        let document = compile_setup(&bundle, version, Utc::now(), DEFAULT_COLLECTOR_URL)?;
        validate_setup(&bundle, &document)?;
        sc_db::repos::publishes::save_compiled_setup(pool, tenant_id, publish_id, &document)
            .await?;
        sc_db::repos::publishes::transition_publish_state(
            pool,
            tenant_id,
            publish_id,
            PublishEvent::Compiled,
            "test",
        )
        .await?;
        if partially_live {
            sc_db::repos::publishes::transition_publish_state(
                pool,
                tenant_id,
                publish_id,
                PublishEvent::SomeTargetsFailed,
                "test",
            )
            .await?;
        }
        Ok(document)
    }

    fn interruption_version_bytes(shop_id: i64, version: i64, document: &Value) -> Vec<u8> {
        let payload = version_payload(
            shop_id,
            version,
            document
                .get("kill")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            document_server_time(document, Utc::now()),
        )
        .expect("version payload");
        serde_json::to_vec(&payload).expect("version bytes")
    }

    #[tokio::test]
    #[ignore = "requires live Postgres with DATABASE_URL set"]
    async fn interrupted_publish_phases_resume_idempotently() -> anyhow::Result<()> {
        let pool = interruption_pool().await?;
        let (tenant_id, shop_id) = interruption_shop(&pool, "publish-resume").await?;
        let root = std::env::temp_dir().join(format!("sc-resume-{}", uuid::Uuid::new_v4()));
        let cdn = LocalFileCdnTarget::new(&root);

        let (compiling_id, _) = interruption_request(&pool, tenant_id, shop_id).await?;
        sc_db::repos::publishes::transition_publish_state(
            &pool,
            tenant_id,
            compiling_id,
            PublishEvent::StartCompile,
            "test",
        )
        .await?;
        assert_eq!(
            compile_and_publish(&pool, &cdn, tenant_id, compiling_id).await?,
            PublishOutcome::Live
        );

        let (pushing_id, pushing_version) = interruption_request(&pool, tenant_id, shop_id).await?;
        let pushing_document = prepare_interrupted_push(
            &pool,
            tenant_id,
            pushing_id,
            shop_id,
            pushing_version,
            false,
        )
        .await?;
        cdn.put_setup(
            shop_id,
            &serde_json::to_vec(&pushing_document).expect("setup bytes"),
        )
        .await?;
        assert_eq!(
            compile_and_publish(&pool, &cdn, tenant_id, pushing_id).await?,
            PublishOutcome::Live
        );
        let on_disk: Value = serde_json::from_slice(
            &std::fs::read(cdn.setup_path(shop_id)).expect("read resumed setup"),
        )?;
        assert_eq!(on_disk, pushing_document);
        let on_disk_version: VersionCheckPayload = serde_json::from_slice(
            &std::fs::read(cdn.version_path(shop_id)).expect("read resumed version"),
        )?;
        assert_eq!(
            on_disk_version.server_time,
            document_server_time(&pushing_document, Utc::now())
        );

        let (partial_id, partial_version) = interruption_request(&pool, tenant_id, shop_id).await?;
        let partial_document =
            prepare_interrupted_push(&pool, tenant_id, partial_id, shop_id, partial_version, true)
                .await?;
        push_setup(
            &cdn,
            shop_id,
            partial_version,
            &serde_json::to_vec(&partial_document).expect("setup bytes"),
            &interruption_version_bytes(shop_id, partial_version, &partial_document),
        )
        .await?;
        assert_eq!(
            compile_and_publish(&pool, &cdn, tenant_id, partial_id).await?,
            PublishOutcome::Live
        );

        let setup_before = std::fs::read(cdn.setup_path(shop_id))?;
        let version_before = std::fs::read(cdn.version_path(shop_id))?;
        assert_eq!(
            compile_and_publish(&pool, &cdn, tenant_id, partial_id).await?,
            PublishOutcome::Skipped
        );
        assert_eq!(std::fs::read(cdn.setup_path(shop_id))?, setup_before);
        assert_eq!(std::fs::read(cdn.version_path(shop_id))?, version_before);

        let mut tx = sc_db::begin_tenant_tx(&pool, tenant_id).await?;
        sqlx::query("UPDATE publishes SET state = 'pushing' WHERE tenant_id = $1 AND id = $2")
            .bind(tenant_id.as_i64())
            .bind(pushing_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        assert_eq!(
            compile_and_publish(&pool, &cdn, tenant_id, pushing_id).await?,
            PublishOutcome::Skipped
        );
        assert_eq!(std::fs::read(cdn.setup_path(shop_id))?, setup_before);
        assert_eq!(std::fs::read(cdn.version_path(shop_id))?, version_before);

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    struct SecondWriteGate {
        local: LocalFileCdnTarget,
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
        blocked: std::sync::atomic::AtomicBool,
    }

    impl SecondWriteGate {
        fn new(root: PathBuf) -> Self {
            Self {
                local: LocalFileCdnTarget::new(root),
                started: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                blocked: std::sync::atomic::AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl CdnTarget for SecondWriteGate {
        async fn put_setup(&self, shop_id: i64, bytes: &[u8]) -> anyhow::Result<()> {
            if version_from_json(bytes)? == 2
                && !self.blocked.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                self.started.notify_one();
                self.release.notified().await;
            }
            self.local.put_setup(shop_id, bytes).await
        }

        async fn verify_setup_readable(
            &self,
            shop_id: i64,
            expected_version: u64,
        ) -> anyhow::Result<()> {
            self.local
                .verify_setup_readable(shop_id, expected_version)
                .await
        }

        async fn put_version(&self, shop_id: i64, bytes: &[u8]) -> anyhow::Result<()> {
            self.local.put_version(shop_id, bytes).await
        }

        async fn current_version(&self, shop_id: i64) -> anyhow::Result<Option<u64>> {
            self.local.current_version(shop_id).await
        }
    }

    #[tokio::test]
    #[ignore = "requires live Postgres with DATABASE_URL set"]
    async fn per_shop_lock_prevents_an_older_waiting_publish_from_regressing_the_cdn(
    ) -> anyhow::Result<()> {
        let pool = interruption_pool().await?;
        let (tenant_id, shop_id) = interruption_shop(&pool, "publish-lock").await?;
        let (older_id, older_version) = interruption_request(&pool, tenant_id, shop_id).await?;
        let (newer_id, newer_version) = interruption_request(&pool, tenant_id, shop_id).await?;
        assert_eq!((older_version, newer_version), (1, 2));
        let root = std::env::temp_dir().join(format!("sc-lock-{}", uuid::Uuid::new_v4()));
        let cdn = Arc::new(SecondWriteGate::new(root.clone()));

        let newer_pool = pool.clone();
        let newer_cdn = cdn.clone();
        let newer = tokio::spawn(async move {
            compile_and_publish(&newer_pool, newer_cdn.as_ref(), tenant_id, newer_id).await
        });
        cdn.started.notified().await;

        let older_pool = pool.clone();
        let older_cdn = cdn.clone();
        let older = tokio::spawn(async move {
            compile_and_publish(&older_pool, older_cdn.as_ref(), tenant_id, older_id).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        cdn.release.notify_one();

        let (older_result, newer_result) =
            tokio::time::timeout(std::time::Duration::from_secs(15), async move {
                tokio::join!(older, newer)
            })
            .await
            .context("concurrent publishes deadlocked")?;
        let older_outcome = older_result.context("join older publish")??;
        let newer_outcome = newer_result.context("join newer publish")??;
        assert_eq!(newer_outcome, PublishOutcome::Live);
        assert_eq!(older_outcome, PublishOutcome::Skipped);

        let local = LocalFileCdnTarget::new(&root);
        let setup: Value = serde_json::from_slice(&std::fs::read(local.setup_path(shop_id))?)?;
        let version: VersionCheckPayload =
            serde_json::from_slice(&std::fs::read(local.version_path(shop_id))?)?;
        assert_eq!(setup["version"], 2);
        assert_eq!(version.version, 2);
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    /// A loopback Cloudflare purge endpoint that records each request body and answers `success`.
    fn scripted_purge_server() -> (u16, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            let Ok((mut stream, _)) = listener.accept() else {
                return requests;
            };
            let mut buffer = [0u8; 8192];
            let read = stream.read(&mut buffer).unwrap_or(0);
            requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
            let body = "{\"success\":true}";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
            requests
        });
        (port, handle)
    }
}
