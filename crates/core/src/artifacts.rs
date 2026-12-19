//! Atomic setup/version artifact writing on the CDN root (`docs/RUNTIME-PROTOCOL.md` §5.3).
//!
//! The paths are part of the documented protocol, not of any platform: `/s/{shop}.json` is the
//! setup document and `/v/{shop}.json` the polled version file.

use crate::setup::{SetupDocument, VersionCheckPayload};
use anyhow::Context;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const SETUP_DIR: &str = "s";
pub const VERSION_DIR: &str = "v";

pub fn setup_path(root: &Path, shop_id: i64) -> PathBuf {
    root.join(SETUP_DIR).join(format!("{shop_id}.json"))
}

pub fn version_path(root: &Path, shop_id: i64) -> PathBuf {
    root.join(VERSION_DIR).join(format!("{shop_id}.json"))
}

/// `write` → `sync_all` → `rename`, so a reader never observes a partial artifact.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("create the CDN artifact directory")?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("CDN artifact path has no file name")?;
    let temporary = path.with_file_name(format!("{file_name}.tmp"));
    {
        let mut file =
            std::fs::File::create(&temporary).context("create the temporary artifact")?;
        file.write_all(bytes)
            .context("write the temporary artifact")?;
        file.sync_all().context("flush the temporary artifact")?;
    }
    std::fs::rename(&temporary, path).context("rename the artifact into place")?;
    Ok(())
}

/// The polled version file body, matching `sdk/src/version-check.js`.
pub fn version_payload_bytes(shop_id: i64, setup: &SetupDocument) -> anyhow::Result<Vec<u8>> {
    let payload = VersionCheckPayload {
        shop_id,
        version: setup.version,
        kill: setup.kill,
        server_time: setup.server_time,
    };
    serde_json::to_vec(&payload).context("serialize the version payload")
}

/// Writes both artifacts and returns the shop id.
pub fn publish_artifacts(root: &Path, shop_id: i64, setup: &SetupDocument) -> anyhow::Result<i64> {
    let setup_bytes = serde_json::to_vec(setup).context("serialize the setup document")?;
    let version_bytes = version_payload_bytes(shop_id, setup)?;
    write_atomic(&setup_path(root, shop_id), &setup_bytes)?;
    write_atomic(&version_path(root, shop_id), &version_bytes)?;
    Ok(shop_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_paths_are_part_of_the_protocol() {
        let root = Path::new("/tmp/cdn");
        assert!(setup_path(root, 5).ends_with(Path::new("s/5.json")));
        assert!(version_path(root, 5).ends_with(Path::new("v/5.json")));
    }

    #[test]
    fn publishing_writes_both_artifacts_and_leaves_no_temporary_files() {
        let root = std::env::temp_dir().join(format!("sc-core-artifacts-{}", std::process::id()));
        let setup = SetupDocument::new(7, 3, chrono::Utc::now());
        publish_artifacts(&root, 7, &setup).expect("publish");
        assert!(setup_path(&root, 7).exists());
        assert!(version_path(&root, 7).exists());
        let leftovers = std::fs::read_dir(root.join(SETUP_DIR))
            .expect("list")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
        let _ = std::fs::remove_dir_all(&root);
    }
}
