//! Streaming Shoptet XML feed sync with strict integer money parsing.
//!
//! The feed is consumed chunk by chunk: only the current `<SHOPITEM>` fragment is ever held in
//! memory, so a 50 MB feed costs kilobytes of heap instead of a DOM or a full `String`.
//!
//! The feed URL is merchant-supplied, which makes it an SSRF surface. The host is resolved exactly
//! once, every returned address is checked against [`sc_core::net::is_forbidden_feed_ip`], and the
//! request client is built with `resolve(host, pinned_addr)` plus `redirect::Policy::none()`, so the
//! TCP connection can only reach the address that was validated — a second lookup (and with it a
//! DNS-rebinding TOCTOU window) never happens.

use anyhow::Context;
use quick_xml::events::Event;
use reqwest::header::{ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED};
use sc_core::limits::MAX_CATALOG_FEED_BYTES;
use sc_core::money::currency_decimals;
use sc_core::{CatalogSource, Shop, SyncReport};
use sc_db::repos::products::{self, UpsertProduct};
use sqlx::PgPool;
use std::net::SocketAddr;
use std::time::Duration;

pub const ITEM_OPEN_TAGS: [&str; 2] = ["<shopitem", "<item"];
pub const ITEM_CLOSE_TAGS: [&str; 2] = ["</shopitem>", "</item>"];

/// One `<SHOPITEM>` may not exceed this, so an unterminated tag cannot grow the buffer without
/// bound. A well-formed item is a few kilobytes; 256 KiB is already pathological.
pub const MAX_ITEM_FRAGMENT_BYTES: usize = 256 * 1024;

pub const FEED_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const FEED_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Exact availability values that mean "not sellable".
const OUT_OF_STOCK_EXACT: [&str; 3] = ["0", "false", "no"];
/// Exact availability values that mean "sellable".
const IN_STOCK_EXACT: [&str; 3] = ["1", "yes", "true"];
/// English/Czech/Slovak fragments marking a product as unavailable. `vyprod`/`nedostup` cover the
/// inflected forms Shoptet emits (`Vyprodáno`, `Nedostupné`), and `není skladem` / `nie je skladom`
/// must be tested before `skladem` / `skladom` because they contain them.
const OUT_OF_STOCK_FRAGMENTS: [&str; 9] = [
    "out",
    "preorder",
    "backorder",
    "vyprod",
    "nedostup",
    "není skladem",
    "nie je skladom",
    "na dotaz",
    "na objedn",
];
/// Fragments marking a product as sellable.
const IN_STOCK_FRAGMENTS: [&str; 7] = [
    "stock", "skladem", "skladom", "ihned", "ihneď", "ano", "áno",
];

/// `true` when a merchant's availability label means "sellable".
///
/// Unknown non-empty labels answer `false`: eu omnibus forbids serving an out-of-stock product, so
/// an unrecognised label must never be rendered as available.
pub fn availability_is_in_stock(value: &str) -> bool {
    let text = value.trim().to_lowercase();
    if text.is_empty() {
        return true;
    }
    if OUT_OF_STOCK_EXACT.contains(&text.as_str())
        || OUT_OF_STOCK_FRAGMENTS
            .iter()
            .any(|fragment| text.contains(fragment))
    {
        return false;
    }
    IN_STOCK_EXACT.contains(&text.as_str())
        || IN_STOCK_FRAGMENTS
            .iter()
            .any(|fragment| text.contains(fragment))
}

/// Integer-only decimal parsing, shared with every other catalog connector.
pub use sc_core::money::parse_decimal_to_minor;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShoptetItem {
    pub ext_id: String,
    pub title: String,
    pub url: String,
    pub image_url: Option<String>,
    pub price_minor: i64,
    pub was_price_minor: Option<i64>,
    pub in_stock: bool,
    pub currency: String,
}

fn lowercase_tag(raw: &[u8]) -> String {
    let name = String::from_utf8_lossy(raw).to_ascii_lowercase();
    match name.rsplit_once(':') {
        Some((_, local)) => local.to_string(),
        None => name,
    }
}

fn push_decoded(target: &mut String, decoded: Option<&str>) {
    if let Some(text) = decoded {
        target.push_str(text);
    }
}

/// Resolves the five predefined XML entities and numeric character references.
fn resolve_reference(name: Option<&str>) -> Option<char> {
    let name = name?;
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        numeric if numeric.starts_with("#x") || numeric.starts_with("#X") => {
            u32::from_str_radix(&numeric[2..], 16)
                .ok()
                .and_then(char::from_u32)
        }
        numeric if numeric.starts_with('#') => {
            numeric[1..].parse::<u32>().ok().and_then(char::from_u32)
        }
        _ => None,
    }
}

/// Parses one `<SHOPITEM>`/`<item>` fragment.
pub fn parse_item(fragment: &[u8], currency: &str) -> anyhow::Result<Option<ShoptetItem>> {
    let mut reader = quick_xml::Reader::from_reader(fragment);
    reader.config_mut().trim_text(false);

    let mut depth: usize = 0;
    let mut tag = String::new();
    let mut code = String::new();
    let mut guid = String::new();
    let mut title = String::new();
    let mut url = String::new();
    let mut image = String::new();
    let mut price = String::new();
    let mut omnibus_price = String::new();
    let mut lowest_price_30d = String::new();
    let mut availability = String::new();
    let mut delivery_date = String::new();
    let mut amount = String::new();

    let mut value = String::new();
    // `<STOCK><AMOUNT>` is the only depth-3 field that matters: it is the authoritative stock count
    // for Shoptet feeds that publish one.
    let mut parent_tag = String::new();
    let mut nested_tag = String::new();
    let mut nested_value = String::new();
    let stock_nested = |parent: &str| parent == "stock";
    loop {
        match reader.read_event() {
            Ok(Event::Start(start)) => {
                depth += 1;
                // Only direct children of `<SHOPITEM>` / `<item>` (depth 2) belong to the parent
                // product; deeper blocks like `<VARIANTS><VARIANT>` or `<CATEGORIES><CATEGORY>`
                // reuse `<CODE>`, `<NAME>`, and `<PRICE_VAT>` and must not clobber parent fields.
                if depth == 2 {
                    tag = lowercase_tag(start.name().as_ref());
                    parent_tag = tag.clone();
                    value.clear();
                } else if depth == 3 {
                    nested_tag = lowercase_tag(start.name().as_ref());
                    nested_value.clear();
                }
            }
            Ok(Event::Text(text)) if depth == 2 => {
                push_decoded(&mut value, text.decode().ok().as_deref());
            }
            Ok(Event::Text(text)) if depth == 3 && stock_nested(&parent_tag) => {
                push_decoded(&mut nested_value, text.decode().ok().as_deref());
            }
            Ok(Event::GeneralRef(reference)) if depth == 2 => {
                if let Some(character) = resolve_reference(reference.decode().ok().as_deref()) {
                    value.push(character);
                }
            }
            Ok(Event::GeneralRef(reference)) if depth == 3 && stock_nested(&parent_tag) => {
                if let Some(character) = resolve_reference(reference.decode().ok().as_deref()) {
                    nested_value.push(character);
                }
            }
            Ok(Event::CData(text)) if depth == 2 => {
                push_decoded(&mut value, text.decode().ok().as_deref());
            }
            Ok(Event::CData(text)) if depth == 3 && stock_nested(&parent_tag) => {
                push_decoded(&mut nested_value, text.decode().ok().as_deref());
            }
            Ok(Event::End(_)) => {
                if depth == 3 {
                    if stock_nested(&parent_tag) && nested_tag == "amount" {
                        amount = std::mem::take(&mut nested_value);
                    }
                    nested_tag.clear();
                } else if depth == 2 {
                    let parsed = std::mem::take(&mut value);
                    match tag.as_str() {
                        "code" => code = parsed,
                        "guid" => guid = parsed,
                        "productname" | "name" | "title" => title = parsed,
                        "url" | "link" => url = parsed,
                        "imgurl" | "image" | "image_link" => image = parsed,
                        "price_vat" | "price" => price = parsed,
                        "omnibus_price" => omnibus_price = parsed,
                        "lowest_price_30d" => lowest_price_30d = parsed,
                        "availability" | "availability_in_stock" => availability = parsed,
                        "delivery_date" => delivery_date = parsed,
                        "amount" => amount = parsed,
                        _ => {}
                    }
                    tag.clear();
                }
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => return Err(anyhow::anyhow!("malformed feed item XML: {error}")),
        }
    }

    // Shoptet webhooks identify a product as `<productGuid>` or `<productGuid>|<variantCode>`, so
    // `<GUID>` is the identity that has to land in `products.ext_id`; `<CODE>` is only a fallback
    // for feeds that omit the GUID, otherwise a stock webhook would never match its SKU.
    let ext_id = if guid.trim().is_empty() {
        code.trim().to_string()
    } else {
        guid.trim().to_string()
    };
    if ext_id.is_empty() || price.trim().is_empty() {
        return Ok(None);
    }

    let url = url.trim().to_string();
    if url.is_empty() {
        return Ok(None);
    }
    sc_core::ad_rules::validate_safe_href(&url)
        .map_err(|error| anyhow::anyhow!("feed item {ext_id} has an unsafe url: {error}"))?;

    let decimals = currency_decimals(currency);
    let price_minor = parse_decimal_to_minor(&price, decimals)?;
    // EU Omnibus (Czech Act 634/1992 Coll. § 12a): a "was" price only from the audited 30-day
    // lowest-price tags. Shoptet's `<STANDARD_PRICE>` is a merchant-editable RRP, so it is ignored
    // rather than exposed as a crossed-out price.
    let reference = if omnibus_price.trim().is_empty() {
        lowest_price_30d.trim()
    } else {
        omnibus_price.trim()
    };
    let was_price_minor = if reference.is_empty() {
        None
    } else {
        parse_decimal_to_minor(reference, decimals)
            .ok()
            .filter(|minor| *minor > price_minor)
    };
    // `<AMOUNT>`/`<STOCK><AMOUNT>` is an explicit count, so it wins over the delivery date, which
    // wins over the free-text availability label. `DELIVERY_DATE` of `0` means "ships today", which
    // Shoptet only publishes for a sellable product.
    let in_stock = match amount.trim().parse::<i64>() {
        Ok(count) => count > 0,
        Err(_) if !delivery_date.trim().is_empty() => delivery_date.trim() == "0",
        Err(_) => availability_is_in_stock(&availability),
    };

    Ok(Some(ShoptetItem {
        ext_id,
        title: title.trim().to_string(),
        url,
        // `validate_safe_href` only accepts `https://` or a site-relative `/path`, so a plain
        // `http://` image can never be rendered on Shoptet's https storefront: it is dropped.
        image_url: safe_image_url(&image),
        price_minor,
        was_price_minor,
        in_stock,
        currency: currency.to_ascii_uppercase(),
    }))
}

/// Keeps an image URL only when it is `https://` or site-relative and free of control characters.
fn safe_image_url(image: &str) -> Option<String> {
    let raw = image.trim();
    if raw.is_empty() || raw.starts_with("http://") {
        return None;
    }
    sc_core::ad_rules::validate_safe_href(raw)
        .ok()
        .map(|()| raw.to_string())
}

/// `true` when `byte` terminates an XML tag name.
fn is_tag_boundary(byte: u8) -> bool {
    byte == b'>' || byte == b'/' || byte.is_ascii_whitespace()
}

/// Finds the first item-opening tag whose name is not merely a prefix of a longer one.
///
/// `<items>` and `<itemCount>` must not open a fragment, so the byte after the tag name has to be
/// `>`, `/` or whitespace. A buffer that ends in the middle of the tag name answers `None` until the
/// next chunk completes it.
fn find_item_open(haystack: &[u8]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for tag in ITEM_OPEN_TAGS {
        let needle = tag.as_bytes();
        let mut from = 0usize;
        while let Some(index) = find(&haystack[from..], needle) {
            let start = from + index;
            let after = start + needle.len();
            match haystack.get(after) {
                Some(byte) if is_tag_boundary(*byte) => {
                    best = Some(best.map_or(start, |current: usize| current.min(start)));
                    break;
                }
                Some(_) => from = start + 1,
                None => break,
            }
        }
    }
    best
}

/// Splits an incoming byte stream into complete item fragments, holding only one item at a time.
#[derive(Debug, Default)]
pub struct ItemSplitter {
    buffer: Vec<u8>,
}

impl ItemSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<Vec<u8>>> {
        self.buffer.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(fragment) = self.next_fragment()? {
            out.push(fragment);
        }
        Ok(out)
    }

    fn next_fragment(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        let lower = self.buffer.to_ascii_lowercase();
        let Some(start) = find_item_open(&lower) else {
            return Ok(None);
        };
        if self.buffer.len() - start > MAX_ITEM_FRAGMENT_BYTES {
            anyhow::bail!(
                "a catalog feed item exceeds the {MAX_ITEM_FRAGMENT_BYTES}-byte limit; the feed is \
                 malformed or unterminated"
            );
        }
        let mut end: Option<usize> = None;
        for tag in ITEM_CLOSE_TAGS {
            if let Some(index) = find(&lower[start..], tag.as_bytes()) {
                let absolute = start + index + tag.len();
                end = Some(end.map_or(absolute, |current| current.min(absolute)));
            }
        }
        let Some(absolute_end) = end else {
            return Ok(None);
        };
        let fragment = self.buffer[start..absolute_end].to_vec();
        self.buffer.drain(..absolute_end);
        Ok(Some(fragment))
    }

    pub fn remainder_len(&self) -> usize {
        self.buffer.len()
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// A feed URL whose host has been resolved and whose every address passed the SSRF check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedFeedTarget {
    pub host: String,
    pub addr: SocketAddr,
}

/// Resolves a feed URL once and refuses it when any address is private, loopback or metadata.
///
/// `fixture_override` marks a URL injected through [`ShoptetCatalogSync::fetching`], which only an
/// integration test does; a plain-HTTP loopback fixture is therefore accepted, while any other
/// non-`https` URL stays refused.
pub async fn resolve_feed_target(
    raw_url: &str,
    fixture_override: bool,
) -> anyhow::Result<PinnedFeedTarget> {
    let url = reqwest::Url::parse(raw_url.trim()).context("parse the catalog feed URL")?;
    if !url.username().is_empty() || url.password().is_some() {
        anyhow::bail!("a catalog feed URL must not carry credentials");
    }
    let loopback_fixture = crate::client::loopback_enabled()
        || (fixture_override && crate::client::is_loopback_http(raw_url.trim()));
    if url.scheme() != "https" && !(loopback_fixture && url.scheme() == "http") {
        anyhow::bail!("a catalog feed URL must be https");
    }
    let host = url
        .host_str()
        .filter(|host| !host.is_empty())
        .context("the catalog feed URL has no host")?
        .to_string();
    let port = url
        .port_or_known_default()
        .context("the catalog feed URL has no port")?;
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .with_context(|| format!("resolve the catalog feed host {host}"))?
        .collect();
    let Some(addr) = addrs.first().copied() else {
        anyhow::bail!("the catalog feed host {host} resolved to no address");
    };
    if !loopback_fixture {
        if let Some(forbidden) = addrs
            .iter()
            .find(|addr| sc_core::net::is_forbidden_feed_ip(addr.ip()))
        {
            anyhow::bail!(
                "refusing to fetch a catalog feed from the forbidden address {}",
                forbidden.ip()
            );
        }
    }
    Ok(PinnedFeedTarget { host, addr })
}

/// `sc_core::CatalogSource` over a shop's stored `catalog_feeds` row.
///
/// The HTTP client is built per fetch, because the SSRF guard pins the validated address and a
/// shared client cannot be pinned to a different host for every shop.
pub struct ShoptetCatalogSync {
    pool: PgPool,
    feed_url_override: Option<String>,
}

impl ShoptetCatalogSync {
    pub fn new(pool: PgPool) -> anyhow::Result<Self> {
        Ok(Self {
            pool,
            feed_url_override: None,
        })
    }

    /// Fixture seam: `catalog_feeds.feed_url` is constrained to `https://`, while an integration
    /// test's scripted server speaks plain HTTP on loopback. Production always fetches the stored
    /// URL.
    pub fn fetching(mut self, feed_url: impl Into<String>) -> Self {
        self.feed_url_override = Some(feed_url.into());
        self
    }
}

#[async_trait::async_trait]
impl CatalogSource for ShoptetCatalogSync {
    async fn sync(&self, shop: &Shop) -> sc_core::Result<SyncReport> {
        let feed = products::get_catalog_feed(&self.pool, shop.tenant_id, shop.id).await?;
        let Some(feed) = feed else {
            return Ok(SyncReport::default());
        };

        let feed_url = self.feed_url_override.as_deref().unwrap_or(&feed.feed_url);
        let target = resolve_feed_target(feed_url, self.feed_url_override.is_some()).await?;
        let client = reqwest::Client::builder()
            .connect_timeout(FEED_CONNECT_TIMEOUT)
            .timeout(FEED_REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .resolve(&target.host, target.addr)
            .build()
            .context("build the pinned Shoptet feed HTTP client")?;

        let mut request = client.get(feed_url.trim());
        if let Some(etag) = feed.etag.as_deref() {
            request = request.header(IF_NONE_MATCH, etag);
        }
        if let Some(last_modified) = feed.last_modified.as_deref() {
            request = request.header(IF_MODIFIED_SINCE, last_modified);
        }

        let response = request
            .send()
            .await
            .context("fetch the Shoptet catalog feed")?;
        if response.status() == reqwest::StatusCode::NOT_MODIFIED {
            products::record_feed_sync(&self.pool, shop.tenant_id, shop.id, None, None).await?;
            return Ok(SyncReport::default());
        }
        if !response.status().is_success() {
            anyhow::bail!("catalog feed returned HTTP {}", response.status());
        }

        let header = |name: reqwest::header::HeaderName| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        let etag = header(ETAG);
        let last_modified = header(LAST_MODIFIED);

        let mut splitter = ItemSplitter::new();
        let mut items: Vec<UpsertProduct> = Vec::new();
        let mut received: usize = 0;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = futures::StreamExt::next(&mut stream).await {
            let chunk = chunk.context("read a catalog feed chunk")?;
            received = received.saturating_add(chunk.len());
            if received > MAX_CATALOG_FEED_BYTES {
                anyhow::bail!("catalog feed exceeds the {MAX_CATALOG_FEED_BYTES}-byte limit");
            }
            for fragment in splitter.push(&chunk)? {
                let item = match parse_item(&fragment, &shop.currency) {
                    Ok(Some(item)) => item,
                    Ok(None) => continue,
                    Err(error) => {
                        tracing::warn!(
                            shop_id = shop.id,
                            %error,
                            "skipping a malformed catalog feed item"
                        );
                        continue;
                    }
                };
                items.push(UpsertProduct {
                    shop_id: shop.id,
                    ext_id: item.ext_id,
                    lang: feed.lang.clone(),
                    title: item.title,
                    url: item.url,
                    image_url: item.image_url,
                    price_minor: item.price_minor,
                    was_price_minor: item.was_price_minor,
                    currency: item.currency,
                    in_stock: item.in_stock,
                });
            }
        }

        let report = products::upsert_products_batch(
            &self.pool,
            shop.tenant_id,
            shop.id,
            &feed.lang,
            &items,
            true,
        )
        .await?;
        products::record_feed_sync(
            &self.pool,
            shop.tenant_id,
            shop.id,
            etag.as_deref(),
            last_modified.as_deref(),
        )
        .await?;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_parsing_is_pure_integer_math() {
        assert_eq!(parse_decimal_to_minor("1299,90", 2).expect("cz"), 129_990);
        assert_eq!(parse_decimal_to_minor("1299.90", 2).expect("dot"), 129_990);
        assert_eq!(
            parse_decimal_to_minor("1 299,50", 2).expect("space"),
            129_950
        );
        assert_eq!(
            parse_decimal_to_minor("1\u{a0}299,50", 2).expect("nbsp"),
            129_950
        );
        assert_eq!(parse_decimal_to_minor("0,05", 2).expect("cents"), 5);
        assert_eq!(parse_decimal_to_minor("7", 2).expect("whole"), 700);
        assert_eq!(
            parse_decimal_to_minor("1,5", 2).expect("short fraction"),
            150
        );
        assert_eq!(parse_decimal_to_minor("1,999", 2).expect("truncates"), 199);
        assert_eq!(parse_decimal_to_minor("0.00", 2).expect("zero"), 0);
    }

    #[test]
    fn decimal_parsing_rejects_junk() {
        for raw in ["", "abc", "12,3,4", "-5", "1e5", " ", ","] {
            assert!(parse_decimal_to_minor(raw, 2).is_err(), "{raw} must fail");
        }
        assert!(parse_decimal_to_minor("1", 9).is_err());
    }

    #[test]
    fn eu_omnibus_ignores_the_merchant_rrp() {
        let rrp = br#"<SHOPITEM><CODE>sku-1</CODE><PRODUCTNAME>Boots</PRODUCTNAME>
            <PRICE_VAT>1 299,50</PRICE_VAT><STANDARD_PRICE>1 599,00</STANDARD_PRICE>
            <ORIGINAL_PRICE>1 999,00</ORIGINAL_PRICE>
            <URL>https://shop.cz/p/1</URL><AVAILABILITY>in stock</AVAILABILITY></SHOPITEM>"#;
        let item = parse_item(rrp, "czk").expect("parse").expect("item");
        assert_eq!(item.price_minor, 129_950);
        assert_eq!(
            item.was_price_minor, None,
            "`<STANDARD_PRICE>` and `<ORIGINAL_PRICE>` are unverified RRPs, never a was price"
        );

        let equal = br#"<SHOPITEM><CODE>sku-2</CODE><PRODUCTNAME>Boots</PRODUCTNAME>
            <PRICE_VAT>1 299,50</PRICE_VAT><LOWEST_PRICE_30D>1299.50</LOWEST_PRICE_30D>
            <URL>https://shop.cz/p/2</URL></SHOPITEM>"#;
        let item = parse_item(equal, "CZK").expect("parse").expect("item");
        assert_eq!(
            item.was_price_minor, None,
            "an equal 30-day low is not a was price"
        );
    }

    #[test]
    fn eu_omnibus_reads_only_the_audited_thirty_day_low() {
        for tag in ["OMNIBUS_PRICE", "LOWEST_PRICE_30D"] {
            let fragment = format!(
                "<SHOPITEM><CODE>sku-9</CODE><PRODUCTNAME>Boots</PRODUCTNAME>\
                 <PRICE_VAT>1299.00</PRICE_VAT><{tag}>1499.00</{tag}>\
                 <URL>https://shop.cz/p/9</URL></SHOPITEM>"
            );
            let item = parse_item(fragment.as_bytes(), "CZK")
                .expect("parse")
                .expect("item");
            assert_eq!(item.price_minor, 129_900);
            assert_eq!(item.was_price_minor, Some(149_900), "{tag}");
            assert_eq!(item.currency, "CZK");
            assert!(item.in_stock, "a missing availability defaults to in stock");
        }
    }

    #[test]
    fn unsafe_urls_and_incomplete_items_are_skipped() {
        let unsafe_url = br#"<SHOPITEM><CODE>sku-1</CODE><PRICE_VAT>10</PRICE_VAT>
            <URL>javascript:alert(1)</URL></SHOPITEM>"#;
        assert!(parse_item(unsafe_url, "CZK").is_err());

        let http_only = br#"<SHOPITEM><CODE>sku-1</CODE><PRICE_VAT>10</PRICE_VAT>
            <URL>http://shop.cz/p/1</URL></SHOPITEM>"#;
        assert!(parse_item(http_only, "CZK").is_err());

        let no_price = br#"<SHOPITEM><CODE>sku-1</CODE><URL>https://shop.cz/p/1</URL></SHOPITEM>"#;
        assert!(parse_item(no_price, "CZK").expect("parse").is_none());
    }

    #[test]
    fn the_guid_is_the_ext_id_a_stock_webhook_matches() {
        let both = br#"<SHOPITEM><GUID>7f9c2d10-1b4e-4f8a-9c2a-0193c8a4b211</GUID>
            <CODE>sku-1</CODE><PRICE_VAT>10</PRICE_VAT>
            <URL>https://shop.cz/p/1</URL></SHOPITEM>"#;
        let item = parse_item(both, "CZK").expect("parse").expect("item");
        assert_eq!(item.ext_id, "7f9c2d10-1b4e-4f8a-9c2a-0193c8a4b211");

        let code_only = br#"<SHOPITEM><GUID>   </GUID><CODE>sku-2|variant-XL</CODE>
            <PRICE_VAT>10</PRICE_VAT><URL>https://shop.cz/p/2</URL></SHOPITEM>"#;
        let item = parse_item(code_only, "CZK").expect("parse").expect("item");
        assert_eq!(item.ext_id, "sku-2|variant-XL");
    }

    #[test]
    fn entities_and_numeric_references_are_resolved() {
        let fragment = br#"<SHOPITEM><CODE>sku&amp;1</CODE>
            <PRODUCTNAME>Leash &#38; collar</PRODUCTNAME><PRICE_VAT>10</PRICE_VAT>
            <URL>https://shop.cz/p/1</URL></SHOPITEM>"#;
        let item = parse_item(fragment, "CZK").expect("parse").expect("item");
        assert_eq!(item.ext_id, "sku&1");
        assert_eq!(item.title, "Leash & collar");
    }

    #[test]
    fn availability_maps_to_stock_state() {
        for (raw, expected) in [
            ("in stock", true),
            ("in_stock", true),
            ("InStock", true),
            ("1", true),
            ("yes", true),
            ("true", true),
            ("out_of_stock", false),
            ("out of stock", false),
            ("preorder", false),
            ("backorder", false),
            ("0", false),
            ("no", false),
            ("false", false),
        ] {
            assert_eq!(availability_is_in_stock(raw), expected, "{raw}");
        }
    }

    #[test]
    fn czech_and_slovak_availability_labels_are_understood() {
        for (raw, expected) in [
            ("Skladem", true),
            ("skladem", true),
            ("SKLADEM", true),
            ("Skladom", true),
            ("IHNEĎ", true),
            ("Ihned", true),
            ("Ano", true),
            ("Áno", true),
            ("Vyprodáno", false),
            ("vyprodano", false),
            ("Nedostupné", false),
            ("Není skladem", false),
            ("Nie je skladom", false),
            ("Na dotaz", false),
            ("Na objednávku", false),
        ] {
            assert_eq!(availability_is_in_stock(raw), expected, "{raw}");
        }
        assert!(
            !availability_is_in_stock("neznámý stav"),
            "an unknown label must never render as available"
        );
        assert!(
            availability_is_in_stock(""),
            "a feed without an availability label is trusted, as before"
        );
    }

    #[test]
    fn the_stock_amount_overrides_the_availability_label() {
        let sold_out = br#"<SHOPITEM><CODE>sku-1</CODE><PRICE_VAT>10</PRICE_VAT>
            <URL>https://shop.cz/p/1</URL><AVAILABILITY>Skladem</AVAILABILITY>
            <STOCK><AMOUNT>0</AMOUNT></STOCK></SHOPITEM>"#;
        let item = parse_item(sold_out, "CZK").expect("parse").expect("item");
        assert!(!item.in_stock, "an empty <STOCK><AMOUNT> wins");

        let in_stock = r#"<SHOPITEM><CODE>sku-2</CODE><PRICE_VAT>10</PRICE_VAT>
            <URL>https://shop.cz/p/2</URL><AVAILABILITY>Vyprodáno</AVAILABILITY>
            <AMOUNT>7</AMOUNT></SHOPITEM>"#;
        let item = parse_item(in_stock.as_bytes(), "CZK")
            .expect("parse")
            .expect("item");
        assert!(item.in_stock, "a positive <AMOUNT> wins");

        let backordered = br#"<SHOPITEM><CODE>sku-3</CODE><PRICE_VAT>10</PRICE_VAT>
            <URL>https://shop.cz/p/3</URL><AVAILABILITY>Skladem</AVAILABILITY>
            <DELIVERY_DATE>2026-02-01</DELIVERY_DATE></SHOPITEM>"#;
        let item = parse_item(backordered, "CZK")
            .expect("parse")
            .expect("item");
        assert!(
            !item.in_stock,
            "a future delivery date wins over the availability label"
        );

        let ships_today = r#"<SHOPITEM><CODE>sku-4</CODE><PRICE_VAT>10</PRICE_VAT>
            <URL>https://shop.cz/p/4</URL><AVAILABILITY>Vyprodáno</AVAILABILITY>
            <DELIVERY_DATE> 0 </DELIVERY_DATE></SHOPITEM>"#;
        let item = parse_item(ships_today.as_bytes(), "CZK")
            .expect("parse")
            .expect("item");
        assert!(item.in_stock, "DELIVERY_DATE 0 means it ships today");
    }

    #[test]
    fn the_currency_decides_the_price_scale_and_images_must_be_safe() {
        let fragment = br#"<SHOPITEM><CODE>sku-1</CODE><PRICE_VAT>1299</PRICE_VAT>
            <URL>https://shop.cz/p/1</URL><IMGURL>http://cdn.shop.cz/1.jpg</IMGURL></SHOPITEM>"#;
        let item = parse_item(fragment, "jpy").expect("parse").expect("item");
        assert_eq!(item.price_minor, 1_299, "JPY has no minor units");
        assert_eq!(item.currency, "JPY");
        assert_eq!(
            item.image_url, None,
            "a plain http image would be blocked on an https storefront"
        );

        let relative = br#"<SHOPITEM><CODE>sku-2</CODE><PRICE_VAT>10,00</PRICE_VAT>
            <URL>https://shop.cz/p/2</URL><IMGURL>/img/2.jpg</IMGURL></SHOPITEM>"#;
        let item = parse_item(relative, "CZK").expect("parse").expect("item");
        assert_eq!(item.image_url.as_deref(), Some("/img/2.jpg"));

        let unsafe_image = br#"<SHOPITEM><CODE>sku-3</CODE><PRICE_VAT>10,00</PRICE_VAT>
            <URL>https://shop.cz/p/3</URL><IMGURL>javascript:alert(1)</IMGURL></SHOPITEM>"#;
        let item = parse_item(unsafe_image, "CZK")
            .expect("parse")
            .expect("item");
        assert_eq!(item.image_url, None);
    }

    #[tokio::test]
    async fn feed_urls_are_resolved_once_and_private_targets_are_refused() {
        let loopback = resolve_feed_target("http://127.0.0.1:9/feed.xml", true)
            .await
            .expect("a loopback fixture is allowed through the test seam");
        assert_eq!(loopback.host, "127.0.0.1");
        assert_eq!(loopback.addr.port(), 9);

        assert!(
            resolve_feed_target("http://127.0.0.1:9/feed.xml", false)
                .await
                .is_err(),
            "a plain-http production feed URL is refused"
        );
        assert!(resolve_feed_target("javascript:alert(1)", true)
            .await
            .is_err());
        assert!(
            resolve_feed_target("https://user:pass@feeds.example.cz/a.xml", false)
                .await
                .is_err(),
            "credentials in a feed URL are refused"
        );
        assert_eq!(
            resolve_feed_target("https://93.184.216.34/feed.xml", false)
                .await
                .map(|target| target.host)
                .ok(),
            Some("93.184.216.34".to_string())
        );
        for raw in [
            "https://127.0.0.1/feed.xml",
            "https://169.254.169.254/latest/meta-data",
            "https://10.0.0.1/feed.xml",
        ] {
            let error = resolve_feed_target(raw, false)
                .await
                .expect_err("private targets are refused");
            assert!(format!("{error}").contains("forbidden"), "{raw}: {error}");
        }
    }

    #[test]
    fn the_splitter_holds_at_most_one_item() {
        let mut splitter = ItemSplitter::new();
        assert!(splitter.push(b"<SHOP>").expect("first chunk").is_empty());
        let done = splitter
            .push(b"<SHOPITEM><CODE>a</CODE></SHOPITEM><SHOPITEM><CODE>b</CODE></SHOPITEM>")
            .expect("two items");
        assert_eq!(done.len(), 2);
        assert!(String::from_utf8_lossy(&done[0]).contains("<CODE>a</CODE>"));
        assert!(String::from_utf8_lossy(&done[1]).contains("<CODE>b</CODE>"));
        assert_eq!(splitter.remainder_len(), 0);

        // A chunk boundary in the middle of a tag still produces one complete fragment.
        let mut splitter = ItemSplitter::new();
        assert!(splitter
            .push(b"<SHOPITEM><CODE>a</CO")
            .expect("split tag")
            .is_empty());
        let done = splitter.push(b"DE></SHOPITEM></SHOP>").expect("completes");
        assert_eq!(done.len(), 1);
        assert_eq!(splitter.remainder_len(), "</SHOP>".len());
    }

    #[test]
    fn a_plural_wrapper_never_opens_an_item() {
        let mut splitter = ItemSplitter::new();
        let done = splitter
            .push(b"<items><item><code>a</code></item></items>")
            .expect("wrapper ignored");
        assert_eq!(done.len(), 1, "<items> is a wrapper, not an item");
        assert!(!String::from_utf8_lossy(&done[0]).contains("<items>"));
        assert_eq!(splitter.remainder_len(), "</items>".len());

        let mut splitter = ItemSplitter::new();
        let done = splitter
            .push(b"<itemCount>3</itemCount><item>a</item>")
            .expect("attribute-free item");
        assert_eq!(done.len(), 1);
        assert!(String::from_utf8_lossy(&done[0]).starts_with("<item>"));

        let mut splitter = ItemSplitter::new();
        let done = splitter
            .push(b"<SHOPITEM lang=\"cs\"><CODE>a</CODE></SHOPITEM>")
            .expect("attribute-bearing item");
        assert_eq!(done.len(), 1);
    }

    #[test]
    fn an_unterminated_item_is_refused_at_the_fragment_cap() {
        let mut splitter = ItemSplitter::new();
        let mut oversized = b"<SHOPITEM><CODE>a</CODE>".to_vec();
        oversized.resize(MAX_ITEM_FRAGMENT_BYTES + 4096, b'x');
        let error = splitter
            .push(&oversized)
            .expect_err("an unterminated 300 KiB item must be refused");
        assert!(
            format!("{error}").contains("byte limit"),
            "the error names the fragment cap: {error}"
        );
        assert!(format!("{error}").contains(&MAX_ITEM_FRAGMENT_BYTES.to_string()));

        let mut splitter = ItemSplitter::new();
        let mut chunk = b"<SHOPITEM><CODE>a</CODE>".to_vec();
        chunk.resize(MAX_ITEM_FRAGMENT_BYTES, b'x');
        assert!(
            splitter.push(&chunk).is_ok(),
            "a fragment exactly at the cap is still accepted"
        );
    }

    #[test]
    fn lowercase_item_tags_are_supported() {
        let fragment = br#"<item><code>sku-9</code><name>Leash</name><price>199.00</price>
            <link>https://shop.cz/p/9</link><g:availability>out_of_stock</g:availability></item>"#;
        let item = parse_item(fragment, "CZK").expect("parse").expect("item");
        assert_eq!(item.ext_id, "sku-9");
        assert_eq!(item.title, "Leash");
        assert_eq!(item.price_minor, 19_900);
        assert!(!item.in_stock);
    }

    #[test]
    fn shopitem_attributes_and_nested_variants_do_not_clobber_parent_fields() {
        let fragment = br#"<SHOPITEM id="12345">
            <CODE>parent-sku</CODE>
            <PRODUCTNAME>Parent Boots</PRODUCTNAME>
            <PRICE_VAT>1 299,50</PRICE_VAT>
            <URL>https://shop.cz/p/parent-boots</URL>
            <AVAILABILITY>in stock</AVAILABILITY>
            <CATEGORIES>
                <CATEGORY><NAME>Footwear</NAME></CATEGORY>
            </CATEGORIES>
            <VARIANTS>
                <VARIANT>
                    <CODE>variant-S</CODE>
                    <PRICE_VAT>999,00</PRICE_VAT>
                    <AVAILABILITY>out_of_stock</AVAILABILITY>
                </VARIANT>
            </VARIANTS>
        </SHOPITEM>"#;

        let mut splitter = ItemSplitter::new();
        let fragments = splitter.push(fragment).expect("one item");
        assert_eq!(fragments.len(), 1);

        let item = parse_item(&fragments[0], "CZK")
            .expect("parse")
            .expect("item");
        assert_eq!(item.ext_id, "parent-sku");
        assert_eq!(item.title, "Parent Boots");
        assert_eq!(item.price_minor, 129_950);
        assert!(item.in_stock);
    }
}
