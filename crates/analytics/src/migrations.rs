//! Versioned ClickHouse migration runner.

use anyhow::Context;
use clickhouse::Client;

struct Migration {
    version: u32,
    name: &'static str,
    sql: &'static str,
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "0001_events_and_agg_hourly",
        sql: include_str!("../migrations/0001_events_and_agg_hourly.sql"),
    },
    Migration {
        version: 2,
        name: "0002_raw_events_60d_ttl",
        sql: include_str!("../migrations/0002_raw_events_60d_ttl.sql"),
    },
    Migration {
        version: 3,
        name: "0003_attributed_orders_and_agg_ext",
        sql: include_str!("../migrations/0003_attributed_orders_and_agg_ext.sql"),
    },
    Migration {
        version: 4,
        name: "0004_confirmed_clicks_and_sivt",
        sql: include_str!("../migrations/0004_confirmed_clicks_and_sivt.sql"),
    },
    Migration {
        version: 5,
        name: "0005_agg_hourly_merge_safe",
        sql: include_str!("../migrations/0005_agg_hourly_merge_safe.sql"),
    },
    Migration {
        version: 6,
        name: "0006_billing_spend_daily",
        sql: include_str!("../migrations/0006_billing_spend_daily.sql"),
    },
];

/// Splits a migration script into individual ClickHouse DDL statements.
/// ClickHouse HTTP queries execute one statement per request.
fn split_statements(sql: &str) -> Vec<String> {
    sql.split(';')
        .map(|stmt| {
            stmt.lines()
                .filter(|line| !line.trim_start().starts_with("--"))
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .collect()
}

pub async fn run_migrations(client: &Client, database: &str) -> anyhow::Result<()> {
    let safe_db: String = database
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if safe_db.is_empty() || safe_db != database {
        anyhow::bail!("invalid ClickHouse database identifier: {database}");
    }

    // Bootstrap database using the default database context first.
    client
        .clone()
        .with_database("default")
        .query(&format!("CREATE DATABASE IF NOT EXISTS {safe_db}"))
        .execute()
        .await
        .context("create ClickHouse database")?;

    let db_client = client.clone().with_database(&safe_db);

    db_client
        .query(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version UInt32,
                name String,
                applied_at DateTime64(3, 'UTC') DEFAULT now64(3)
            ) ENGINE = ReplacingMergeTree ORDER BY version",
        )
        .execute()
        .await
        .context("create ClickHouse schema_migrations table")?;

    let applied: Vec<u32> = db_client
        .query("SELECT version FROM schema_migrations FINAL ORDER BY version")
        .fetch_all()
        .await
        .context("fetch applied ClickHouse migrations")?;

    for migration in MIGRATIONS {
        if applied.contains(&migration.version) {
            tracing::debug!(
                version = migration.version,
                name = migration.name,
                "skipping applied migration"
            );
            continue;
        }
        tracing::info!(
            version = migration.version,
            name = migration.name,
            "applying ClickHouse migration"
        );
        for stmt in split_statements(migration.sql) {
            db_client
                .query(&stmt)
                .execute()
                .await
                .with_context(|| format!("execute ClickHouse migration {}", migration.name))?;
        }
        db_client
            .query("INSERT INTO schema_migrations (version, name) VALUES (?, ?)")
            .bind(migration.version)
            .bind(migration.name)
            .execute()
            .await
            .with_context(|| format!("record ClickHouse migration {}", migration.name))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sivt_migration_registers_both_overlay_tables() {
        assert_eq!(MIGRATIONS[3].version, 4);
        assert_eq!(MIGRATIONS[3].name, "0004_confirmed_clicks_and_sivt");
        let stmts = split_statements(MIGRATIONS[3].sql);
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].starts_with("CREATE TABLE IF NOT EXISTS confirmed_clicks"));
        assert!(stmts[0].contains("ORDER BY (tenant_id, shop_id, impression_id)"));
        assert!(stmts[1].starts_with("CREATE TABLE IF NOT EXISTS sivt_labels"));
        assert!(stmts[1].contains("ENGINE = ReplacingMergeTree(labelled_at)"));
        assert!(stmts[1].contains("ORDER BY (tenant_id, shop_id, event_id)"));
    }

    #[test]
    fn migration_splits_into_three_ddl_statements() {
        let stmts = split_statements(MIGRATIONS[0].sql);
        assert_eq!(stmts.len(), 3);
        assert!(stmts[0].starts_with("CREATE TABLE IF NOT EXISTS events"));
        assert!(stmts[1].starts_with("CREATE TABLE IF NOT EXISTS agg_hourly"));
        assert!(stmts[2].starts_with("CREATE MATERIALIZED VIEW IF NOT EXISTS agg_hourly_mv"));
    }

    #[test]
    fn attribution_migration_registers_the_replacing_merge_tree_table() {
        assert_eq!(MIGRATIONS.len(), 6);
        assert_eq!(MIGRATIONS[2].version, 3);
        assert_eq!(MIGRATIONS[2].name, "0003_attributed_orders_and_agg_ext");
        let stmts = split_statements(MIGRATIONS[2].sql);
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].starts_with("CREATE TABLE IF NOT EXISTS attributed_orders"));
        assert!(stmts[0].contains("ENGINE = ReplacingMergeTree(version)"));
        assert!(stmts[0].contains("ORDER BY (tenant_id, shop_id, order_id, model)"));
        assert!(stmts[1].starts_with("ALTER TABLE agg_hourly"));
        assert!(stmts[1].contains("requests UInt64"));
        assert!(stmts[1].contains("sdk_errors UInt64"));
        assert!(stmts[1].contains("traffic_class LowCardinality(String)"));
    }

    #[test]
    fn ttl_migration_registers_60_day_raw_events_retention() {
        assert_eq!(MIGRATIONS.len(), 6);
        assert_eq!(MIGRATIONS[1].version, 2);
        let stmts = split_statements(MIGRATIONS[1].sql);
        assert_eq!(stmts.len(), 1);
        assert!(stmts[0].starts_with("ALTER TABLE events"));
        assert!(stmts[0].contains("INTERVAL 60 DAY DELETE"));
    }

    #[test]
    fn billing_spend_migration_registers_the_versioned_campaign_day_table() {
        assert_eq!(MIGRATIONS.len(), 6);
        assert_eq!(MIGRATIONS[5].version, 6);
        assert_eq!(MIGRATIONS[5].name, "0006_billing_spend_daily");
        let stmts = split_statements(MIGRATIONS[5].sql);
        assert_eq!(stmts.len(), 1);
        assert!(stmts[0].starts_with("CREATE TABLE IF NOT EXISTS billing_spend_daily"));
        assert!(stmts[0].contains("ENGINE = ReplacingMergeTree(version)"));
        assert!(stmts[0].contains("net_spend_minor Int64"));
        assert!(stmts[0].contains("ORDER BY (tenant_id, shop_id, campaign_id, billing_day)"));
    }

    #[test]
    fn the_merge_safe_migration_sums_requests_and_sdk_errors() {
        assert_eq!(MIGRATIONS[4].version, 5);
        assert_eq!(MIGRATIONS[4].name, "0005_agg_hourly_merge_safe");
        let stmts = split_statements(MIGRATIONS[4].sql);
        assert_eq!(stmts.len(), 3);
        assert!(stmts[0].starts_with("DROP VIEW IF EXISTS agg_hourly_mv"));
        assert!(stmts[1].starts_with("ALTER TABLE agg_hourly"));
        assert!(stmts[1]
            .contains("MODIFY COLUMN requests SimpleAggregateFunction(sum, UInt64) DEFAULT 0"));
        assert!(stmts[1]
            .contains("MODIFY COLUMN sdk_errors SimpleAggregateFunction(sum, UInt64) DEFAULT 0"));
        assert!(stmts[2].starts_with("CREATE MATERIALIZED VIEW IF NOT EXISTS agg_hourly_mv"));
        assert!(stmts[2].contains("toUInt8(traffic_class != 'valid') AS ivt"));
        assert!(stmts[2].contains("sum(toUInt64(event_type = 'request')) AS requests"));
        assert!(stmts[2].contains("sum(toUInt64(event_type = 'error')) AS sdk_errors"));
        assert!(
            !stmts[2].contains("traffic_class AS traffic_class"),
            "traffic_class is absent from agg_hourly's ORDER BY key, so the view must not populate it"
        );
    }
}
