//! Conditional Heureka / Zbozi / Google Merchant feed sync for any website.
//!
//! The feed is streamed item by item (`<item>` / `<entry>` / `<SHOPITEM>`), so a 50 MB merchant feed
//! costs kilobytes of heap. `was_price_minor` is always `None`: a `SALE_PRICE` or `<g:sale_price>` on
//! an unverified generic feed is not EU Omnibus proof (`AGENTS.md` §4).

use anyhow::Context;
use quick_xml::events::Event;
use reqwest::header::{ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED};
use sc_core::limits::MAX_CATALOG_FEED_BYTES;
use sc_core::money::parse_decimal_to_minor;
use sc_core::{CatalogSource, Shop, SyncReport};
use sc_db::repos::products::{self, UpsertProduct};
use sqlx::PgPool;
use std::net::SocketAddr;
use std::time::Duration;

pub const DEFAULT_DECIMALS: u8 = 2;
pub const ITEM_OPEN_TAGS: [&str; 3] = ["<item", "<entry", "<shopitem"];
pub const ITEM_CLOSE_TAGS: [&str; 3] = ["</item>", "</entry>", "</shopitem>"];
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);

/// One `<item>`/`<entry>`/`<shopitem>` may not exceed this, so an unterminated tag cannot grow
/// the buffer without bound. A well-formed item is a few kilobytes; 256 KiB is already pathological.
pub const MAX_ITEM_FRAGMENT_BYTES: usize = 256 * 1024;

/// `WEB_EMBED_ALLOW_LOOPBACK=1` relaxes the SSRF guard for local loopback feed fixtures.
pub const LOOPBACK_ENV: &str = "WEB_EMBED_ALLOW_LOOPBACK";

pub fn loopback_enabled() -> bool {
    match std::env::var(LOOPBACK_ENV) {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    }
}

/// A feed URL whose host has been resolved and whose every address passed the SSRF check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedFeedTarget {
    pub host: String,
    pub addr: SocketAddr,
}

/// Resolves a feed URL once and refuses it when any address is private, loopback or metadata.
///
/// The host is resolved exactly once; the returned address is pinned into the request client via
/// `.resolve(host, addr)`, so a second lookup (and with it a DNS-rebinding TOCTOU window) never
/// happens. `WEB_EMBED_ALLOW_LOOPBACK=1` relaxes the guard for local fixtures.
pub async fn resolve_feed_target(raw_url: &str) -> anyhow::Result<PinnedFeedTarget> {
    let url = reqwest::Url::parse(raw_url.trim()).context("parse the catalog feed URL")?;
    if !url.username().is_empty() || url.password().is_some() {
        anyhow::bail!("a catalog feed URL must not carry credentials");
    }
    let allow_loopback = loopback_enabled();
    if url.scheme() != "https" && !(allow_loopback && url.scheme() == "http") {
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
    if !allow_loopback {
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

/// The feed dialects a merchant can register. `Auto` sniffs the document on the first chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedFormat {
    Auto,
    Shoptet,
    GoogleMerchant,
    Heureka,
    Zbozi,
}

impl FeedFormat {
    /// Parses the `catalog_feeds.feed_format` column (the DB `CHECK` allows exactly these values).
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "shoptet" => Ok(Self::Shoptet),
            "google_merchant" | "google-merchant" | "googlemerchant" => Ok(Self::GoogleMerchant),
            "heureka" => Ok(Self::Heureka),
            "zbozi" | "zboží" => Ok(Self::Zbozi),
            other => anyhow::bail!("unknown feed format {other:?}"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Shoptet => "shoptet",
            Self::GoogleMerchant => "google_merchant",
            Self::Heureka => "heureka",
            Self::Zbozi => "zbozi",
        }
    }

    /// Resolves `Auto` from the document itself: an `<SHOPITEM>` root means a Czech comparison feed,
    /// an `<rss>`/`<feed>` root means Google Merchant, and Shoptet's own XML keeps `<SHOPITEM>` too,
    /// so it is only chosen when the merchant registered it explicitly.
    pub fn detect(configured: Self, first_chunk: &str) -> Self {
        if configured != Self::Auto {
            return configured;
        }
        let head = first_chunk.to_ascii_lowercase();
        if head.contains("<shopitem") || head.contains("<shop>") {
            Self::Heureka
        } else if head.contains("<rss") || head.contains("<feed") {
            Self::GoogleMerchant
        } else {
            Self::Auto
        }
    }
}

/// Google Merchant `availability` values that mean "buyable".
pub fn availability_is_in_stock(raw: &str) -> bool {
    let text = raw.trim().to_ascii_lowercase();
    matches!(text.as_str(), "in_stock" | "in stock" | "instock")
}

/// `<g:price>1299.00 CZK</g:price>` → `129900` with no float anywhere.
///
/// A trailing ISO currency token is dropped and inner thousands separators are tolerated, so both
/// `1299.00 CZK` and `1 299,50 CZK` parse the same way.
pub fn parse_feed_price(raw: &str) -> anyhow::Result<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow::anyhow!("feed price is empty"));
    }
    let mut parts: Vec<&str> = trimmed.split_whitespace().collect();
    if let Some(last) = parts.last() {
        if last
            .chars()
            .all(|character| character.is_ascii_alphabetic())
        {
            parts.pop();
        }
    }
    let number = parts.join(" ");
    if number.trim().is_empty() {
        return Err(anyhow::anyhow!("feed price has no digits"));
    }
    parse_decimal_to_minor(&number, DEFAULT_DECIMALS)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedItem {
    pub ext_id: String,
    pub title: String,
    pub url: String,
    pub image_url: Option<String>,
    pub price_minor: i64,
    pub in_stock: bool,
}

fn local_name(raw: &[u8]) -> String {
    let name = String::from_utf8_lossy(raw).to_ascii_lowercase();
    match name.rsplit_once(':') {
        Some((_, local)) => local.to_string(),
        None => name,
    }
}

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

/// Parses one `<item>`/`<entry>` fragment into a normalized catalogue row.
pub fn parse_item(fragment: &[u8]) -> anyhow::Result<Option<FeedItem>> {
    let mut reader = quick_xml::Reader::from_reader(fragment);
    reader.config_mut().trim_text(false);

    let mut tag = String::new();
    let mut id = String::new();
    let mut title = String::new();
    let mut link = String::new();
    let mut image = String::new();
    let mut price = String::new();
    let mut availability = String::new();
    let mut delivery: Option<bool> = None;
    let mut value = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(start)) => {
                tag = local_name(start.name().as_ref());
                value.clear();
            }
            Ok(Event::Text(text)) => {
                if let Ok(decoded) = text.decode() {
                    value.push_str(&decoded);
                }
            }
            Ok(Event::GeneralRef(reference)) => {
                if let Some(character) = resolve_reference(reference.decode().ok().as_deref()) {
                    value.push(character);
                }
            }
            Ok(Event::CData(text)) => {
                if let Ok(decoded) = text.decode() {
                    value.push_str(&decoded);
                }
            }
            Ok(Event::End(_)) => {
                let parsed = std::mem::take(&mut value);
                match tag.as_str() {
                    // Google Merchant (`g:id`) and Heureka/Zbozi (`ITEM_ID`).
                    "id" | "sku" | "item_id" => id = parsed,
                    "title" | "productname" => title = parsed,
                    // Heureka's `<PRODUCT>` is the product name; `<PRODUCTNO>` is not.
                    "product" => {
                        if title.trim().is_empty() {
                            title = parsed;
                        }
                    }
                    "link" | "url" => link = parsed,
                    "image_link" | "imagelink" | "imgurl" => image = parsed,
                    // `PRICE_VAT` is the only price Heureka/Zbozi may publish to us.
                    "price" | "price_vat" => price = parsed,
                    "availability" => availability = parsed,
                    // `DELIVERY_DATE` of `0` means same-day dispatch, i.e. in stock.
                    "delivery_date" => {
                        delivery = Some(parsed.trim().eq("0"));
                    }
                    _ => {}
                }
                tag.clear();
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => return Err(anyhow::anyhow!("malformed feed item XML: {error}")),
        }
    }

    if id.trim().is_empty() {
        return Ok(None);
    }
    let url = link.trim().to_string();
    if url.is_empty() {
        return Ok(None);
    }
    sc_core::ad_rules::validate_safe_href(&url)
        .map_err(|error| anyhow::anyhow!("feed item {} has an unsafe url: {error}", id.trim()))?;
    if price.trim().is_empty() {
        return Ok(None);
    }
    // `DELIVERY_DATE` wins when the dialect publishes one; otherwise fall back to `availability`.
    let in_stock = delivery.unwrap_or_else(|| availability_is_in_stock(&availability));

    Ok(Some(FeedItem {
        ext_id: id.trim().to_string(),
        title: title.trim().to_string(),
        url,
        image_url: Some(image.trim().to_string()).filter(|value| !value.is_empty()),
        price_minor: parse_feed_price(&price)?,
        in_stock,
    }))
}

/// `true` when `byte` terminates an XML tag name.
fn is_tag_boundary(byte: u8) -> bool {
    byte == b'>' || byte == b'/' || byte.is_ascii_whitespace()
}

/// Finds the first item-opening tag whose name is not merely a prefix of a longer one.
///
/// `<items>` and `<itemCount>` must not open a fragment, so the byte after the tag name has to be
/// `>`, `/` or whitespace. A buffer that ends in the middle of the tag name answers `None` until
/// the next chunk completes it.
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

/// Splits the feed stream into item fragments, holding one item at a time.
#[derive(Debug, Default)]
pub struct ItemSplitter {
    buffer: Vec<u8>,
}

impl ItemSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        self.buffer.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(fragment) = self.next_fragment() {
            out.push(fragment);
        }
        out
    }

    /// [`ItemSplitter::push`] with the fragment-size cap and tag-boundary checks enforced:
    /// an unterminated item that exceeds [`MAX_ITEM_FRAGMENT_BYTES`] is refused with `Err`.
    pub fn try_push(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<Vec<u8>>> {
        self.buffer.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(fragment) = self.try_next_fragment()? {
            out.push(fragment);
        }
        Ok(out)
    }

    fn next_fragment(&mut self) -> Option<Vec<u8>> {
        let lower = self.buffer.to_ascii_lowercase();
        let mut start: Option<usize> = None;
        for tag in ITEM_OPEN_TAGS {
            if let Some(index) = find(&lower, tag.as_bytes()) {
                start = Some(start.map_or(index, |current: usize| current.min(index)));
            }
        }
        let start = start?;
        let mut end: Option<(usize, usize)> = None;
        for tag in ITEM_CLOSE_TAGS {
            if let Some(index) = find(&lower[start..], tag.as_bytes()) {
                let absolute = start + index + tag.len();
                end = Some(
                    end.map_or((absolute, absolute), |(_, current): (usize, usize)| {
                        (absolute, absolute.min(current))
                    }),
                );
            }
        }
        let (absolute_end, keep_from) = end?;
        let fragment = self.buffer[start..absolute_end].to_vec();
        self.buffer.drain(..keep_from);
        Some(fragment)
    }

    fn try_next_fragment(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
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

/// `sc_core::CatalogSource` over a shop's stored `catalog_feeds` row.
///
/// The HTTP client is built per fetch, because the SSRF guard pins the validated address and a
/// shared client cannot be pinned to a different host for every shop.
pub struct WebEmbedFeedSync {
    pool: PgPool,
}

impl WebEmbedFeedSync {
    pub fn new(pool: PgPool) -> anyhow::Result<Self> {
        Ok(Self { pool })
    }
}

#[async_trait::async_trait]
impl CatalogSource for WebEmbedFeedSync {
    async fn sync(&self, shop: &Shop) -> sc_core::Result<SyncReport> {
        let feed = products::get_catalog_feed(&self.pool, shop.tenant_id, shop.id).await?;
        let Some(feed) = feed else {
            return Ok(SyncReport::default());
        };

        let target = resolve_feed_target(&feed.feed_url).await?;
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .resolve(&target.host, target.addr)
            .build()
            .context("build the pinned web-embed feed HTTP client")?;

        let mut request = client.get(feed.feed_url.trim());
        if let Some(etag) = feed.etag.as_deref() {
            request = request.header(IF_NONE_MATCH, etag);
        }
        if let Some(last_modified) = feed.last_modified.as_deref() {
            request = request.header(IF_MODIFIED_SINCE, last_modified);
        }

        let response = request.send().await.context("fetch the web-embed feed")?;
        if response.status() == reqwest::StatusCode::NOT_MODIFIED {
            products::record_feed_sync(&self.pool, shop.tenant_id, shop.id, None, None).await?;
            return Ok(SyncReport::default());
        }
        if !response.status().is_success() {
            anyhow::bail!("web-embed feed returned HTTP {}", response.status());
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

        let configured = FeedFormat::parse(&feed.feed_format)?;
        let mut format = configured;
        let mut splitter = ItemSplitter::new();
        let mut items: Vec<UpsertProduct> = Vec::new();
        let mut received: usize = 0;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = futures::StreamExt::next(&mut stream).await {
            let chunk = chunk.context("read a web-embed feed chunk")?;
            received = received.saturating_add(chunk.len());
            if received > MAX_CATALOG_FEED_BYTES {
                anyhow::bail!("web-embed feed exceeds the {MAX_CATALOG_FEED_BYTES}-byte limit");
            }
            if format == FeedFormat::Auto {
                format = FeedFormat::detect(configured, &String::from_utf8_lossy(&chunk));
                tracing::debug!(
                    format = format.as_str(),
                    shop_id = shop.id,
                    "detected feed format"
                );
            }
            for fragment in splitter.try_push(&chunk)? {
                let item = match parse_item(&fragment) {
                    Ok(Some(item)) => item,
                    Ok(None) => continue,
                    Err(error) => {
                        tracing::warn!(
                            shop_id = shop.id,
                            %error,
                            "skipping a malformed web-embed feed item"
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
                    // A generic merchant feed is never Omnibus-verified.
                    was_price_minor: None,
                    currency: shop.currency.trim().to_uppercase(),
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
    fn availability_maps_to_a_stock_state() {
        assert!(availability_is_in_stock("in_stock"));
        assert!(availability_is_in_stock("in stock"));
        assert!(availability_is_in_stock(" In_Stock "));
        for raw in ["out_of_stock", "preorder", "backorder", "discontinued", ""] {
            assert!(!availability_is_in_stock(raw), "{raw}");
        }
    }

    #[test]
    fn prices_parse_without_floats_even_with_a_currency_suffix() {
        assert_eq!(parse_feed_price("1299.00 CZK").ok(), Some(129_900));
        assert_eq!(parse_feed_price("1299,90").ok(), Some(129_990));
        assert_eq!(parse_feed_price("1 299,50 EUR").ok(), Some(129_950));
        assert!(parse_feed_price("  ").is_err());
        assert!(parse_feed_price("free").is_err());
    }

    #[test]
    fn a_sold_out_item_is_parsed_and_never_gains_a_was_price() {
        let fragment = br#"<item>
            <g:id>SKU-991</g:id>
            <title>Trail Boots &amp; laces</title>
            <link>https://shop.example.cz/p/sku-991</link>
            <g:image_link>https://cdn.shop.example.cz/sku-991.jpg</g:image_link>
            <g:price>1299.00 CZK</g:price>
            <g:sale_price>999.00 CZK</g:sale_price>
            <g:availability>out_of_stock</g:availability>
        </item>"#;
        let item = parse_item(fragment).expect("parse").expect("item");
        assert_eq!(item.ext_id, "SKU-991");
        assert_eq!(item.title, "Trail Boots & laces");
        assert_eq!(item.price_minor, 129_900);
        assert!(!item.in_stock);
        assert_eq!(
            item.image_url.as_deref(),
            Some("https://cdn.shop.example.cz/sku-991.jpg")
        );
    }

    #[test]
    fn atom_entries_work_too() {
        let fragment = br#"<entry>
            <g:id>SKU-2</g:id><title>Leash</title>
            <link>https://shop.example.cz/p/sku-2</link>
            <g:price>199.00 CZK</g:price>
            <g:availability>in_stock</g:availability>
        </entry>"#;
        let item = parse_item(fragment).expect("parse").expect("item");
        assert_eq!(item.ext_id, "SKU-2");
        assert_eq!(item.price_minor, 19_900);
        assert!(item.in_stock);
        assert!(item.image_url.is_none());
    }

    #[test]
    fn unsafe_or_incomplete_items_are_rejected() {
        let unsafe_url = br#"<item><g:id>X</g:id><link>javascript:alert(1)</link>
            <g:price>10.00</g:price></item>"#;
        assert!(parse_item(unsafe_url).is_err());

        let plain_http = br#"<item><g:id>X</g:id><link>http://shop.example.cz/p</link>
            <g:price>10.00</g:price></item>"#;
        assert!(parse_item(plain_http).is_err());

        let no_id = br#"<item><link>https://shop.example.cz/p</link>
            <g:price>10.00</g:price></item>"#;
        assert!(parse_item(no_id).expect("parse").is_none());

        let no_price = br#"<item><g:id>X</g:id><link>https://shop.example.cz/p</link></item>"#;
        assert!(parse_item(no_price).expect("parse").is_none());
    }

    #[test]
    fn the_splitter_holds_one_item_at_a_time() {
        let mut splitter = ItemSplitter::new();
        assert!(splitter.push(b"<rss><channel>").is_empty());
        let done = splitter.push(b"<item><g:id>a</g:id></item><item><g:id>b</g:id></item>");
        assert_eq!(done.len(), 2);
        assert!(String::from_utf8_lossy(&done[1]).contains("<g:id>b</g:id>"));
        assert_eq!(splitter.remainder_len(), 0);

        assert!(splitter.push(b"<item><g:id>c</g").is_empty());
        assert_eq!(splitter.push(b":id></item></channel></rss>").len(), 1);
    }

    #[test]
    fn heureka_items_stream_with_delivery_date_stock_and_no_was_price() {
        let mut splitter = ItemSplitter::new();
        let feed = br#"<SHOP>
            <SHOPITEM>
                <ITEM_ID>H-1</ITEM_ID>
                <PRODUCTNAME>Trail Boots</PRODUCTNAME>
                <URL>https://shop.example.cz/p/h-1</URL>
                <IMGURL>https://cdn.shop.example.cz/h-1.jpg</IMGURL>
                <PRICE_VAT>1 299,50</PRICE_VAT>
                <SALE_PRICE>999,00</SALE_PRICE>
                <DELIVERY_DATE>0</DELIVERY_DATE>
            </SHOPITEM>
            <SHOPITEM>
                <ITEM_ID>H-2</ITEM_ID>
                <PRODUCT>Winter Jacket</PRODUCT>
                <URL>https://shop.example.cz/p/h-2</URL>
                <PRICE_VAT>2499,00</PRICE_VAT>
                <DELIVERY_DATE>3</DELIVERY_DATE>
            </SHOPITEM>
        </SHOP>"#;
        let fragments = splitter.push(feed);
        assert_eq!(
            fragments.len(),
            2,
            "the splitter streams <SHOPITEM> one at a time"
        );

        let first = parse_item(&fragments[0]).expect("parse").expect("H-1");
        assert_eq!(first.ext_id, "H-1");
        assert_eq!(first.title, "Trail Boots");
        assert_eq!(first.price_minor, 129_950);
        assert!(first.in_stock, "DELIVERY_DATE 0 means in stock");
        assert_eq!(
            first.image_url.as_deref(),
            Some("https://cdn.shop.example.cz/h-1.jpg")
        );

        let second = parse_item(&fragments[1]).expect("parse").expect("H-2");
        assert_eq!(second.ext_id, "H-2");
        assert_eq!(second.title, "Winter Jacket", "<PRODUCT> is the name");
        assert_eq!(second.price_minor, 249_900);
        assert!(!second.in_stock, "DELIVERY_DATE 3 means out of stock");
    }

    #[test]
    fn zbozi_items_keep_https_and_skip_plain_http() {
        let mut splitter = ItemSplitter::new();
        let feed = br#"<SHOP>
            <SHOPITEM><ITEM_ID>Z-1</ITEM_ID><PRODUCTNAME>Leash</PRODUCTNAME>
                <URL>https://shop.example.cz/p/z-1</URL><PRICE_VAT>199,00</PRICE_VAT>
                <DELIVERY_DATE>0</DELIVERY_DATE></SHOPITEM>
            <SHOPITEM><ITEM_ID>Z-2</ITEM_ID><PRODUCTNAME>Bowl</PRODUCTNAME>
                <URL>http://shop.example.cz/p/z-2</URL><PRICE_VAT>99,00</PRICE_VAT>
                <DELIVERY_DATE>0</DELIVERY_DATE></SHOPITEM>
        </SHOP>"#;
        let fragments = splitter.push(feed);
        assert_eq!(fragments.len(), 2);

        let kept = parse_item(&fragments[0]).expect("parse").expect("Z-1");
        assert_eq!(kept.ext_id, "Z-1");
        assert_eq!(kept.price_minor, 19_900);
        assert_eq!(kept.url, "https://shop.example.cz/p/z-1");

        assert!(
            parse_item(&fragments[1]).is_err(),
            "a plain http:// item is rejected, never silently downgraded"
        );
    }

    #[test]
    fn feed_formats_parse_and_auto_detect_from_the_document() {
        assert_eq!(FeedFormat::parse("auto").ok(), Some(FeedFormat::Auto));
        assert_eq!(FeedFormat::parse("heureka").ok(), Some(FeedFormat::Heureka));
        assert_eq!(FeedFormat::parse("ZBOZI").ok(), Some(FeedFormat::Zbozi));
        assert_eq!(
            FeedFormat::parse("google_merchant").ok(),
            Some(FeedFormat::GoogleMerchant)
        );
        assert!(FeedFormat::parse("magento").is_err());
        assert_eq!(FeedFormat::Heureka.as_str(), "heureka");

        assert_eq!(
            FeedFormat::detect(FeedFormat::Auto, "<SHOP><SHOPITEM>"),
            FeedFormat::Heureka
        );
        assert_eq!(
            FeedFormat::detect(FeedFormat::Auto, "<?xml?><rss><channel>"),
            FeedFormat::GoogleMerchant
        );
        assert_eq!(
            FeedFormat::detect(FeedFormat::Auto, "<?xml?><feed>"),
            FeedFormat::GoogleMerchant
        );
        // An explicitly registered format always wins over sniffing.
        assert_eq!(
            FeedFormat::detect(FeedFormat::Zbozi, "<rss><channel>"),
            FeedFormat::Zbozi
        );
    }

    #[test]
    fn the_google_merchant_dialect_still_parses() {
        let fragment = br#"<item><g:id>SKU-9</g:id><title>Lead</title>
            <link>https://shop.example.cz/p/sku-9</link>
            <g:price>89.90 CZK</g:price>
            <g:availability>in_stock</g:availability></item>"#;
        let item = parse_item(fragment).expect("parse").expect("item");
        assert_eq!(item.price_minor, 8_990);
        assert!(item.in_stock);
    }

    #[tokio::test]
    async fn feed_urls_resolve_once_and_forbidden_targets_are_refused() {
        // Public addresses resolve cleanly.
        let target = resolve_feed_target("https://93.184.216.34/feed.xml")
            .await
            .expect("public address resolves");
        assert_eq!(target.host, "93.184.216.34");

        // Forbidden addresses (metadata, private, loopback) are refused.
        for raw in [
            "https://169.254.169.254/latest/meta-data",
            "https://10.0.0.1/feed.xml",
            "https://127.0.0.1/feed.xml",
            "https://192.168.1.1/feed.xml",
        ] {
            let error = resolve_feed_target(raw)
                .await
                .expect_err("forbidden targets are refused");
            assert!(format!("{error}").contains("forbidden"), "{raw}: {error}");
        }

        // Credentials in a feed URL are refused.
        assert!(
            resolve_feed_target("https://user:pass@feeds.example.cz/a.xml")
                .await
                .is_err()
        );

        // Non-https schemes are refused (without the loopback override).
        assert!(resolve_feed_target("http://93.184.216.34/feed.xml")
            .await
            .is_err());
        assert!(resolve_feed_target("javascript:alert(1)").await.is_err());
    }

    #[test]
    fn an_unterminated_item_is_refused_at_the_fragment_cap() {
        let mut splitter = ItemSplitter::new();
        let mut oversized = b"<item><g:id>a</g:id>".to_vec();
        oversized.resize(MAX_ITEM_FRAGMENT_BYTES + 4096, b'x');
        let error = splitter
            .try_push(&oversized)
            .expect_err("an unterminated 300 KiB item must be refused");
        assert!(
            format!("{error}").contains("byte limit"),
            "the error names the fragment cap: {error}"
        );
        assert!(format!("{error}").contains(&MAX_ITEM_FRAGMENT_BYTES.to_string()));

        // A fragment exactly at the cap is still accepted.
        let mut splitter = ItemSplitter::new();
        let mut chunk = b"<item><g:id>a</g:id>".to_vec();
        chunk.resize(MAX_ITEM_FRAGMENT_BYTES, b'x');
        assert!(
            splitter.try_push(&chunk).is_ok(),
            "a fragment exactly at the cap is still accepted"
        );
    }

    #[test]
    fn try_push_enforces_tag_boundaries_so_plural_wrappers_do_not_open_items() {
        let mut splitter = ItemSplitter::new();
        let done = splitter
            .try_push(b"<items><item><g:id>a</g:id></item></items>")
            .expect("wrapper ignored");
        assert_eq!(done.len(), 1, "<items> is a wrapper, not an item");
        assert!(!String::from_utf8_lossy(&done[0]).contains("<items>"));

        let mut splitter = ItemSplitter::new();
        let done = splitter
            .try_push(b"<itemCount>3</itemCount><item>a</item>")
            .expect("attribute-free item");
        assert_eq!(done.len(), 1);
        assert!(String::from_utf8_lossy(&done[0]).starts_with("<item>"));
    }

    #[test]
    fn try_push_streams_multiple_items_and_handles_chunk_boundaries() {
        let mut splitter = ItemSplitter::new();
        assert!(splitter
            .try_push(b"<rss><channel>")
            .expect("header")
            .is_empty());
        let done = splitter
            .try_push(b"<item><g:id>a</g:id></item><item><g:id>b</g:id></item>")
            .expect("two items");
        assert_eq!(done.len(), 2);
        assert_eq!(splitter.remainder_len(), 0);

        // A chunk boundary in the middle of a tag still produces one complete fragment.
        let mut splitter = ItemSplitter::new();
        assert!(splitter
            .try_push(b"<item><g:id>c</g")
            .expect("split tag")
            .is_empty());
        let done = splitter
            .try_push(b":id></item></channel></rss>")
            .expect("completes");
        assert_eq!(done.len(), 1);
    }

    #[test]
    fn one_bad_sku_does_not_abort_the_batch() {
        // Simulates the per-item resilience in `sync`: a fragment that fails `parse_item`
        // is skipped, not propagated.
        let fragments: Vec<&[u8]> = vec![
            br#"<item><g:id>OK-1</g:id><link>https://shop.example.cz/p/ok-1</link><g:price>10.00</g:price></item>"#,
            br#"<item><g:id>BAD</g:id><link>http://shop.example.cz/p/bad</link><g:price>10.00</g:price></item>"#,
            br#"<item><g:id>OK-2</g:id><link>https://shop.example.cz/p/ok-2</link><g:price>20.00</g:price></item>"#,
        ];

        let mut parsed = Vec::new();
        for fragment in &fragments {
            match parse_item(fragment) {
                Ok(Some(item)) => parsed.push(item.ext_id),
                Ok(None) => {}
                Err(_) => continue, // the sync loop logs and continues
            }
        }
        assert_eq!(parsed, vec!["OK-1".to_string(), "OK-2".to_string()]);
    }
}
