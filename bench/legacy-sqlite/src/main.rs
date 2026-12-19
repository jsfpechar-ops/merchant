use rand::Rng;
use rusqlite::{params, Connection};
use std::time::Instant;

fn open(p: &str) -> Connection {
    let c = Connection::open(p).unwrap();
    c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=5000; PRAGMA cache_size=-64000;").unwrap();
    c
}

fn main() {
    let dir = std::env::args().nth(1).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let stats_p = format!("{dir}/stats.db");
    let app_p = format!("{dir}/app.db");
    let mut rng = rand::thread_rng();

    // ---- 1. stats flush: 40k counter upserts per minute ----
    let mut s = open(&stats_p);
    s.execute_batch("CREATE TABLE daily(shop INTEGER, slide INTEGER, day INTEGER, views INTEGER, clicks INTEGER, PRIMARY KEY(shop,slide,day)) WITHOUT ROWID;").unwrap();
    // prefill 90 days history for 2000 shops x 20 slides = 3.6M rows
    let t = Instant::now();
    {
        let tx = s.transaction().unwrap();
        {
            let mut st = tx.prepare("INSERT INTO daily VALUES(?,?,?,?,?)").unwrap();
            for shop in 0..2000 {
                for slide in 0..20 {
                    for day in 0..90 {
                        st.execute(params![
                            shop,
                            slide,
                            day,
                            rng.gen_range(0..5000),
                            rng.gen_range(0..100)
                        ])
                        .unwrap();
                    }
                }
            }
        }
        tx.commit().unwrap();
    }
    println!("prefill 3.6M stat rows: {:.1}s", t.elapsed().as_secs_f64());
    let mut flush_ms = vec![];
    for _ in 0..10 {
        let t = Instant::now();
        let tx = s.transaction().unwrap();
        {
            let mut st = tx.prepare("INSERT INTO daily VALUES(?,?,90,?,?) ON CONFLICT(shop,slide,day) DO UPDATE SET views=views+excluded.views, clicks=clicks+excluded.clicks").unwrap();
            for shop in 0..2000 {
                for slide in 0..20 {
                    st.execute(params![
                        shop,
                        slide,
                        rng.gen_range(0..50),
                        rng.gen_range(0..3)
                    ])
                    .unwrap();
                }
            }
        }
        tx.commit().unwrap();
        flush_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    flush_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!(
        "flush 40k upserts (1 tx): median {:.0} ms, max {:.0} ms",
        flush_ms[5], flush_ms[9]
    );

    // dashboard read: one shop, 90 days, grouped by slide
    let t = Instant::now();
    let n = 2000;
    {
        let mut st = s.prepare("SELECT slide, SUM(views), SUM(clicks) FROM daily WHERE shop=? AND day BETWEEN 0 AND 90 GROUP BY slide").unwrap();
        for i in 0..n {
            let rows: Vec<(i64, i64, i64)> = st
                .query_map([i % 2000], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .map(|x| x.unwrap())
                .collect();
            assert!(rows.len() == 20);
        }
    }
    println!(
        "dashboard query (shop, 90d, by slide): {:.2} ms each",
        t.elapsed().as_secs_f64() * 1000.0 / n as f64
    );

    // ---- 2. products: 1M rows, bulk updates ----
    let mut a = open(&app_p);
    a.execute_batch("CREATE TABLE products(shop INTEGER, ext_id TEXT, lang TEXT, title TEXT, url TEXT, image TEXT, price_minor INTEGER, currency TEXT, in_stock INTEGER, updated INTEGER, PRIMARY KEY(shop, ext_id, lang)) WITHOUT ROWID; CREATE INDEX p_stock ON products(shop, in_stock);").unwrap();
    let t = Instant::now();
    {
        let tx = a.transaction().unwrap();
        {
            let mut st = tx
                .prepare("INSERT INTO products VALUES(?,?,?,?,?,?,?,?,?,?)")
                .unwrap();
            for shop in 0..200 {
                for p in 0..5000 {
                    st.execute(params![
                        shop,
                        format!("SKU-{p}"),
                        "cs",
                        format!("Produkt cislo {p} s delsim nazvem pro test"),
                        format!("https://shop{shop}.cz/produkt-{p}/"),
                        format!("https://cdn.myshoptet.com/usr/shop{shop}/img/{p}.jpg"),
                        rng.gen_range(1000..500000),
                        "CZK",
                        rng.gen_range(0..2),
                        0
                    ])
                    .unwrap();
                }
            }
        }
        tx.commit().unwrap();
    }
    println!("insert 1M products: {:.1}s", t.elapsed().as_secs_f64());
    // bulk update burst: 50k products, batches of 1000
    let t = Instant::now();
    for b in 0..50 {
        let tx = a.transaction().unwrap();
        {
            let mut st = tx.prepare("UPDATE products SET price_minor=?, in_stock=?, updated=? WHERE shop=7 AND ext_id=? AND lang='cs'").unwrap();
            for p in 0..1000 {
                let id = (b * 1000 + p) % 5000;
                st.execute(params![
                    rng.gen_range(1000..500000),
                    rng.gen_range(0..2),
                    1,
                    format!("SKU-{id}")
                ])
                .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    let el = t.elapsed().as_secs_f64();
    println!(
        "bulk update 50k products (50 tx): {:.2}s = {:.0} rows/s",
        el,
        50000.0 / el
    );
    // single-row commits (worst case webhook-per-commit)
    let t = Instant::now();
    {
        let mut st = a
            .prepare("UPDATE products SET in_stock=? WHERE shop=9 AND ext_id=? AND lang='cs'")
            .unwrap();
        for p in 0..5000 {
            st.execute(params![rng.gen_range(0..2), format!("SKU-{p}")])
                .unwrap();
        }
    }
    let el = t.elapsed().as_secs_f64();
    println!("single-row commits: {:.0} commits/s", 5000.0 / el);
    // carousel selection: top 12 in-stock products by price for a shop
    let t = Instant::now();
    {
        let mut st = a.prepare("SELECT ext_id,title,price_minor FROM products WHERE shop=? AND in_stock=1 ORDER BY updated DESC, price_minor DESC LIMIT 12").unwrap();
        for i in 0..2000 {
            let v: Vec<String> = st
                .query_map([i % 200], |r| r.get(0))
                .unwrap()
                .map(|x| x.unwrap())
                .collect();
            assert!(v.len() == 12);
        }
    }
    println!(
        "carousel product selection: {:.2} ms each",
        t.elapsed().as_secs_f64() * 1000.0 / 2000.0
    );

    drop(s);
    drop(a);
    let sz = |p: &str| {
        let m = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
            + std::fs::metadata(format!("{p}-wal"))
                .map(|m| m.len())
                .unwrap_or(0);
        m as f64 / 1e6
    };
    println!(
        "size: app.db (1M products) {:.0} MB, stats.db (3.6M rows) {:.0} MB",
        sz(&app_p),
        sz(&stats_p)
    );
}
