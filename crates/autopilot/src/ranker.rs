//! The constrained product ranker (`docs/AGENTIC.md` §3 "Product ranking in carousels").
//!
//! The bandit proposes; these constraints decide. In-stock only, a relevance floor, no duplicate
//! products and no more than `max_per_category` from one category, so a carousel never shows four
//! variants of the same product. Margin weighting is optional and stays in integer basis points.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProductCandidate {
    pub ext_id: String,
    pub category: String,
    pub in_stock: bool,
    /// Relevance of the product to the page context, in basis points (`0..=10_000`).
    pub relevance_bp: u32,
    /// The bandit's expected engagement for this context, in basis points.
    pub score_bp: u32,
    /// Optional margin weight input, in integer minor units.
    pub margin_minor: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankerConstraints {
    pub min_relevance_bp: u32,
    pub max_per_category: usize,
    pub limit: usize,
    /// `0` disables margin weighting: the ranker then follows engagement only.
    pub margin_weight_bp: u32,
}

impl Default for RankerConstraints {
    fn default() -> Self {
        Self {
            min_relevance_bp: 2_000,
            max_per_category: 2,
            limit: 8,
            margin_weight_bp: 0,
        }
    }
}

impl RankerConstraints {
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.limit == 0 {
            anyhow::bail!("limit must be at least 1");
        }
        if self.max_per_category == 0 {
            anyhow::bail!("max_per_category must be at least 1");
        }
        if self.min_relevance_bp > 10_000 {
            anyhow::bail!("min_relevance_bp must be within 0..=10_000");
        }
        if self.margin_weight_bp > 10_000 {
            anyhow::bail!("margin_weight_bp must be within 0..=10_000");
        }
        Ok(())
    }
}

/// Final score: engagement plus an optional, bounded margin bonus.
fn score_of(
    candidate: &ProductCandidate,
    max_margin_minor: i64,
    constraints: &RankerConstraints,
) -> u64 {
    let engagement = u64::from(candidate.score_bp.min(10_000));
    if constraints.margin_weight_bp == 0 || max_margin_minor <= 0 {
        return engagement;
    }
    let margin = candidate.margin_minor.max(0).min(max_margin_minor);
    let margin_bp = (margin as u128 * 10_000 / max_margin_minor as u128) as u64;
    let bonus = margin_bp * u64::from(constraints.margin_weight_bp.min(10_000)) / 10_000;
    engagement + bonus
}

/// Ranks products for one carousel slot.
pub fn rank_products(
    candidates: &[ProductCandidate],
    constraints: &RankerConstraints,
) -> anyhow::Result<Vec<ProductCandidate>> {
    constraints.validate()?;
    let max_margin = candidates
        .iter()
        .map(|candidate| candidate.margin_minor.max(0))
        .max()
        .unwrap_or(0);

    let mut eligible: Vec<(u64, &ProductCandidate)> = candidates
        .iter()
        .filter(|candidate| candidate.in_stock)
        .filter(|candidate| candidate.relevance_bp >= constraints.min_relevance_bp)
        .map(|candidate| (score_of(candidate, max_margin, constraints), candidate))
        .collect();

    eligible.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| right.1.relevance_bp.cmp(&left.1.relevance_bp))
            .then_with(|| left.1.ext_id.cmp(&right.1.ext_id))
    });

    let mut seen_products: Vec<&str> = Vec::new();
    let mut per_category: std::collections::BTreeMap<&str, usize> =
        std::collections::BTreeMap::new();
    let mut ranked = Vec::new();
    for (_, candidate) in eligible {
        if ranked.len() >= constraints.limit {
            break;
        }
        if seen_products.contains(&candidate.ext_id.as_str()) {
            continue;
        }
        let used = per_category
            .get(candidate.category.as_str())
            .copied()
            .unwrap_or(0);
        if used >= constraints.max_per_category {
            continue;
        }
        per_category.insert(candidate.category.as_str(), used + 1);
        seen_products.push(candidate.ext_id.as_str());
        ranked.push(candidate.clone());
    }
    Ok(ranked)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn product(
        ext_id: &str,
        category: &str,
        stock: bool,
        relevance_bp: u32,
        score_bp: u32,
    ) -> ProductCandidate {
        ProductCandidate {
            ext_id: ext_id.to_string(),
            category: category.to_string(),
            in_stock: stock,
            relevance_bp,
            score_bp,
            margin_minor: 0,
        }
    }

    #[test]
    fn out_of_stock_products_never_rank() {
        let candidates = vec![
            product("A", "garden", false, 9_000, 9_000),
            product("B", "garden", true, 8_000, 8_000),
        ];
        let ranked = rank_products(&candidates, &RankerConstraints::default()).expect("ranked");
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].ext_id, "B");
    }

    #[test]
    fn the_relevance_floor_is_enforced() {
        let candidates = vec![
            product("A", "garden", true, 500, 9_500),
            product("B", "garden", true, 4_000, 1_000),
        ];
        let ranked = rank_products(&candidates, &RankerConstraints::default()).expect("ranked");
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].ext_id, "B");
    }

    #[test]
    fn variant_diversity_is_enforced_per_category() {
        let candidates = vec![
            product("A1", "garden", true, 9_000, 9_000),
            product("A2", "garden", true, 8_900, 8_900),
            product("A3", "garden", true, 8_800, 8_800),
            product("B1", "tools", true, 7_000, 7_000),
        ];
        let constraints = RankerConstraints {
            max_per_category: 2,
            limit: 8,
            ..RankerConstraints::default()
        };
        let ranked = rank_products(&candidates, &constraints).expect("ranked");
        let garden = ranked
            .iter()
            .filter(|candidate| candidate.category == "garden")
            .count();
        assert_eq!(garden, 2);
        assert!(ranked.iter().any(|candidate| candidate.ext_id == "B1"));
    }

    #[test]
    fn duplicate_products_are_never_repeated() {
        let candidates = vec![
            product("A", "garden", true, 9_000, 9_000),
            product("A", "garden", true, 8_000, 8_000),
        ];
        let ranked = rank_products(&candidates, &RankerConstraints::default()).expect("ranked");
        assert_eq!(ranked.len(), 1);
    }

    #[test]
    fn the_limit_is_respected() {
        let candidates: Vec<ProductCandidate> = (0..20)
            .map(|index| {
                product(
                    &format!("P{index}"),
                    "garden",
                    true,
                    5_000,
                    5_000 + index as u32,
                )
            })
            .collect();
        let constraints = RankerConstraints {
            max_per_category: 20,
            limit: 5,
            ..RankerConstraints::default()
        };
        let ranked = rank_products(&candidates, &constraints).expect("ranked");
        assert_eq!(ranked.len(), 5);
    }

    #[test]
    fn margin_weighting_uses_integer_basis_points() {
        let mut high_margin = product("A", "garden", true, 5_000, 5_000);
        high_margin.margin_minor = 40_000;
        let mut low_margin = product("B", "garden", true, 5_000, 5_100);
        low_margin.margin_minor = 10_000;
        let constraints = RankerConstraints {
            margin_weight_bp: 5_000,
            ..RankerConstraints::default()
        };
        let ranked = rank_products(&[high_margin, low_margin], &constraints).expect("ranked");
        assert_eq!(ranked[0].ext_id, "A", "margin weight should lift A above B");
    }

    #[test]
    fn invalid_constraints_are_rejected() {
        assert!(rank_products(
            &[],
            &RankerConstraints {
                limit: 0,
                ..Default::default()
            }
        )
        .is_err());
        assert!(rank_products(
            &[],
            &RankerConstraints {
                max_per_category: 0,
                ..Default::default()
            }
        )
        .is_err());
    }
}
