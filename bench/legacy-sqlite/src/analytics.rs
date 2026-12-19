use rand::Rng;
use rusqlite::{params, Connection};
use std::time::Instant;
fn main() {
    let p = "/tmp/abench.db";
    let _ = std::fs::remove_file(p);
    let mut c = Connection::open(p).unwrap();
    c.execute_batch("PRAGMA journal_mode=WAL;PRAGMA synchronous=NORMAL;PRAGMA cache_size=-64000;
   CREATE TABLE daily(shop_id INTEGER,carousel_id INTEGER,slide_id INTEGER,product_id TEXT,day INTEGER,device TEXT,page TEXT,loads INTEGER,views INTEGER,clicks INTEGER,
   PRIMARY KEY(shop_id,day,carousel_id,slide_id,product_id,device,page)) WITHOUT ROWID;").unwrap();
    let mut r = rand::thread_rng();
    let shops = 200;
    let days = 365;
    // per shop per day: 3 banner carousels x 4 slides x 2 dev x 2 pages = 48 rows; 3 product carousels x 12 products x 2 dev x 3 pages = 216 -> ~264 rows
    let t = Instant::now();
    let mut n = 0u64;
    let tx = c.transaction().unwrap();
    {
        let mut st = tx
            .prepare("INSERT INTO daily VALUES(?,?,?,?,?,?,?,?,?,?)")
            .unwrap();
        for s in 0..shops {
            for d in 0..days {
                for car in 0..3 {
                    for sl in 0..4 {
                        for dev in ["m", "d"] {
                            for pg in ["home", "category"] {
                                st.execute(params![
                                    s,
                                    car,
                                    sl,
                                    "",
                                    d,
                                    dev,
                                    pg,
                                    r.gen_range(0..900),
                                    r.gen_range(0..600),
                                    r.gen_range(0..20)
                                ])
                                .unwrap();
                                n += 1;
                            }
                        }
                    }
                }
                for car in 3..6 {
                    for pr in 0..12 {
                        for dev in ["m", "d"] {
                            for pg in ["home", "category", "product"] {
                                st.execute(params![
                                    s,
                                    car,
                                    0,
                                    format!("SKU-{}", pr + car * 100),
                                    d,
                                    dev,
                                    pg,
                                    r.gen_range(0..300),
                                    r.gen_range(0..200),
                                    r.gen_range(0..8)
                                ])
                                .unwrap();
                                n += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    tx.commit().unwrap();
    println!(
        "rows {} ({} shops x {} days), insert {:.1}s, size {:.0} MB",
        n,
        shops,
        days,
        t.elapsed().as_secs_f64(),
        std::fs::metadata(p).unwrap().len() as f64 / 1e6
            + std::fs::metadata(format!("{p}-wal"))
                .map(|m| m.len() as f64 / 1e6)
                .unwrap_or(0.0)
    );
    let q = |c: &Connection, name: &str, sql: &str| {
        let mut st = c.prepare(sql).unwrap();
        let t = Instant::now();
        let k = 200;
        let mut rows = 0;
        for i in 0..k {
            rows = st
                .query_map(params![i % shops], |_| Ok(()))
                .unwrap()
                .count();
        }
        println!(
            "{:<55} {:>6.2} ms  ({} rows)",
            name,
            t.elapsed().as_secs_f64() * 1000.0 / k as f64,
            rows
        );
    };
    q(&c,"Overview: 30 days, totals per carousel","SELECT carousel_id,SUM(loads),SUM(views),SUM(clicks) FROM daily WHERE shop_id=? AND day BETWEEN 335 AND 364 GROUP BY carousel_id");
    q(&c,"Trend chart: 90 days, per day","SELECT day,SUM(views),SUM(clicks) FROM daily WHERE shop_id=? AND day BETWEEN 275 AND 364 GROUP BY day");
    q(&c,"Mobile vs desktop, 30 days, per carousel","SELECT carousel_id,device,SUM(views),SUM(clicks) FROM daily WHERE shop_id=? AND day BETWEEN 335 AND 364 GROUP BY carousel_id,device");
    q(&c,"Top products by clicks, 90 days","SELECT product_id,SUM(clicks) c FROM daily WHERE shop_id=? AND day BETWEEN 275 AND 364 AND product_id<>'' GROUP BY product_id ORDER BY c DESC LIMIT 10");
    q(
        &c,
        "Full year, per month, per carousel",
        "SELECT day/30,carousel_id,SUM(views),SUM(clicks) FROM daily WHERE shop_id=? GROUP BY 1,2",
    );
    q(&c,"This 30d vs previous 30d","SELECT day>=335,SUM(views),SUM(clicks) FROM daily WHERE shop_id=? AND day BETWEEN 305 AND 364 GROUP BY 1");
}
