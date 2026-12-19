//! Dry-run diffs, expected impact and the canonical `diff_sha256` used by MCP confirmation
//! tokens (`docs/AGENTIC.md` §2 "Actions").

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// One field that changes, with the exact `before` and `after` values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffChange {
    /// `campaign`, `line_item`, `placement`, `creative`, ...
    pub entity: String,
    /// Stable readable id (`cmp_12`, `plc_3`, ...).
    pub entity_id: String,
    pub field: String,
    pub before: Value,
    pub after: Value,
}

impl DiffChange {
    pub fn new(
        entity: impl Into<String>,
        entity_id: impl Into<String>,
        field: impl Into<String>,
        before: Value,
        after: Value,
    ) -> Self {
        Self {
            entity: entity.into(),
            entity_id: entity_id.into(),
            field: field.into(),
            before,
            after,
        }
    }
}

/// How sure we are about the expected impact. Modelled numbers are labelled as modelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    Low,
    Medium,
    High,
}

/// Expected impact of a change, always expressed in integers (never floats).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedImpact {
    pub metric: String,
    /// Expected relative change in basis points of the metric (for example `+150` = `+1.5 %`).
    pub delta_bp: i64,
    pub confidence: Confidence,
    /// Always `true`: the number is modelled, never measured (`AGENTS.md` §4).
    pub modelled: bool,
}

/// The result of a dry run: what would change, where it can be previewed, and what it may buy.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActionDiff {
    pub summary: String,
    pub changes: Vec<DiffChange>,
    pub preview_url: Option<String>,
    pub expected_impact: Option<ExpectedImpact>,
}

impl ActionDiff {
    pub fn new(summary: impl Into<String>, changes: Vec<DiffChange>) -> Self {
        Self {
            summary: summary.into(),
            changes,
            preview_url: None,
            expected_impact: None,
        }
    }

    pub fn with_preview(mut self, preview_url: impl Into<String>) -> Self {
        self.preview_url = Some(preview_url.into());
        self
    }

    pub fn with_impact(mut self, impact: ExpectedImpact) -> Self {
        self.expected_impact = Some(impact);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// Canonical JSON: keys sorted by `serde_json` and no whitespace, so two identical diffs
    /// always hash identically and a tampered diff never matches a stored hash.
    pub fn canonical_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    /// `diff_sha256`: the hex digest an MCP confirmation token is bound to.
    pub fn sha256_hex(&self) -> Result<String, serde_json::Error> {
        Ok(hex_sha256(&self.canonical_json()?.into_bytes()))
    }

    /// The undo payload stored in `action_executions.undo_payload`.
    pub fn undo_payload(&self, applied_at: DateTime<Utc>) -> Value {
        serde_json::json!({
            "changes": self.changes,
            "applied_at": applied_at,
        })
    }

    /// Restores an [`ActionDiff`] from a stored undo payload.
    pub fn from_undo_payload(payload: &Value) -> Option<Vec<DiffChange>> {
        serde_json::from_value::<Vec<DiffChange>>(payload.get("changes")?.clone()).ok()
    }
}

/// Lowercase hex SHA-256 of arbitrary bytes.
pub fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff() -> ActionDiff {
        ActionDiff::new(
            "pause line item 3",
            vec![DiffChange::new(
                "line_item",
                "li_3",
                "state",
                Value::from("live"),
                Value::from("paused"),
            )],
        )
        .with_preview("https://preview.example/shop?state=paused")
    }

    #[test]
    fn identical_diffs_hash_identically_and_changes_do_not() {
        let first = diff();
        let second = diff();
        assert_eq!(
            first.sha256_hex().expect("hash"),
            second.sha256_hex().expect("hash")
        );

        let mut tampered = diff();
        tampered.changes[0].after = Value::from("archived");
        assert_ne!(
            first.sha256_hex().expect("hash"),
            tampered.sha256_hex().expect("hash")
        );
    }

    #[test]
    fn sha256_matches_the_known_vector() {
        assert_eq!(
            hex_sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn undo_payload_round_trips() {
        let payload = diff().undo_payload(Utc::now());
        let restored = ActionDiff::from_undo_payload(&payload).expect("changes");
        assert_eq!(restored, diff().changes);
        assert!(ActionDiff::from_undo_payload(&Value::Null).is_none());
    }
}
