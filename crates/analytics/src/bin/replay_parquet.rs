//! Disaster-recovery CLI: rebuilds ClickHouse `events` from the hourly Parquet archive.
//!
//! ```sh
//! sc-replay-parquet --archive-dir ./data/archive [--batch-size 10000]
//! ```

use anyhow::{bail, Context};
use sc_analytics::replay::{replay_archive, DEFAULT_REPLAY_BATCH_SIZE};
use std::path::PathBuf;

#[derive(Debug, PartialEq, Eq)]
struct Args {
    archive_dir: PathBuf,
    batch_size: usize,
}

fn parse_args<I>(mut iter: I) -> anyhow::Result<Args>
where
    I: Iterator<Item = String>,
{
    let mut archive_dir: Option<PathBuf> = None;
    let mut batch_size = DEFAULT_REPLAY_BATCH_SIZE;
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--archive-dir" => {
                let value = iter.next().context("missing value for --archive-dir")?;
                archive_dir = Some(PathBuf::from(value));
            }
            "--batch-size" => {
                let value = iter.next().context("missing value for --batch-size")?;
                batch_size = value.parse().with_context(|| {
                    format!("--batch-size must be a whole number, got {value:?}")
                })?;
            }
            other => bail!("unknown argument: {other}"),
        }
    }
    let archive_dir = archive_dir.context("--archive-dir <path> is required")?;
    if batch_size == 0 {
        bail!("--batch-size must be at least 1");
    }
    Ok(Args {
        archive_dir,
        batch_size,
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _telemetry = sc_telemetry::init("sc-replay-parquet")?;
    let args = parse_args(std::env::args().skip(1))?;

    let cfg = sc_analytics::ClickHouseConfig::from_env();
    let client = cfg.client();
    let stats = replay_archive(&client, &args.archive_dir, args.batch_size).await?;
    tracing::info!(
        archive_dir = %args.archive_dir.display(),
        files = stats.files,
        chunks = stats.chunks,
        events_read = stats.events_read,
        "archive replay finished; ReplacingMergeTree deduplicates on event_id"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> std::vec::IntoIter<String> {
        list.iter()
            .map(|s| (*s).to_string())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn parses_required_and_default_batch_size() -> anyhow::Result<()> {
        let parsed = parse_args(args(&["--archive-dir", "./data/archive"]))?;
        assert_eq!(
            parsed,
            Args {
                archive_dir: PathBuf::from("./data/archive"),
                batch_size: DEFAULT_REPLAY_BATCH_SIZE,
            }
        );
        Ok(())
    }

    #[test]
    fn parses_explicit_batch_size() -> anyhow::Result<()> {
        let parsed = parse_args(args(&["--batch-size", "500", "--archive-dir", "/tmp/a"]))?;
        assert_eq!(parsed.batch_size, 500);
        Ok(())
    }

    #[test]
    fn rejects_missing_archive_dir() {
        assert!(parse_args(args(&["--batch-size", "10"])).is_err());
    }

    #[test]
    fn rejects_zero_and_non_numeric_batch_size() {
        assert!(parse_args(args(&["--archive-dir", "x", "--batch-size", "0"])).is_err());
        assert!(parse_args(args(&["--archive-dir", "x", "--batch-size", "many"])).is_err());
    }

    #[test]
    fn rejects_unknown_flags_and_dangling_values() {
        assert!(parse_args(args(&["--archive-dir", "x", "--force"])).is_err());
        assert!(parse_args(args(&["--archive-dir"])).is_err());
    }
}
