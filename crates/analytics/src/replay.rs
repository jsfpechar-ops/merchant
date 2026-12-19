//! Disaster-recovery replay of hourly Parquet archives into ClickHouse `events`.
//!
//! The archive written by `sc_event_sink::archive` is the raw, lossless copy of every event. This
//! module decodes it back into `sc_core::event::Event` by column name, so a rebuilt table is the
//! same as the original. Replaying the same files twice is safe: each chunk carries a stable
//! deduplication token and `events` is a `ReplacingMergeTree` keyed on `event_id`.

use crate::insert_events_batch;
use anyhow::{anyhow, ensure, Context};
use arrow::array::{
    Array, BooleanArray, Float32Array, Int64Array, StringArray, TimestampMillisecondArray,
    UInt16Array, UInt32Array, UInt64Array, UInt8Array,
};
use arrow::record_batch::RecordBatch;
use chrono::{DateTime, Utc};
use clickhouse::Client;
use parquet::arrow::arrow_reader::{ParquetRecordBatchReader, ParquetRecordBatchReaderBuilder};
use sc_core::event::{
    ConsentState, ConsentStringStatus, DecisionSource, DeviceClass, Event, EventType, Format,
    GdprApplies, PageType, TrafficClass, EVENT_SCHEMA_V1,
};
use serde::de::DeserializeOwned;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub const DEFAULT_REPLAY_BATCH_SIZE: usize = 10_000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReplayStats {
    pub files: usize,
    pub chunks: usize,
    pub events_read: u64,
}

/// Lists every `*.parquet` file below `root` in deterministic (lexicographic) order.
///
/// In-flight `*.parquet.tmp` files are skipped by the extension check, so a half-written hourly
/// file from a crashed writer is never replayed.
pub fn list_parquet_files(root: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    collect_parquet_files(root, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_parquet_files(dir: &Path, out: &mut Vec<PathBuf>) -> anyhow::Result<()> {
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
            collect_parquet_files(&path, out)?;
        } else if file_type.is_file()
            && path.extension().and_then(|s| s.to_str()) == Some("parquet")
        {
            out.push(path);
        }
    }
    Ok(())
}

/// Streams the events of one archive file, decoding one Parquet record batch at a time.
pub struct EventReader {
    batches: ParquetRecordBatchReader,
    pending: VecDeque<Event>,
}

impl EventReader {
    pub fn open(path: &Path, batch_size: usize) -> anyhow::Result<Self> {
        ensure!(batch_size > 0, "replay batch size must be at least 1");
        let file = File::open(path).with_context(|| format!("open archive {}", path.display()))?;
        let batches = ParquetRecordBatchReaderBuilder::try_new(file)
            .with_context(|| format!("read Parquet footer of {}", path.display()))?
            .with_batch_size(batch_size)
            .build()
            .with_context(|| format!("build Parquet reader for {}", path.display()))?;
        Ok(Self {
            batches,
            pending: VecDeque::new(),
        })
    }
}

impl Iterator for EventReader {
    type Item = anyhow::Result<Event>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Some(Ok(event));
            }
            match self.batches.next()? {
                Err(err) => return Some(Err(anyhow::Error::from(err))),
                Ok(batch) => match decode_batch(&batch) {
                    Ok(events) => self.pending = events.into(),
                    Err(err) => return Some(Err(err)),
                },
            }
        }
    }
}

/// Decodes one archive file completely. Use [`EventReader`] for large files.
pub fn read_parquet_events(path: &Path) -> anyhow::Result<Vec<Event>> {
    EventReader::open(path, DEFAULT_REPLAY_BATCH_SIZE)?.collect()
}

/// Replays every archived event under `archive_dir` into ClickHouse `events`.
///
/// Events are inserted in chunks of `batch_size` rows. The deduplication token depends only on
/// the file's path relative to `archive_dir`, the chunk index and the batch size, so a second
/// replay of the same archive produces the same tokens and the same rows.
pub async fn replay_archive(
    client: &Client,
    archive_dir: &Path,
    batch_size: usize,
) -> anyhow::Result<ReplayStats> {
    ensure!(batch_size > 0, "replay batch size must be at least 1");
    let files = list_parquet_files(archive_dir)?;
    let mut stats = ReplayStats::default();

    for path in &files {
        let relative = path.strip_prefix(archive_dir).unwrap_or(path);
        let mut reader = EventReader::open(path, batch_size)?;
        let mut chunk_index = 0usize;
        loop {
            let chunk = reader
                .by_ref()
                .take(batch_size)
                .collect::<anyhow::Result<Vec<Event>>>()?;
            if chunk.is_empty() {
                break;
            }
            let token = replay_dedup_token(relative, chunk_index, batch_size);
            insert_events_batch(client, &chunk, &token)
                .await
                .with_context(|| format!("replay chunk {chunk_index} of {}", relative.display()))?;
            stats.events_read += chunk.len() as u64;
            stats.chunks += 1;
            chunk_index += 1;
        }
        stats.files += 1;
    }

    Ok(stats)
}

fn replay_dedup_token(relative: &Path, chunk_index: usize, batch_size: usize) -> String {
    format!(
        "replay:{}:{chunk_index}:{batch_size}",
        relative.to_string_lossy()
    )
}

fn decode_batch(batch: &RecordBatch) -> anyhow::Result<Vec<Event>> {
    let columns = Columns::new(batch)?;
    (0..batch.num_rows())
        .map(|row| columns.event(row))
        .collect()
}

fn column<'a, T: Array + 'static>(batch: &'a RecordBatch, name: &str) -> anyhow::Result<&'a T> {
    let array = batch
        .column_by_name(name)
        .ok_or_else(|| anyhow!("archive is missing column {name}"))?;
    array
        .as_any()
        .downcast_ref::<T>()
        .ok_or_else(|| anyhow!("archive column {name} has an unexpected Arrow type"))
}

struct Columns<'a> {
    event_id: &'a StringArray,
    event_time: &'a TimestampMillisecondArray,
    client_time: &'a TimestampMillisecondArray,
    tenant_id: &'a UInt64Array,
    shop_id: &'a UInt64Array,
    event_type: &'a StringArray,
    placement_id: &'a UInt64Array,
    format: &'a StringArray,
    campaign_id: &'a UInt64Array,
    line_item_id: &'a UInt64Array,
    creative_id: &'a UInt64Array,
    sponsor_id: &'a UInt64Array,
    product_id: &'a StringArray,
    slot_index: &'a UInt8Array,
    impression_id: &'a StringArray,
    page_type: &'a StringArray,
    page_path: &'a StringArray,
    device_class: &'a StringArray,
    viewport_w: &'a UInt16Array,
    country: &'a StringArray,
    traffic_source: &'a StringArray,
    consent_state: &'a StringArray,
    gdpr_applies: &'a StringArray,
    consent_string_status: &'a StringArray,
    cmp_id: &'a UInt16Array,
    personal_data_allowed: &'a BooleanArray,
    visitor_id: &'a StringArray,
    session_id: &'a StringArray,
    ivt_flags: &'a UInt32Array,
    traffic_class: &'a StringArray,
    decision_source: &'a StringArray,
    order_id: &'a StringArray,
    revenue_minor: &'a Int64Array,
    currency: &'a StringArray,
    verified: &'a BooleanArray,
    sdk_version: &'a StringArray,
    setup_version: &'a UInt64Array,
    creative_hash: &'a StringArray,
    propensity: &'a Float32Array,
}

impl<'a> Columns<'a> {
    fn new(batch: &'a RecordBatch) -> anyhow::Result<Self> {
        Ok(Self {
            event_id: column(batch, "event_id")?,
            event_time: column(batch, "event_time")?,
            client_time: column(batch, "client_time")?,
            tenant_id: column(batch, "tenant_id")?,
            shop_id: column(batch, "shop_id")?,
            event_type: column(batch, "event_type")?,
            placement_id: column(batch, "placement_id")?,
            format: column(batch, "format")?,
            campaign_id: column(batch, "campaign_id")?,
            line_item_id: column(batch, "line_item_id")?,
            creative_id: column(batch, "creative_id")?,
            sponsor_id: column(batch, "sponsor_id")?,
            product_id: column(batch, "product_id")?,
            slot_index: column(batch, "slot_index")?,
            impression_id: column(batch, "impression_id")?,
            page_type: column(batch, "page_type")?,
            page_path: column(batch, "page_path")?,
            device_class: column(batch, "device_class")?,
            viewport_w: column(batch, "viewport_w")?,
            country: column(batch, "country")?,
            traffic_source: column(batch, "traffic_source")?,
            consent_state: column(batch, "consent_state")?,
            gdpr_applies: column(batch, "gdpr_applies")?,
            consent_string_status: column(batch, "consent_string_status")?,
            cmp_id: column(batch, "cmp_id")?,
            personal_data_allowed: column(batch, "personal_data_allowed")?,
            visitor_id: column(batch, "visitor_id")?,
            session_id: column(batch, "session_id")?,
            ivt_flags: column(batch, "ivt_flags")?,
            traffic_class: column(batch, "traffic_class")?,
            decision_source: column(batch, "decision_source")?,
            order_id: column(batch, "order_id")?,
            revenue_minor: column(batch, "revenue_minor")?,
            currency: column(batch, "currency")?,
            verified: column(batch, "verified")?,
            sdk_version: column(batch, "sdk_version")?,
            setup_version: column(batch, "setup_version")?,
            creative_hash: column(batch, "creative_hash")?,
            propensity: column(batch, "propensity")?,
        })
    }

    fn event(&self, row: usize) -> anyhow::Result<Event> {
        Ok(Event {
            schema_version: EVENT_SCHEMA_V1,
            event_id: parse_uuid("event_id", self.event_id.value(row))?,
            event_time: millis_utc("event_time", self.event_time.value(row))?,
            client_time: millis_utc("client_time", self.client_time.value(row))?,
            tenant_id: self.tenant_id.value(row),
            shop_id: self.shop_id.value(row),
            event_type: parse_enum::<EventType>("event_type", self.event_type.value(row))?,
            placement_id: self.placement_id.value(row),
            format: parse_enum::<Format>("format", self.format.value(row))?,
            campaign_id: self.campaign_id.value(row),
            line_item_id: self.line_item_id.value(row),
            creative_id: self.creative_id.value(row),
            sponsor_id: self.sponsor_id.value(row),
            product_id: self.product_id.value(row).to_owned(),
            slot_index: self.slot_index.value(row),
            impression_id: parse_uuid("impression_id", self.impression_id.value(row))?,
            page_type: parse_enum::<PageType>("page_type", self.page_type.value(row))?,
            page_path: self.page_path.value(row).to_owned(),
            device_class: parse_enum::<DeviceClass>("device_class", self.device_class.value(row))?,
            viewport_w: self.viewport_w.value(row),
            country: self.country.value(row).to_owned(),
            traffic_source: self.traffic_source.value(row).to_owned(),
            consent_state: parse_enum::<ConsentState>(
                "consent_state",
                self.consent_state.value(row),
            )?,
            gdpr_applies: parse_enum::<GdprApplies>("gdpr_applies", self.gdpr_applies.value(row))?,
            consent_string_status: parse_enum::<ConsentStringStatus>(
                "consent_string_status",
                self.consent_string_status.value(row),
            )?,
            cmp_id: self.cmp_id.value(row),
            personal_data_allowed: self.personal_data_allowed.value(row),
            visitor_id: nullable_uuid("visitor_id", self.visitor_id, row)?,
            session_id: nullable_uuid("session_id", self.session_id, row)?,
            ivt_flags: self.ivt_flags.value(row),
            traffic_class: parse_enum::<TrafficClass>(
                "traffic_class",
                self.traffic_class.value(row),
            )?,
            decision_source: parse_enum::<DecisionSource>(
                "decision_source",
                self.decision_source.value(row),
            )?,
            order_id: self.order_id.value(row).to_owned(),
            revenue_minor: self.revenue_minor.value(row),
            currency: self.currency.value(row).to_owned(),
            verified: self.verified.value(row),
            sdk_version: self.sdk_version.value(row).to_owned(),
            setup_version: self.setup_version.value(row),
            creative_hash: self.creative_hash.value(row).to_owned(),
            propensity: self.propensity.value(row),
        })
    }
}

/// Enum columns are stored with the same snake_case names as the `as_str()` helpers, so serde is
/// the inverse mapping. A test pins every variant so the two cannot drift apart silently.
fn parse_enum<T: DeserializeOwned>(column: &str, value: &str) -> anyhow::Result<T> {
    serde_json::from_value(serde_json::Value::String(value.to_owned()))
        .with_context(|| format!("archive column {column} has unknown value {value:?}"))
}

fn parse_uuid(column: &str, value: &str) -> anyhow::Result<Uuid> {
    Uuid::parse_str(value).with_context(|| format!("archive column {column} is not a UUID"))
}

fn nullable_uuid(column: &str, array: &StringArray, row: usize) -> anyhow::Result<Option<Uuid>> {
    if array.is_null(row) {
        return Ok(None);
    }
    parse_uuid(column, array.value(row)).map(Some)
}

fn millis_utc(column: &str, millis: i64) -> anyhow::Result<DateTime<Utc>> {
    DateTime::<Utc>::from_timestamp_millis(millis)
        .ok_or_else(|| anyhow!("archive column {column} holds an out-of-range timestamp"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{ArrayRef, Int32Array};
    use arrow::datatypes::{DataType, Field, Schema};
    use parquet::arrow::ArrowWriter;
    use std::sync::Arc;

    fn temp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("sc-replay-{label}-{}", Uuid::now_v7()))
    }

    #[test]
    fn enum_names_match_as_str_for_every_variant() {
        fn check<T>(variants: &[(T, &str)])
        where
            T: serde::Serialize + DeserializeOwned + Copy + PartialEq + std::fmt::Debug,
        {
            for (variant, expected) in variants {
                let json = serde_json::to_value(variant).expect("serialize enum");
                assert_eq!(json, serde_json::Value::String((*expected).to_string()));
                let back: T = parse_enum("test", expected).expect("parse enum");
                assert_eq!(back, *variant);
            }
        }

        check(&[
            (EventType::Page, EventType::Page.as_str()),
            (EventType::Request, EventType::Request.as_str()),
            (EventType::Render, EventType::Render.as_str()),
            (EventType::Viewable, EventType::Viewable.as_str()),
            (EventType::Click, EventType::Click.as_str()),
            (EventType::Landing, EventType::Landing.as_str()),
            (EventType::AddToCart, EventType::AddToCart.as_str()),
            (EventType::Purchase, EventType::Purchase.as_str()),
            (EventType::Dismiss, EventType::Dismiss.as_str()),
            (EventType::Pause, EventType::Pause.as_str()),
            (EventType::SlideChange, EventType::SlideChange.as_str()),
            (EventType::Error, EventType::Error.as_str()),
        ]);
        check(&[
            (Format::HeroCarousel, Format::HeroCarousel.as_str()),
            (Format::Strip, Format::Strip.as_str()),
            (Format::Skyscraper, Format::Skyscraper.as_str()),
            (Format::InGridSponsored, Format::InGridSponsored.as_str()),
            (Format::PdpSponsored, Format::PdpSponsored.as_str()),
            (Format::BasketSponsored, Format::BasketSponsored.as_str()),
            (Format::ThankYouOffer, Format::ThankYouOffer.as_str()),
            (Format::CornerCard, Format::CornerCard.as_str()),
            (Format::NativeTile, Format::NativeTile.as_str()),
            (Format::Honeypot, Format::Honeypot.as_str()),
            (Format::None, Format::None.as_str()),
        ]);
        check(&[
            (ConsentState::Unknown, ConsentState::Unknown.as_str()),
            (ConsentState::Denied, ConsentState::Denied.as_str()),
            (ConsentState::Aggregate, ConsentState::Aggregate.as_str()),
            (ConsentState::Granted, ConsentState::Granted.as_str()),
        ]);
        check(&[
            (GdprApplies::Unknown, GdprApplies::Unknown.as_str()),
            (GdprApplies::No, GdprApplies::No.as_str()),
            (GdprApplies::Yes, GdprApplies::Yes.as_str()),
        ]);
        check(&[
            (
                ConsentStringStatus::None,
                ConsentStringStatus::None.as_str(),
            ),
            (
                ConsentStringStatus::Valid,
                ConsentStringStatus::Valid.as_str(),
            ),
            (
                ConsentStringStatus::Malformed,
                ConsentStringStatus::Malformed.as_str(),
            ),
        ]);
        check(&[
            (DeviceClass::Desktop, DeviceClass::Desktop.as_str()),
            (DeviceClass::Mobile, DeviceClass::Mobile.as_str()),
            (DeviceClass::Tablet, DeviceClass::Tablet.as_str()),
            (DeviceClass::Bot, DeviceClass::Bot.as_str()),
            (DeviceClass::Unknown, DeviceClass::Unknown.as_str()),
        ]);
        check(&[
            (PageType::Home, PageType::Home.as_str()),
            (PageType::Category, PageType::Category.as_str()),
            (PageType::Search, PageType::Search.as_str()),
            (PageType::Product, PageType::Product.as_str()),
            (PageType::Cart, PageType::Cart.as_str()),
            (PageType::ThankYou, PageType::ThankYou.as_str()),
            (PageType::Content, PageType::Content.as_str()),
            (PageType::Other, PageType::Other.as_str()),
        ]);
        check(&[
            (DecisionSource::Static, DecisionSource::Static.as_str()),
            (DecisionSource::Decision, DecisionSource::Decision.as_str()),
            (DecisionSource::Fallback, DecisionSource::Fallback.as_str()),
        ]);
        check(&[
            (TrafficClass::Valid, TrafficClass::Valid.as_str()),
            (TrafficClass::Suspect, TrafficClass::Suspect.as_str()),
            (TrafficClass::Givt, TrafficClass::Givt.as_str()),
            (TrafficClass::Sivt, TrafficClass::Sivt.as_str()),
            (TrafficClass::Stale, TrafficClass::Stale.as_str()),
        ]);
    }

    #[test]
    fn list_parquet_files_is_recursive_sorted_and_skips_tmp_files() -> anyhow::Result<()> {
        let root = temp_dir("list");
        for rel in [
            "2026/12/16/10/events-b.parquet",
            "2026/12/16/09/events-a.parquet",
            "2026/12/16/09/events-c.parquet.tmp",
            "2026/12/16/09/notes.txt",
        ] {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().expect("parent"))?;
            fs::write(&path, b"")?;
        }

        let files = list_parquet_files(&root)?;
        let names: Vec<String> = files
            .iter()
            .map(|p| {
                p.strip_prefix(&root)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(
            names,
            vec![
                "2026/12/16/09/events-a.parquet".to_string(),
                "2026/12/16/10/events-b.parquet".to_string(),
            ]
        );

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn zero_batch_size_is_rejected() {
        let err = EventReader::open(Path::new("/nonexistent.parquet"), 0);
        assert!(err.is_err());
    }

    #[test]
    fn file_missing_archive_columns_is_rejected() -> anyhow::Result<()> {
        let root = temp_dir("missing");
        fs::create_dir_all(&root)?;
        let path = root.join("events-partial.parquet");

        let schema = Arc::new(Schema::new(vec![Field::new(
            "event_id",
            DataType::Utf8,
            false,
        )]));
        let ids: ArrayRef = Arc::new(StringArray::from(vec![Uuid::now_v7().to_string()]));
        let batch = RecordBatch::try_new(schema.clone(), vec![ids])?;
        let file = File::create(&path)?;
        let mut writer = ArrowWriter::try_new(file, schema, None)?;
        writer.write(&batch)?;
        writer.close()?;

        let err = read_parquet_events(&path).expect_err("partial archive must fail");
        assert!(format!("{err:#}").contains("missing column"));

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn unexpected_arrow_type_is_rejected() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "tenant_id",
            DataType::Int32,
            false,
        )]));
        let values: ArrayRef = Arc::new(Int32Array::from(vec![1]));
        let batch = RecordBatch::try_new(schema, vec![values]).expect("batch");
        let err = column::<UInt64Array>(&batch, "tenant_id").expect_err("type mismatch");
        assert!(format!("{err:#}").contains("unexpected Arrow type"));
    }

    #[test]
    fn unknown_enum_value_is_rejected() {
        let err = parse_enum::<EventType>("event_type", "teleport").expect_err("unknown");
        assert!(format!("{err:#}").contains("event_type"));
    }

    #[test]
    fn replay_dedup_token_is_stable_and_relative() {
        let token = replay_dedup_token(Path::new("2026/12/16/09/events-a.parquet"), 2, 10_000);
        assert_eq!(token, "replay:2026/12/16/09/events-a.parquet:2:10000");
    }
}
