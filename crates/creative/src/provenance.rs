//! EU AI Act Art. 50 transparency metadata for generated or edited assets
//! (`docs/AGENTIC.md` §4 step 5, §9).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The disclosure label shown in the editor and stored with the asset.
pub const AI_DISCLOSURE_LABEL: &str = "AI generated or edited";

/// Provenance for one asset: what made it, and whether a human must see a disclosure.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentProvenance {
    pub ai_generated: bool,
    pub ai_edited: bool,
    pub model: Option<String>,
    pub generated_at: Option<DateTime<Utc>>,
}

impl ContentProvenance {
    /// A purely local pipeline: no model touched the pixels or the text.
    pub fn local() -> Self {
        Self::default()
    }

    pub fn ai_generated(model: impl Into<String>, generated_at: DateTime<Utc>) -> Self {
        Self {
            ai_generated: true,
            ai_edited: false,
            model: Some(model.into()),
            generated_at: Some(generated_at),
        }
    }

    pub fn ai_edited(model: impl Into<String>, generated_at: DateTime<Utc>) -> Self {
        Self {
            ai_generated: false,
            ai_edited: true,
            model: Some(model.into()),
            generated_at: Some(generated_at),
        }
    }

    /// `true` when the asset must carry the Art. 50 disclosure.
    pub fn requires_disclosure(&self) -> bool {
        self.ai_generated || self.ai_edited
    }

    /// The exact label the owner sees next to the asset.
    pub fn label(&self) -> Option<&'static str> {
        if self.ai_generated || self.ai_edited {
            Some(AI_DISCLOSURE_LABEL)
        } else {
            None
        }
    }

    /// Machine-readable metadata written next to the asset (`ai_generated`, `model`, timestamp).
    pub fn metadata(&self) -> Value {
        json!({
            "ai_generated": self.ai_generated,
            "ai_edited": self.ai_edited,
            "model": self.model,
            "generated_at": self.generated_at,
            "disclosure": self.label(),
            "standard": "EU AI Act Art. 50",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_assets_carry_no_ai_metadata() {
        let provenance = ContentProvenance::local();
        assert!(!provenance.requires_disclosure());
        assert!(provenance.label().is_none());
        assert_eq!(provenance.metadata()["ai_generated"], Value::Bool(false));
    }

    #[test]
    fn generated_assets_are_labelled_and_marked() {
        let provenance = ContentProvenance::ai_generated("imagen-3.0-generate", Utc::now());
        assert!(provenance.requires_disclosure());
        assert_eq!(provenance.label(), Some(AI_DISCLOSURE_LABEL));
        let metadata = provenance.metadata();
        assert_eq!(metadata["ai_generated"], Value::Bool(true));
        assert_eq!(metadata["standard"], Value::from("EU AI Act Art. 50"));
        assert!(metadata["generated_at"].is_string());
    }

    #[test]
    fn edited_assets_are_also_disclosed() {
        let provenance = ContentProvenance::ai_edited("gemini-2.5-flash", Utc::now());
        assert!(provenance.requires_disclosure());
        assert_eq!(provenance.metadata()["ai_edited"], Value::Bool(true));
    }
}
