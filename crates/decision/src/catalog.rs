//! Placement candidates for `POST /v1/decide`.
//!
//! The catalog is loaded once at start-up from `DECISION_CATALOG_PATH` (or built in code by
//! tests). Candidates of a placement are listed in priority order: the first eligible paid
//! candidate wins, and the single `is_house_fallback` candidate serves when no paid candidate can.

use crate::caps::FrequencyCaps;
use sc_core::event::PageType;
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("catalog is not valid JSON for the decision schema: {0}")]
    Parse(String),
    #[error("placement {tenant_id}/{shop_id}/{placement_id} is listed more than once")]
    DuplicatePlacement {
        tenant_id: u64,
        shop_id: u64,
        placement_id: u64,
    },
    #[error("{0}")]
    Invalid(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PlacementKey {
    pub tenant_id: u64,
    pub shop_id: u64,
    pub placement_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub campaign_id: u64,
    pub line_item_id: u64,
    pub creative_id: u64,
    pub sponsor_id: u64,
    #[serde(default)]
    pub budget_minor: i64,
    #[serde(default)]
    pub freq_cap: FrequencyCaps,
    #[serde(default)]
    pub pacing_per_minute: Option<u32>,
    #[serde(default)]
    pub brand_cap_per_day: Option<u32>,
    #[serde(default)]
    pub strict_cap: bool,
    #[serde(default)]
    pub holdout_experiment_id: u64,
    #[serde(default)]
    pub holdout_bp: u16,
    #[serde(default)]
    pub is_house_fallback: bool,
    #[serde(default)]
    pub page_types: Vec<PageType>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub countries: Vec<String>,
}

impl Candidate {
    fn has_pacing_or_caps(&self) -> bool {
        self.budget_minor != 0
            || !self.freq_cap.is_empty()
            || self.pacing_per_minute.is_some()
            || self.brand_cap_per_day.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementConfig {
    pub tenant_id: u64,
    pub shop_id: u64,
    pub placement_id: u64,
    #[serde(default)]
    pub candidates: Vec<Candidate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogFile {
    #[serde(default)]
    placements: Vec<PlacementConfig>,
}

#[derive(Debug, Clone, Default)]
pub struct DecisionCatalog {
    placements: HashMap<PlacementKey, Vec<Candidate>>,
}

impl DecisionCatalog {
    pub fn from_json(bytes: &[u8]) -> Result<Self, CatalogError> {
        let file: CatalogFile =
            serde_json::from_slice(bytes).map_err(|err| CatalogError::Parse(err.to_string()))?;
        Self::from_placements(file.placements)
    }

    pub fn from_placements(placements: Vec<PlacementConfig>) -> Result<Self, CatalogError> {
        let mut map = HashMap::with_capacity(placements.len());
        for mut placement in placements {
            validate_ids(&placement)?;
            for candidate in &placement.candidates {
                validate_candidate(&placement, candidate)?;
            }
            for candidate in &mut placement.candidates {
                for country in &mut candidate.countries {
                    country.make_ascii_uppercase();
                }
            }
            if placement
                .candidates
                .iter()
                .filter(|c| c.is_house_fallback)
                .count()
                > 1
            {
                return Err(CatalogError::Invalid(format!(
                    "placement {}/{}/{} lists more than one house fallback",
                    placement.tenant_id, placement.shop_id, placement.placement_id
                )));
            }
            let key = PlacementKey {
                tenant_id: placement.tenant_id,
                shop_id: placement.shop_id,
                placement_id: placement.placement_id,
            };
            if map.insert(key, placement.candidates).is_some() {
                return Err(CatalogError::DuplicatePlacement {
                    tenant_id: key.tenant_id,
                    shop_id: key.shop_id,
                    placement_id: key.placement_id,
                });
            }
        }
        Ok(Self { placements: map })
    }

    pub fn candidates(&self, key: PlacementKey) -> Option<&[Candidate]> {
        self.placements.get(&key).map(Vec::as_slice)
    }

    pub fn placement_count(&self) -> usize {
        self.placements.len()
    }
}

fn validate_ids(placement: &PlacementConfig) -> Result<(), CatalogError> {
    if placement.tenant_id == 0 || placement.shop_id == 0 || placement.placement_id == 0 {
        return Err(CatalogError::Invalid(
            "tenant_id, shop_id and placement_id must be greater than zero".into(),
        ));
    }
    Ok(())
}

fn validate_candidate(
    placement: &PlacementConfig,
    candidate: &Candidate,
) -> Result<(), CatalogError> {
    let location = format!(
        "placement {}/{}/{} line item {}",
        placement.tenant_id, placement.shop_id, placement.placement_id, candidate.line_item_id
    );
    if candidate.budget_minor < 0 {
        return Err(CatalogError::Invalid(format!(
            "{location}: budget_minor must not be negative"
        )));
    }
    if candidate.holdout_bp > 10_000 {
        return Err(CatalogError::Invalid(format!(
            "{location}: holdout_bp must be 0..=10000"
        )));
    }
    if candidate.brand_cap_per_day.is_some() && candidate.sponsor_id == 0 {
        return Err(CatalogError::Invalid(format!(
            "{location}: brand_cap_per_day needs a sponsor_id"
        )));
    }
    if candidate.is_house_fallback && candidate.has_pacing_or_caps() {
        return Err(CatalogError::Invalid(format!(
            "{location}: the house fallback is always eligible and cannot carry budget or caps"
        )));
    }
    if candidate
        .countries
        .iter()
        .any(|country| country.len() != 2 || !country.chars().all(|ch| ch.is_ascii_alphabetic()))
    {
        return Err(CatalogError::Invalid(format!(
            "{location}: countries must contain only 2-letter ISO-3166 alpha-2 codes"
        )));
    }
    Ok(())
}

pub fn house_candidate(candidates: &[Candidate]) -> Option<&Candidate> {
    candidates
        .iter()
        .find(|candidate| candidate.is_house_fallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "placements": [{
        "tenant_id": 10, "shop_id": 20, "placement_id": 1,
        "candidates": [
          {"campaign_id": 200, "line_item_id": 300, "creative_id": 400, "sponsor_id": 9,
           "budget_minor": 100000, "freq_cap": {"per_day": 2}, "strict_cap": true,
           "holdout_experiment_id": 5, "holdout_bp": 500, "page_types": ["category"],
           "categories": ["running-shoes"]},
          {"campaign_id": 0, "line_item_id": 0, "creative_id": 401, "sponsor_id": 0,
           "is_house_fallback": true}
        ]
      }]
    }"#;

    #[test]
    fn loads_priority_ordered_candidates_from_json() -> Result<(), CatalogError> {
        let catalog = DecisionCatalog::from_json(SAMPLE.as_bytes())?;
        let key = PlacementKey {
            tenant_id: 10,
            shop_id: 20,
            placement_id: 1,
        };
        let candidates = catalog.candidates(key).expect("placement present");
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].line_item_id, 300);
        assert_eq!(candidates[0].freq_cap.per_day, Some(2));
        assert!(house_candidate(candidates).is_some_and(|h| h.creative_id == 401));
        assert_eq!(catalog.placement_count(), 1);
        Ok(())
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let bad = r#"{"placements":[{"tenant_id":1,"shop_id":1,"placement_id":1,"bogus":true}]}"#;
        assert!(matches!(
            DecisionCatalog::from_json(bad.as_bytes()),
            Err(CatalogError::Parse(_))
        ));
    }

    #[test]
    fn rejects_zero_ids_and_out_of_range_holdout() {
        let zero = r#"{"placements":[{"tenant_id":0,"shop_id":1,"placement_id":1}]}"#;
        assert!(DecisionCatalog::from_json(zero.as_bytes()).is_err());

        let holdout = r#"{"placements":[{"tenant_id":1,"shop_id":1,"placement_id":1,
            "candidates":[{"campaign_id":1,"line_item_id":1,"creative_id":1,"sponsor_id":1,
            "holdout_bp":10001}]}]}"#;
        assert!(DecisionCatalog::from_json(holdout.as_bytes()).is_err());
    }

    #[test]
    fn rejects_negative_budget_and_brand_cap_without_sponsor() {
        let negative = r#"{"placements":[{"tenant_id":1,"shop_id":1,"placement_id":1,
            "candidates":[{"campaign_id":1,"line_item_id":1,"creative_id":1,"sponsor_id":1,
            "budget_minor":-1}]}]}"#;
        assert!(DecisionCatalog::from_json(negative.as_bytes()).is_err());

        let brand = r#"{"placements":[{"tenant_id":1,"shop_id":1,"placement_id":1,
            "candidates":[{"campaign_id":1,"line_item_id":1,"creative_id":1,"sponsor_id":0,
            "brand_cap_per_day":10}]}]}"#;
        assert!(DecisionCatalog::from_json(brand.as_bytes()).is_err());
    }

    #[test]
    fn house_fallback_cannot_carry_budget_or_caps() {
        let capped_house = r#"{"placements":[{"tenant_id":1,"shop_id":1,"placement_id":1,
            "candidates":[{"campaign_id":0,"line_item_id":0,"creative_id":1,"sponsor_id":0,
            "is_house_fallback":true,"budget_minor":5}]}]}"#;
        assert!(DecisionCatalog::from_json(capped_house.as_bytes()).is_err());
    }

    #[test]
    fn country_codes_are_normalized_and_validated() {
        let catalog_for = |countries: serde_json::Value| {
            let bytes = serde_json::to_vec(&serde_json::json!({
                "placements": [{
                    "tenant_id": 1,
                    "shop_id": 1,
                    "placement_id": 1,
                    "candidates": [{
                        "campaign_id": 1,
                        "line_item_id": 1,
                        "creative_id": 1,
                        "sponsor_id": 1,
                        "countries": countries,
                    }],
                }],
            }))
            .expect("catalog JSON");
            DecisionCatalog::from_json(&bytes)
        };

        let catalog = catalog_for(serde_json::json!(["cz", "sk"])).expect("valid countries");
        let candidates = catalog
            .candidates(PlacementKey {
                tenant_id: 1,
                shop_id: 1,
                placement_id: 1,
            })
            .expect("placement");
        assert_eq!(candidates[0].countries, vec!["CZ", "SK"]);

        for countries in [serde_json::json!(["CZE"]), serde_json::json!([""])] {
            assert!(matches!(
                catalog_for(countries),
                Err(CatalogError::Invalid(_))
            ));
        }
    }

    #[test]
    fn duplicate_placements_are_rejected() {
        let dup = r#"{"placements":[
            {"tenant_id":1,"shop_id":1,"placement_id":1},
            {"tenant_id":1,"shop_id":1,"placement_id":1}]}"#;
        assert!(matches!(
            DecisionCatalog::from_json(dup.as_bytes()),
            Err(CatalogError::DuplicatePlacement { .. })
        ));
    }

    #[test]
    fn empty_catalog_has_no_placements() {
        let catalog = DecisionCatalog::from_json(b"{}").expect("empty catalog");
        assert_eq!(catalog.placement_count(), 0);
        assert!(catalog
            .candidates(PlacementKey {
                tenant_id: 1,
                shop_id: 1,
                placement_id: 1
            })
            .is_none());
    }

    #[test]
    fn at_most_one_house_candidate_per_placement() {
        let house = r#"{"campaign_id":0,"line_item_id":0,"creative_id":1,"sponsor_id":0,
            "is_house_fallback":true}"#;
        let two_houses = format!(
            r#"{{"placements":[{{"tenant_id":1,"shop_id":1,"placement_id":1,
            "candidates":[{house},{house}]}}]}}"#
        );
        assert!(DecisionCatalog::from_json(two_houses.as_bytes()).is_err());
    }
}
