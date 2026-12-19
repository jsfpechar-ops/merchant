//! Live `CatalogSource` sync against a scripted loopback HTTP server and real Postgres.
//!
//! Run with: `cargo test -p sc-shoptet --test feed_sync -- --ignored`.

use sc_core::{CatalogSource, Platform, Shop, TenantId};
use sc_shoptet::feed::ShoptetCatalogSync;
use sqlx::PgPool;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread::JoinHandle;

fn xml_200(body: &'static str, etag: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nETag: {etag}\r\n\
         Last-Modified: Mon, 05 Jan 2026 00:00:00 GMT\r\nConnection: close\r\n\r\n{body}"
    )
}

fn not_modified() -> String {
    "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_string()
}

const FEED: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<SHOP>
  <SHOPITEM>
    <GUID>7f9c2d10-1b4e-4f8a-9c2a-0193c8a4b211</GUID>
    <CODE>sku-1</CODE>
    <PRODUCTNAME>Trail Boots</PRODUCTNAME>
    <PRICE_VAT>1 299,50</PRICE_VAT>
    <STANDARD_PRICE>1 599,00</STANDARD_PRICE>
    <URL>https://shop.example.cz/p/sku-1</URL>
    <IMGURL>https://cdn.shop.example.cz/sku-1.jpg</IMGURL>
    <AVAILABILITY>in stock</AVAILABILITY>
  </SHOPITEM>
  <SHOPITEM>
    <CODE>sku-2|variant-XL</CODE>
    <PRODUCTNAME>Rain Jacket</PRODUCTNAME>
    <PRICE_VAT>899.00</PRICE_VAT>
    <LOWEST_PRICE_30D>1099.00</LOWEST_PRICE_30D>
    <URL>https://shop.example.cz/p/sku-2</URL>
    <AVAILABILITY>out_of_stock</AVAILABILITY>
  </SHOPITEM>
</SHOP>"#;

/// The `stock:soldOut` webhook for the first item carries this GUID, so `products.ext_id` has to be
/// the GUID and not the merchant's `<CODE>`.
const BOOTS_GUID: &str = "7f9c2d10-1b4e-4f8a-9c2a-0193c8a4b211";

fn spawn_server(responses: Vec<String>) -> (u16, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let handle = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for response in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buffer = [0u8; 4096];
            let read = stream.read(&mut buffer).unwrap_or(0);
            requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
        requests
    });
    (port, handle)
}

async fn seeded_shop(pool: &PgPool) -> (TenantId, Shop) {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tenant_id: i64 =
        sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id")
            .bind(format!("feed-{suffix}"))
            .fetch_one(pool)
            .await
            .expect("seed org");
    let tenant = TenantId(tenant_id);

    let shop_id: i64 = {
        let mut tx = sc_db::begin_tenant_tx(pool, tenant)
            .await
            .expect("tenant tx");
        let id = sqlx::query_scalar(
            "INSERT INTO shops (tenant_id, platform, external_id, time_zone, currency) \
             VALUES ($1, 'shoptet', $2, 'Europe/Prague', 'CZK') RETURNING id",
        )
        .bind(tenant_id)
        .bind(format!("eshop-{suffix}"))
        .fetch_one(&mut *tx)
        .await
        .expect("seed shop");
        tx.commit().await.expect("commit shop");
        id
    };

    // `catalog_feeds.feed_url` only accepts `https://`; the loopback fixture is reached through
    // `ShoptetCatalogSync::fetching`, never through the stored URL.
    let feed_url = format!("https://feeds.example.cz/{suffix}.xml");
    let mut tx = sc_db::begin_tenant_tx(pool, tenant)
        .await
        .expect("tenant tx");
    sqlx::query(
        "INSERT INTO catalog_feeds (shop_id, tenant_id, feed_url, lang) VALUES ($1, $2, $3, 'cs')",
    )
    .bind(shop_id)
    .bind(tenant_id)
    .bind(&feed_url)
    .execute(&mut *tx)
    .await
    .expect("seed feed");
    tx.commit().await.expect("commit feed");

    (
        tenant,
        Shop {
            id: shop_id,
            tenant_id: tenant,
            platform: Platform::Shoptet,
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
}

async fn connect() -> PgPool {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");
    pool
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn a_conditional_get_short_circuits_on_304() {
    let pool = connect().await;
    let (port, server) = spawn_server(vec![xml_200(FEED, "\"v1\""), not_modified()]);
    let (tenant, shop) = seeded_shop(&pool).await;

    let sync = ShoptetCatalogSync::new(pool.clone())
        .expect("client")
        .fetching(format!("http://127.0.0.1:{port}/feed.xml"));
    let first = sync.sync(&shop).await.expect("first sync");
    assert_eq!(first.upserted, 2, "both feed items are stored");

    let second = sync.sync(&shop).await.expect("second sync");
    assert_eq!(second.upserted, 0);
    assert_eq!(second.removed, 0);

    let feed = sc_db::repos::products::get_catalog_feed(&pool, tenant, shop.id)
        .await
        .expect("get feed")
        .expect("feed row");
    assert_eq!(feed.etag.as_deref(), Some("\"v1\""));
    assert!(
        feed.last_synced_at.is_some(),
        "a 304 still records the sync"
    );

    let requests = server.join().expect("server");
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .to_ascii_lowercase()
            .contains("if-none-match: \"v1\""),
        "the second request revalidates with the stored ETag: {}",
        requests[1]
    );
    assert!(requests[1]
        .to_ascii_lowercase()
        .contains("if-modified-since:"));
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn parsed_items_follow_the_eu_omnibus_and_integer_money_rules() {
    let pool = connect().await;
    let (port, server) = spawn_server(vec![xml_200(FEED, "\"v2\"")]);
    let (tenant, shop) = seeded_shop(&pool).await;

    let sync = ShoptetCatalogSync::new(pool.clone())
        .expect("client")
        .fetching(format!("http://127.0.0.1:{port}/feed.xml"));
    let report = sync.sync(&shop).await.expect("sync");
    assert_eq!(report.upserted, 2);
    server.join().expect("server");

    let rows = sc_db::repos::products::list_products(&pool, tenant, shop.id)
        .await
        .expect("list products");
    let boots = rows
        .iter()
        .find(|row| row.ext_id == BOOTS_GUID)
        .expect("the GUID is the product ext_id");
    assert_eq!(boots.price_minor, 129_950);
    assert_eq!(
        boots.was_price_minor, None,
        "a higher `<STANDARD_PRICE>` RRP is never exposed as a was price"
    );
    assert_eq!(boots.currency, "CZK");
    assert!(boots.in_stock);

    let jacket = rows
        .iter()
        .find(|row| row.ext_id == "sku-2|variant-XL")
        .expect("sku-2");
    assert_eq!(jacket.price_minor, 89_900);
    assert_eq!(jacket.was_price_minor, Some(109_900));
    assert!(!jacket.in_stock, "out_of_stock is persisted verbatim");
}
