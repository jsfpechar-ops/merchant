//! Durable local disk spool for enriched events when NATS JetStream is unreachable.
//!
//! Writes atomically (`*.ndjson.tmp` → `*.ndjson`) so crashes never leave half-written batches.
//! Drained chronologically once NATS recovers; files are removed only after JetStream acks every event.
//! Enforces [`sc_core::limits::MAX_SPOOL_BYTES`] by shedding oldest pending files first so an
//! extended NATS outage cannot exhaust local NVMe disk.

use anyhow::Context;
use chrono::Utc;
use sc_core::event::Event;
use sc_core::limits::MAX_SPOOL_BYTES;
use std::path::{Path, PathBuf};
use tokio::fs;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct DiskSpool {
    dir: PathBuf,
    max_bytes: u64,
}

impl DiskSpool {
    pub fn new(dir: PathBuf) -> anyhow::Result<Self> {
        Self::with_max_bytes(dir, MAX_SPOOL_BYTES)
    }

    pub fn with_max_bytes(dir: PathBuf, max_bytes: u64) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("create collector spool dir {}", dir.display()))?;
        let spool = Self { dir, max_bytes };
        spool.remove_orphaned_temp_files();
        Ok(spool)
    }

    /// Deletes `*.ndjson.tmp` files left behind by a crash between create and rename: they were
    /// never atomically published, so they can never be drained and would leak disk forever.
    fn remove_orphaned_temp_files(&self) {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(err) => {
                tracing::warn!(error = %err, "cannot scan spool dir for orphaned temp files");
                return;
            }
        };
        let mut removed = 0u32;
        for entry in entries.flatten() {
            let path = entry.path();
            let is_temp = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".ndjson.tmp"));
            if is_temp && std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        if removed > 0 {
            tracing::warn!(
                removed,
                "removed orphaned spool temp files from a previous crash"
            );
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Returns total bytes currently occupied by pending `.ndjson` spool files.
    pub async fn total_bytes(&self) -> anyhow::Result<u64> {
        let mut total = 0u64;
        for path in self.list_pending().await? {
            if let Ok(meta) = fs::metadata(&path).await {
                total = total.saturating_add(meta.len());
            }
        }
        Ok(total)
    }

    /// Persist a batch of enriched events atomically to a `.ndjson` file, shedding the oldest
    /// pending spool files if needed to stay within `max_bytes`.
    pub async fn write_batch(&self, events: &[Event]) -> anyhow::Result<PathBuf> {
        if events.is_empty() {
            anyhow::bail!("cannot spool empty event batch");
        }

        let mut buf = Vec::with_capacity(events.len() * 512);
        for ev in events {
            serde_json::to_writer(&mut buf, ev).context("serialize event for spool")?;
            buf.push(b'\n');
        }
        let incoming_len = buf.len() as u64;
        if incoming_len > self.max_bytes {
            anyhow::bail!(
                "spool batch ({incoming_len} bytes) exceeds MAX_SPOOL_BYTES ({})",
                self.max_bytes
            );
        }

        self.enforce_budget_for(incoming_len).await?;

        let ts = Utc::now().timestamp_millis();
        let id = Uuid::now_v7();
        let tmp_path = self.dir.join(format!("{ts:016}-{id}.ndjson.tmp"));
        let final_path = self.dir.join(format!("{ts:016}-{id}.ndjson"));

        let mut file = fs::File::create(&tmp_path)
            .await
            .with_context(|| format!("create spool file {}", tmp_path.display()))?;
        file.write_all(&buf).await.context("write spooled events")?;
        file.sync_all().await.context("fsync spool file")?;
        drop(file);

        fs::rename(&tmp_path, &final_path)
            .await
            .context("atomically publish spool file")?;
        Ok(final_path)
    }

    async fn enforce_budget_for(&self, incoming_len: u64) -> anyhow::Result<()> {
        let pending = self.list_pending().await?;
        let mut sized: Vec<(PathBuf, u64)> = Vec::with_capacity(pending.len());
        let mut total = 0u64;
        for path in pending {
            if let Ok(meta) = fs::metadata(&path).await {
                let len = meta.len();
                total = total.saturating_add(len);
                sized.push((path, len));
            }
        }

        let mut shed_count = 0u64;
        for (oldest_path, len) in sized {
            if total.saturating_add(incoming_len) <= self.max_bytes {
                break;
            }
            if let Err(err) = fs::remove_file(&oldest_path).await {
                tracing::warn!(error = %err, "failed to shed oldest spool file");
                continue;
            }
            total = total.saturating_sub(len);
            shed_count += 1;
        }

        if shed_count > 0 {
            tracing::warn!(
                shed_count,
                max_bytes = self.max_bytes,
                "shed oldest spool files to stay within disk budget"
            );
        }

        Ok(())
    }

    /// Lists all pending `.ndjson` spool files sorted oldest-first.
    pub async fn list_pending(&self) -> anyhow::Result<Vec<PathBuf>> {
        let mut entries = fs::read_dir(&self.dir)
            .await
            .with_context(|| format!("read spool dir {}", self.dir.display()))?;
        let mut files = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("ndjson") {
                files.push(path);
            }
        }
        files.sort();
        Ok(files)
    }

    /// Reads and parses all events from a single spool file.
    pub async fn read_file(path: &Path) -> anyhow::Result<Vec<Event>> {
        let data = fs::read_to_string(path)
            .await
            .with_context(|| format!("read spool file {}", path.display()))?;
        let mut events = Vec::new();
        for (line_no, line) in data.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let ev: Event = serde_json::from_str(line).with_context(|| {
                format!("parse spooled event at {}:{}", path.display(), line_no + 1)
            })?;
            events.push(ev);
        }
        Ok(events)
    }

    pub async fn remove_file(path: &Path) -> anyhow::Result<()> {
        fs::remove_file(path)
            .await
            .with_context(|| format!("remove drained spool file {}", path.display()))
    }

    /// Renames an unreadable spool file to `<name>.corrupt` so one corrupted batch can never
    /// head-of-line block every healthy batch queued behind it.
    pub async fn quarantine_corrupt(path: &Path) -> anyhow::Result<PathBuf> {
        let mut target = path.as_os_str().to_os_string();
        target.push(".corrupt");
        let target = PathBuf::from(target);
        fs::rename(path, &target).await.with_context(|| {
            format!(
                "quarantine corrupt spool file {} -> {}",
                path.display(),
                target.display()
            )
        })?;
        Ok(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_core::event::*;

    fn sample_enriched() -> Event {
        Event {
            schema_version: EVENT_SCHEMA_V1,
            event_id: Uuid::now_v7(),
            event_time: Utc::now(),
            client_time: Utc::now(),
            tenant_id: 1,
            shop_id: 7,
            event_type: EventType::Render,
            placement_id: 1,
            format: Format::HeroCarousel,
            campaign_id: 2,
            line_item_id: 3,
            creative_id: 4,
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
            creative_hash: "abc123".to_string(),
            propensity: 1.0,
        }
    }

    #[tokio::test]
    async fn spool_roundtrip_writes_atomically_and_removes() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("sc-spool-test-{}", Uuid::now_v7()));
        let spool = DiskSpool::new(dir.clone())?;
        let ev1 = sample_enriched();
        let ev2 = sample_enriched();

        let path = spool.write_batch(&[ev1.clone(), ev2.clone()]).await?;
        assert!(spool.total_bytes().await? > 0);
        let pending = spool.list_pending().await?;
        assert_eq!(pending, vec![path.clone()]);

        let loaded = DiskSpool::read_file(&path).await?;
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].event_id, ev1.event_id);
        assert_eq!(loaded[1].event_id, ev2.event_id);

        DiskSpool::remove_file(&path).await?;
        assert!(spool.list_pending().await?.is_empty());
        assert_eq!(spool.total_bytes().await?, 0);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn spool_removes_orphaned_temp_files_on_startup() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("sc-spool-tmp-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir)?;
        let orphan = dir.join("0001-crash.ndjson.tmp");
        std::fs::write(&orphan, b"{\"partial\":")?;
        let keeper = dir.join("0001-crash.ndjson.keep");
        std::fs::write(&keeper, b"unrelated")?;

        let spool = DiskSpool::new(dir.clone())?;
        assert!(!orphan.exists(), "orphaned temp file must be removed");
        assert!(keeper.exists(), "non-spool files must be left alone");
        assert!(spool.list_pending().await?.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn corrupt_spool_file_is_quarantined_not_removed() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("sc-spool-corrupt-{}", Uuid::now_v7()));
        let spool = DiskSpool::new(dir.clone())?;
        let bad = dir.join("0001-bad.ndjson");
        std::fs::write(&bad, b"not json at all")?;

        let target = DiskSpool::quarantine_corrupt(&bad).await?;
        assert_eq!(
            target.file_name().and_then(|n| n.to_str()),
            Some("0001-bad.ndjson.corrupt")
        );
        assert!(target.exists());
        assert!(!bad.exists());
        assert!(spool.list_pending().await?.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn spool_sheds_oldest_files_to_stay_within_max_bytes() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("sc-spool-cap-{}", Uuid::now_v7()));
        let probe_event = sample_enriched();
        let single_len = (serde_json::to_vec(&probe_event)?.len() + 1) as u64;
        // Budget fits at most 2 single-event spool files.
        let max_bytes = single_len * 2 + 64;
        let spool = DiskSpool::with_max_bytes(dir.clone(), max_bytes)?;

        let p1 = spool.write_batch(&[sample_enriched()]).await?;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let p2 = spool.write_batch(&[sample_enriched()]).await?;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let p3 = spool.write_batch(&[sample_enriched()]).await?;

        let pending = spool.list_pending().await?;
        assert!(!pending.contains(&p1), "oldest spool file must be shed");
        assert!(pending.contains(&p2));
        assert!(pending.contains(&p3));
        assert!(spool.total_bytes().await? <= max_bytes);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
