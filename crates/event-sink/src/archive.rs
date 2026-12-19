//! Hourly Zstd-compressed Parquet archive writer (`./data/archive/YYYY/MM/DD/HH/<batch>.parquet`).
//!
//! Enables full ClickHouse rebuild by replaying the raw archive (`docs/ARCHITECTURE.md` §13).

use anyhow::Context;
use arrow::array::{
    ArrayRef, BooleanBuilder, Float32Builder, Int64Builder, StringBuilder,
    TimestampMillisecondArray, UInt16Builder, UInt32Builder, UInt64Builder, UInt8Builder,
};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use arrow::record_batch::RecordBatch;
use chrono::{DateTime, Datelike, Timelike, Utc};
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;
use sc_core::event::Event;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use uuid::Uuid;

const PARQUET_EXTENSION: &str = "parquet";
const PARQUET_TMP_SUFFIX: &str = ".parquet.tmp";
const STALE_TMP_MAX_AGE: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone)]
pub struct LocalParquetArchiver {
    root: PathBuf,
}

impl LocalParquetArchiver {
    pub fn new(root: PathBuf) -> anyhow::Result<Self> {
        fs::create_dir_all(&root)
            .with_context(|| format!("create archive dir {}", root.display()))?;
        Ok(Self { root })
    }

    /// Groups events by UTC hour bucket and writes one atomic Parquet file per hour bucket.
    pub fn write_events(&self, events: &[Event]) -> anyhow::Result<Vec<PathBuf>> {
        if events.is_empty() {
            return Ok(Vec::new());
        }

        let mut by_hour: BTreeMap<(i32, u32, u32, u32), Vec<&Event>> = BTreeMap::new();
        for ev in events {
            let t = ev.event_time;
            by_hour
                .entry((t.year(), t.month(), t.day(), t.hour()))
                .or_default()
                .push(ev);
        }

        let mut written = Vec::with_capacity(by_hour.len());
        for ((y, m, d, h), bucket) in by_hour {
            let dir = self
                .root
                .join(format!("{y:04}"))
                .join(format!("{m:02}"))
                .join(format!("{d:02}"))
                .join(format!("{h:02}"));
            fs::create_dir_all(&dir)
                .with_context(|| format!("create hourly archive dir {}", dir.display()))?;

            let id = Uuid::now_v7();
            let tmp_path = dir.join(format!("events-{id}{PARQUET_TMP_SUFFIX}"));
            let final_path = dir.join(format!("events-{id}.{PARQUET_EXTENSION}"));

            if let Err(err) = write_parquet_file(&tmp_path, &bucket) {
                let _ = fs::remove_file(&tmp_path);
                return Err(err);
            }
            fs::rename(&tmp_path, &final_path)
                .with_context(|| format!("publish parquet archive {}", final_path.display()))?;
            written.push(final_path);
        }

        Ok(written)
    }

    /// Deletes closed `.parquet` files older than `max_age` and prunes empty hour directories.
    pub fn prune_older_than(&self, max_age: Duration) -> anyhow::Result<u64> {
        self.prune_older_than_at(max_age, SystemTime::now())
    }

    fn prune_older_than_at(&self, max_age: Duration, now: SystemTime) -> anyhow::Result<u64> {
        if !self.root.exists() {
            return Ok(0);
        }
        prune_dir_recursive(&self.root, &self.root, max_age, now)
    }
}

fn prune_dir_recursive(
    root: &Path,
    dir: &Path,
    max_age: Duration,
    now: SystemTime,
) -> anyhow::Result<u64> {
    let mut deleted = 0u64;
    let entries =
        fs::read_dir(dir).with_context(|| format!("read archive directory {}", dir.display()))?;

    for entry in entries {
        let entry =
            entry.with_context(|| format!("iterate archive directory {}", dir.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("stat archive entry {}", path.display()))?;

        if file_type.is_dir() {
            deleted += prune_dir_recursive(root, &path, max_age, now)?;
        } else if file_type.is_file() {
            let is_closed_parquet =
                path.extension().and_then(|s| s.to_str()) == Some(PARQUET_EXTENSION);
            let is_crashed_tmp = path
                .file_name()
                .map(|name| name.to_string_lossy().ends_with(PARQUET_TMP_SUFFIX))
                .unwrap_or(false);
            // Crash leftovers get a fixed short window so a write in progress is never deleted.
            let retention = if is_closed_parquet {
                Some(max_age)
            } else if is_crashed_tmp {
                Some(STALE_TMP_MAX_AGE)
            } else {
                None
            };
            let Some(retention) = retention else {
                continue;
            };

            let modified = entry
                .metadata()
                .with_context(|| format!("read metadata for {}", path.display()))?
                .modified()
                .with_context(|| format!("read mtime for {}", path.display()))?;
            if let Ok(age) = now.duration_since(modified) {
                if age > retention {
                    fs::remove_file(&path)
                        .with_context(|| format!("remove expired archive {}", path.display()))?;
                    deleted += 1;
                }
            }
        }
    }

    if dir != root {
        let mut remaining = fs::read_dir(dir)
            .with_context(|| format!("re-read archive directory {}", dir.display()))?;
        if remaining.next().is_none() {
            let _ = fs::remove_dir(dir);
        }
    }

    Ok(deleted)
}

fn event_schema() -> Arc<Schema> {
    let utc = Some(Arc::from("UTC"));
    Arc::new(Schema::new(vec![
        Field::new("event_id", DataType::Utf8, false),
        Field::new(
            "event_time",
            DataType::Timestamp(TimeUnit::Millisecond, utc.clone()),
            false,
        ),
        Field::new(
            "client_time",
            DataType::Timestamp(TimeUnit::Millisecond, utc),
            false,
        ),
        Field::new("tenant_id", DataType::UInt64, false),
        Field::new("shop_id", DataType::UInt64, false),
        Field::new("event_type", DataType::Utf8, false),
        Field::new("placement_id", DataType::UInt64, false),
        Field::new("format", DataType::Utf8, false),
        Field::new("campaign_id", DataType::UInt64, false),
        Field::new("line_item_id", DataType::UInt64, false),
        Field::new("creative_id", DataType::UInt64, false),
        Field::new("sponsor_id", DataType::UInt64, false),
        Field::new("product_id", DataType::Utf8, false),
        Field::new("slot_index", DataType::UInt8, false),
        Field::new("impression_id", DataType::Utf8, false),
        Field::new("page_type", DataType::Utf8, false),
        Field::new("page_path", DataType::Utf8, false),
        Field::new("device_class", DataType::Utf8, false),
        Field::new("viewport_w", DataType::UInt16, false),
        Field::new("country", DataType::Utf8, false),
        Field::new("traffic_source", DataType::Utf8, false),
        Field::new("consent_state", DataType::Utf8, false),
        Field::new("gdpr_applies", DataType::Utf8, false),
        Field::new("consent_string_status", DataType::Utf8, false),
        Field::new("cmp_id", DataType::UInt16, false),
        Field::new("personal_data_allowed", DataType::Boolean, false),
        Field::new("visitor_id", DataType::Utf8, true),
        Field::new("session_id", DataType::Utf8, true),
        Field::new("ivt_flags", DataType::UInt32, false),
        Field::new("traffic_class", DataType::Utf8, false),
        Field::new("decision_source", DataType::Utf8, false),
        Field::new("order_id", DataType::Utf8, false),
        Field::new("revenue_minor", DataType::Int64, false),
        Field::new("currency", DataType::Utf8, false),
        Field::new("verified", DataType::Boolean, false),
        Field::new("sdk_version", DataType::Utf8, false),
        Field::new("setup_version", DataType::UInt64, false),
        Field::new("creative_hash", DataType::Utf8, false),
        Field::new("propensity", DataType::Float32, false),
    ]))
}

fn to_millis(ts: DateTime<Utc>) -> i64 {
    ts.timestamp_millis()
}

fn write_parquet_file(path: &Path, events: &[&Event]) -> anyhow::Result<()> {
    let n = events.len();
    let mut event_id = StringBuilder::with_capacity(n, n * 36);
    let mut event_time = Vec::with_capacity(n);
    let mut client_time = Vec::with_capacity(n);
    let mut tenant_id = UInt64Builder::with_capacity(n);
    let mut shop_id = UInt64Builder::with_capacity(n);
    let mut event_type = StringBuilder::with_capacity(n, n * 12);
    let mut placement_id = UInt64Builder::with_capacity(n);
    let mut format = StringBuilder::with_capacity(n, n * 16);
    let mut campaign_id = UInt64Builder::with_capacity(n);
    let mut line_item_id = UInt64Builder::with_capacity(n);
    let mut creative_id = UInt64Builder::with_capacity(n);
    let mut sponsor_id = UInt64Builder::with_capacity(n);
    let mut product_id = StringBuilder::with_capacity(n, n * 16);
    let mut slot_index = UInt8Builder::with_capacity(n);
    let mut impression_id = StringBuilder::with_capacity(n, n * 36);
    let mut page_type = StringBuilder::with_capacity(n, n * 12);
    let mut page_path = StringBuilder::with_capacity(n, n * 32);
    let mut device_class = StringBuilder::with_capacity(n, n * 10);
    let mut viewport_w = UInt16Builder::with_capacity(n);
    let mut country = StringBuilder::with_capacity(n, n * 2);
    let mut traffic_source = StringBuilder::with_capacity(n, n * 16);
    let mut consent_state = StringBuilder::with_capacity(n, n * 12);
    let mut gdpr_applies = StringBuilder::with_capacity(n, n * 8);
    let mut consent_string_status = StringBuilder::with_capacity(n, n * 10);
    let mut cmp_id = UInt16Builder::with_capacity(n);
    let mut personal_data_allowed = BooleanBuilder::with_capacity(n);
    let mut visitor_id = StringBuilder::with_capacity(n, n * 36);
    let mut session_id = StringBuilder::with_capacity(n, n * 36);
    let mut ivt_flags = UInt32Builder::with_capacity(n);
    let mut traffic_class = StringBuilder::with_capacity(n, n * 8);
    let mut decision_source = StringBuilder::with_capacity(n, n * 10);
    let mut order_id = StringBuilder::with_capacity(n, n * 16);
    let mut revenue_minor = Int64Builder::with_capacity(n);
    let mut currency = StringBuilder::with_capacity(n, n * 3);
    let mut verified = BooleanBuilder::with_capacity(n);
    let mut sdk_version = StringBuilder::with_capacity(n, n * 8);
    let mut setup_version = UInt64Builder::with_capacity(n);
    let mut creative_hash = StringBuilder::with_capacity(n, n * 16);
    let mut propensity = Float32Builder::with_capacity(n);

    for ev in events {
        event_id.append_value(ev.event_id.to_string());
        event_time.push(to_millis(ev.event_time));
        client_time.push(to_millis(ev.client_time));
        tenant_id.append_value(ev.tenant_id);
        shop_id.append_value(ev.shop_id);
        event_type.append_value(ev.event_type.as_str());
        placement_id.append_value(ev.placement_id);
        format.append_value(ev.format.as_str());
        campaign_id.append_value(ev.campaign_id);
        line_item_id.append_value(ev.line_item_id);
        creative_id.append_value(ev.creative_id);
        sponsor_id.append_value(ev.sponsor_id);
        product_id.append_value(&ev.product_id);
        slot_index.append_value(ev.slot_index);
        impression_id.append_value(ev.impression_id.to_string());
        page_type.append_value(ev.page_type.as_str());
        page_path.append_value(&ev.page_path);
        device_class.append_value(ev.device_class.as_str());
        viewport_w.append_value(ev.viewport_w);
        country.append_value(&ev.country);
        traffic_source.append_value(&ev.traffic_source);
        consent_state.append_value(ev.consent_state.as_str());
        gdpr_applies.append_value(ev.gdpr_applies.as_str());
        consent_string_status.append_value(ev.consent_string_status.as_str());
        cmp_id.append_value(ev.cmp_id);
        personal_data_allowed.append_value(ev.personal_data_allowed);
        match ev.visitor_id {
            Some(v) => visitor_id.append_value(v.to_string()),
            None => visitor_id.append_null(),
        }
        match ev.session_id {
            Some(s) => session_id.append_value(s.to_string()),
            None => session_id.append_null(),
        }
        ivt_flags.append_value(ev.ivt_flags);
        traffic_class.append_value(ev.traffic_class.as_str());
        decision_source.append_value(ev.decision_source.as_str());
        order_id.append_value(&ev.order_id);
        revenue_minor.append_value(ev.revenue_minor);
        currency.append_value(&ev.currency);
        verified.append_value(ev.verified);
        sdk_version.append_value(&ev.sdk_version);
        setup_version.append_value(ev.setup_version);
        creative_hash.append_value(&ev.creative_hash);
        propensity.append_value(ev.propensity);
    }

    let columns: Vec<ArrayRef> = vec![
        Arc::new(event_id.finish()),
        Arc::new(TimestampMillisecondArray::from(event_time).with_timezone("UTC")),
        Arc::new(TimestampMillisecondArray::from(client_time).with_timezone("UTC")),
        Arc::new(tenant_id.finish()),
        Arc::new(shop_id.finish()),
        Arc::new(event_type.finish()),
        Arc::new(placement_id.finish()),
        Arc::new(format.finish()),
        Arc::new(campaign_id.finish()),
        Arc::new(line_item_id.finish()),
        Arc::new(creative_id.finish()),
        Arc::new(sponsor_id.finish()),
        Arc::new(product_id.finish()),
        Arc::new(slot_index.finish()),
        Arc::new(impression_id.finish()),
        Arc::new(page_type.finish()),
        Arc::new(page_path.finish()),
        Arc::new(device_class.finish()),
        Arc::new(viewport_w.finish()),
        Arc::new(country.finish()),
        Arc::new(traffic_source.finish()),
        Arc::new(consent_state.finish()),
        Arc::new(gdpr_applies.finish()),
        Arc::new(consent_string_status.finish()),
        Arc::new(cmp_id.finish()),
        Arc::new(personal_data_allowed.finish()),
        Arc::new(visitor_id.finish()),
        Arc::new(session_id.finish()),
        Arc::new(ivt_flags.finish()),
        Arc::new(traffic_class.finish()),
        Arc::new(decision_source.finish()),
        Arc::new(order_id.finish()),
        Arc::new(revenue_minor.finish()),
        Arc::new(currency.finish()),
        Arc::new(verified.finish()),
        Arc::new(sdk_version.finish()),
        Arc::new(setup_version.finish()),
        Arc::new(creative_hash.finish()),
        Arc::new(propensity.finish()),
    ];

    let schema = event_schema();
    let batch = RecordBatch::try_new(schema.clone(), columns).context("build Arrow RecordBatch")?;

    let file =
        File::create(path).with_context(|| format!("create parquet file {}", path.display()))?;
    let props = WriterProperties::builder()
        .set_compression(Compression::ZSTD(Default::default()))
        .build();
    let mut writer = ArrowWriter::try_new(file, schema, Some(props))
        .context("initialize Parquet ArrowWriter")?;
    writer
        .write(&batch)
        .context("write Arrow RecordBatch to Parquet")?;
    // `into_inner` flushes buffered row groups and writes the `PAR1` footer; `sync_all` makes
    // the payload durable before the atomic rename publishes it, so a host crash can never
    // expose a truncated `.parquet` file.
    let file = writer.into_inner().context("finalize Parquet file")?;
    file.sync_all().context("fsync Parquet file")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use parquet::file::reader::{FileReader, SerializedFileReader};
    use sc_core::event::*;

    fn sample_event() -> Event {
        Event {
            schema_version: EVENT_SCHEMA_V1,
            event_id: Uuid::now_v7(),
            event_time: Utc::now(),
            client_time: Utc::now(),
            tenant_id: 1,
            shop_id: 2,
            event_type: EventType::Render,
            placement_id: 3,
            format: Format::HeroCarousel,
            campaign_id: 4,
            line_item_id: 5,
            creative_id: 6,
            sponsor_id: 0,
            product_id: String::new(),
            slot_index: 0,
            impression_id: Uuid::now_v7(),
            page_type: PageType::Home,
            page_path: "/".to_string(),
            device_class: DeviceClass::Desktop,
            viewport_w: 1440,
            country: "CZ".to_string(),
            traffic_source: "direct".to_string(),
            consent_state: ConsentState::Aggregate,
            gdpr_applies: GdprApplies::Yes,
            consent_string_status: ConsentStringStatus::None,
            cmp_id: 0,
            personal_data_allowed: false,
            visitor_id: None,
            session_id: None,
            ivt_flags: 0,
            traffic_class: TrafficClass::Valid,
            decision_source: DecisionSource::Static,
            order_id: String::new(),
            revenue_minor: 0,
            currency: "CZK".to_string(),
            verified: false,
            sdk_version: "0.1.0".to_string(),
            setup_version: 1,
            creative_hash: "abc".to_string(),
            propensity: 1.0,
        }
    }

    #[test]
    fn writes_valid_hourly_parquet_file() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("sc-archive-test-{}", Uuid::now_v7()));
        let archiver = LocalParquetArchiver::new(dir.clone())?;

        let files = archiver.write_events(&[sample_event(), sample_event()])?;
        assert_eq!(files.len(), 1);

        let reader = SerializedFileReader::new(File::open(&files[0])?)?;
        assert_eq!(reader.metadata().file_metadata().num_rows(), 2);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn prune_older_than_deletes_expired_parquet_and_empty_dirs() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("sc-archive-prune-{}", Uuid::now_v7()));
        let archiver = LocalParquetArchiver::new(dir.clone())?;

        let files = archiver.write_events(&[sample_event()])?;
        assert_eq!(files.len(), 1);
        let hour_dir = files[0].parent().expect("hour dir").to_path_buf();

        // File is fresh relative to a 1-hour retention window.
        assert_eq!(archiver.prune_older_than(Duration::from_secs(3600))?, 0);
        assert!(files[0].exists());

        // Advance reference clock past retention window to verify deterministic pruning.
        let future = SystemTime::now() + Duration::from_secs(73 * 3600);
        let deleted = archiver.prune_older_than_at(Duration::from_secs(72 * 3600), future)?;
        assert_eq!(deleted, 1);
        assert!(!files[0].exists());
        assert!(!hour_dir.exists(), "empty YYYY/MM/DD/HH dir must be pruned");
        assert!(dir.exists(), "archive root dir must remain intact");

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn prune_removes_stale_parquet_tmp_files_and_empty_dirs() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("sc-archive-tmp-prune-{}", Uuid::now_v7()));
        let archiver = LocalParquetArchiver::new(dir.clone())?;

        let hour_dir = dir.join("2026").join("12").join("16").join("09");
        fs::create_dir_all(&hour_dir)?;
        let orphan = hour_dir.join("events-123.parquet.tmp");
        fs::write(&orphan, b"truncated row group from a crash")?;

        // A 2 h old crash leftover is removed while the 72 h retention window still holds data.
        let future = SystemTime::now() + Duration::from_secs(2 * 3600);
        assert_eq!(
            archiver.prune_older_than_at(Duration::from_secs(72 * 3600), future)?,
            1
        );
        assert!(!orphan.exists(), "stale .parquet.tmp must be pruned");
        assert!(!hour_dir.exists(), "empty YYYY/MM/DD/HH dir must be pruned");
        assert!(dir.exists(), "archive root dir must remain intact");

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    fn replay_fixture(base: DateTime<Utc>, index: u64, tenant_id: u64) -> Event {
        let mut ev = sample_event();
        ev.tenant_id = tenant_id;
        ev.event_id = Uuid::now_v7();
        ev.event_time = base + chrono::TimeDelta::milliseconds(index as i64 * 7);
        ev.client_time = ev.event_time - chrono::TimeDelta::seconds(2);
        ev.impression_id = Uuid::now_v7();
        ev.sponsor_id = index;
        ev.slot_index = (index % 4) as u8;
        ev.creative_hash = format!("hash-{index}");
        ev.propensity = 0.25 + index as f32 / 8.0;
        if index.is_multiple_of(2) {
            ev.event_type = EventType::Click;
            ev.format = Format::InGridSponsored;
            ev.page_type = PageType::Category;
            ev.device_class = DeviceClass::Mobile;
            ev.consent_state = ConsentState::Granted;
            ev.consent_string_status = ConsentStringStatus::Valid;
            ev.personal_data_allowed = true;
            ev.visitor_id = Some(Uuid::now_v7());
            ev.session_id = Some(Uuid::now_v7());
            ev.product_id = format!("SKU-{index}");
            ev.order_id = format!("ord-{index}");
            ev.revenue_minor = 129_900;
            ev.verified = true;
            ev.decision_source = DecisionSource::Decision;
            ev.traffic_class = TrafficClass::Suspect;
            ev.ivt_flags = ivt_flags::CLOCK_SKEW | ivt_flags::STALE_GRACE;
        } else {
            ev.event_type = EventType::Purchase;
            ev.format = Format::ThankYouOffer;
            ev.page_type = PageType::ThankYou;
            ev.device_class = DeviceClass::Tablet;
            ev.decision_source = DecisionSource::Fallback;
            ev.currency = "EUR".to_string();
        }
        ev
    }

    #[test]
    fn archived_events_round_trip_through_replay_decoder() -> anyhow::Result<()> {
        use chrono::TimeZone;
        use sc_analytics::replay::read_parquet_events;

        let dir = std::env::temp_dir().join(format!("sc-archive-roundtrip-{}", Uuid::now_v7()));
        let archiver = LocalParquetArchiver::new(dir.clone())?;
        let base = Utc
            .with_ymd_and_hms(2026, 12, 16, 9, 30, 0)
            .single()
            .expect("fixed timestamp");
        let events: Vec<Event> = (0..6).map(|i| replay_fixture(base, i, 77)).collect();

        let files = archiver.write_events(&events)?;
        assert_eq!(files.len(), 1);
        let decoded = read_parquet_events(&files[0])?;

        assert_eq!(decoded, events);
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    #[ignore = "requires live ClickHouse (make up && make migrate)"]
    fn replaying_archive_twice_keeps_exact_unique_event_count() -> anyhow::Result<()> {
        use chrono::TimeZone;
        use sc_analytics::replay::replay_archive;
        use sc_analytics::ClickHouseConfig;

        let runtime = tokio::runtime::Runtime::new()?;
        runtime.block_on(async {
            let tenant_id = 4_000_000_000 + (Uuid::now_v7().as_u128() % 1_000_000_000) as u64;
            let base = Utc
                .with_ymd_and_hms(2026, 12, 16, 9, 30, 0)
                .single()
                .expect("fixed timestamp");
            let events: Vec<Event> = (0..100)
                .map(|i| replay_fixture(base, i, tenant_id))
                .collect();

            let dir = std::env::temp_dir().join(format!("sc-replay-parity-{}", Uuid::now_v7()));
            let archiver = LocalParquetArchiver::new(dir.clone())?;
            archiver.write_events(&events)?;

            let client = ClickHouseConfig::from_env().client();
            let expected = 100u64;
            for _ in 0..2 {
                replay_archive(&client, &dir, 10_000).await?;
                let unique: u64 = client
                    .query("SELECT uniqExact(event_id) FROM events FINAL WHERE tenant_id = ?")
                    .bind(tenant_id)
                    .fetch_one()
                    .await?;
                assert_eq!(unique, expected);
            }

            let _ = fs::remove_dir_all(&dir);
            anyhow::Ok(())
        })
    }
}
