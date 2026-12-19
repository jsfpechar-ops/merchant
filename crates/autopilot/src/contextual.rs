//! Contextual bandits for product ranking in carousels (`docs/AGENTIC.md` §3 "Product ranking").
//!
//! LinUCB over a small integer-friendly feature vector: in-stock stock, category, page type and
//! device. Rewards are clicks and add-to-carts. The matcher is plain Rust with a deterministic
//! seed, so no ML platform is needed and behaviour is reproducible in tests.

use crate::bandit::{ArmSelection, SeededRng};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Softmax temperature for the sampling distribution: exploration stays real when scores are close,
/// and a clearly better arm is still served to almost every shopper.
pub const SOFTMAX_TEMPERATURE: f64 = 0.25;

/// One arm's LinUCB state: `A` (d x d) and `b` (d).
#[derive(Debug, Clone, PartialEq)]
pub struct LinUcbArm {
    pub arm_id: i64,
    a: Vec<Vec<f64>>,
    b: Vec<f64>,
    updates: u64,
}

impl LinUcbArm {
    pub fn new(arm_id: i64, dimensions: usize) -> Self {
        let mut a = vec![vec![0.0; dimensions]; dimensions];
        for (index, row) in a.iter_mut().enumerate() {
            row[index] = 1.0;
        }
        Self {
            arm_id,
            a,
            b: vec![0.0; dimensions],
            updates: 0,
        }
    }

    pub fn updates(&self) -> u64 {
        self.updates
    }

    fn inverse_times(&self, vector: &[f64]) -> Option<Vec<f64>> {
        let dimensions = vector.len();
        if self.a.len() != dimensions {
            return None;
        }
        // Gauss-Jordan inversion of A, then A^-1 * x. Dimensions stay small (<= 16).
        let mut augmented = vec![vec![0.0_f64; dimensions * 2]; dimensions];
        for row in 0..dimensions {
            for column in 0..dimensions {
                augmented[row][column] = self.a[row][column];
            }
            augmented[row][dimensions + row] = 1.0;
        }
        for pivot in 0..dimensions {
            let mut best = pivot;
            for row in pivot + 1..dimensions {
                if augmented[row][pivot].abs() > augmented[best][pivot].abs() {
                    best = row;
                }
            }
            if augmented[best][pivot].abs() < 1e-12 {
                return None;
            }
            augmented.swap(pivot, best);
            let divisor = augmented[pivot][pivot];
            for value in augmented[pivot].iter_mut() {
                *value /= divisor;
            }
            for row in 0..dimensions {
                if row == pivot {
                    continue;
                }
                let factor = augmented[row][pivot];
                if factor.abs() < 1e-18 {
                    continue;
                }
                for column in 0..dimensions * 2 {
                    augmented[row][column] -= factor * augmented[pivot][column];
                }
            }
        }
        let mut result = vec![0.0_f64; dimensions];
        for row in 0..dimensions {
            for column in 0..dimensions {
                result[row] += augmented[row][dimensions + column] * vector[column];
            }
        }
        Some(result)
    }

    /// `theta . x` where `theta = A^-1 b`.
    fn mean(&self, context: &[f64]) -> f64 {
        let theta = match self.inverse_times(&self.b) {
            Some(theta) => theta,
            None => return 0.5,
        };
        theta
            .iter()
            .zip(context.iter())
            .map(|(theta, x)| theta * x)
            .sum()
    }

    /// `sqrt(x^T A^-1 x)`, the LinUCB exploration width.
    fn width(&self, context: &[f64]) -> f64 {
        match self.inverse_times(context) {
            Some(inverse) => inverse
                .iter()
                .zip(context.iter())
                .map(|(value, x)| value * x)
                .sum::<f64>()
                .max(0.0)
                .sqrt(),
            None => 0.0,
        }
    }

    fn update(&mut self, context: &[f64], reward: f64) {
        let dimensions = self.a.len();
        for row in 0..dimensions.min(context.len()) {
            for column in 0..dimensions.min(context.len()) {
                self.a[row][column] += context[row] * context[column];
            }
            self.b[row] += reward * context[row];
        }
        self.updates += 1;
    }
}

/// A contextual bandit over product arms.
#[derive(Debug, Clone)]
pub struct ContextualBandit {
    pub dimensions: usize,
    pub alpha: f64,
    arms: BTreeMap<i64, LinUcbArm>,
}

impl ContextualBandit {
    pub fn new(dimensions: usize, alpha: f64) -> Self {
        Self {
            dimensions,
            alpha: alpha.max(0.0),
            arms: BTreeMap::new(),
        }
    }

    pub fn arm(&mut self, arm_id: i64) -> &mut LinUcbArm {
        let dimensions = self.dimensions;
        self.arms
            .entry(arm_id)
            .or_insert_with(|| LinUcbArm::new(arm_id, dimensions))
    }

    pub fn arm_count(&self) -> usize {
        self.arms.len()
    }

    /// Chooses an arm from the allowed set. `floor` keeps the logged propensity strictly positive,
    /// exactly like the non-contextual selector.
    pub fn select(
        &mut self,
        context: &[f32],
        allowed: &[i64],
        seed: u64,
        floor: f32,
    ) -> anyhow::Result<ArmSelection> {
        if allowed.is_empty() {
            anyhow::bail!("no arms are allowed in this context");
        }
        if context.len() != self.dimensions {
            anyhow::bail!(
                "context has {} features, the bandit expects {}",
                context.len(),
                self.dimensions
            );
        }
        let features: Vec<f64> = context.iter().map(|value| f64::from(*value)).collect();

        let mut arms: Vec<i64> = allowed.to_vec();
        arms.sort_unstable();
        arms.dedup();

        let mut scores: Vec<(i64, f64)> = Vec::with_capacity(arms.len());
        for arm_id in &arms {
            let arm = self.arm(*arm_id).clone();
            let score = arm.mean(&features) + self.alpha * arm.width(&features);
            scores.push((*arm_id, score));
        }

        let max_score = scores
            .iter()
            .map(|(_, score)| *score)
            .fold(f64::NEG_INFINITY, f64::max);
        let weights: Vec<f64> = scores
            .iter()
            .map(|(_, score)| ((score - max_score) / SOFTMAX_TEMPERATURE).exp())
            .collect();
        let total: f64 = weights.iter().sum::<f64>().max(f64::MIN_POSITIVE);

        let mut rng = SeededRng::new(seed);
        let draw = rng.next_f64() * total;
        let mut cumulative = 0.0;
        let mut chosen = scores
            .first()
            .map(|(arm_id, _)| *arm_id)
            .ok_or_else(|| anyhow::anyhow!("no arm could be scored"))?;
        let mut chosen_weight = weights.first().copied().unwrap_or(1.0);
        for ((arm_id, _), weight) in scores.iter().zip(weights.iter()) {
            cumulative += weight;
            if draw <= cumulative {
                chosen = *arm_id;
                chosen_weight = *weight;
                break;
            }
        }

        let floor = floor.clamp(f32::MIN_POSITIVE, 1.0);
        let arm_id = chosen;
        let propensity = ((chosen_weight / total) as f32).clamp(floor, 1.0);

        Ok(ArmSelection { arm_id, propensity })
    }

    /// Rewards are clicks or add-to-carts, normalised to `0..=1`.
    pub fn reward(&mut self, arm_id: i64, context: &[f32], reward: f64) {
        let features: Vec<f64> = context.iter().map(|value| f64::from(*value)).collect();
        if features.len() != self.dimensions {
            return;
        }
        self.arm(arm_id).update(&features, reward.clamp(0.0, 1.0));
    }
}

/// The carousel context the ranker is conditioned on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageType {
    Home,
    Category,
    Product,
    Cart,
}

/// The feature vector: one-hot page type, one-hot device, and a coarse category bucket.
pub fn context_features(page_type: PageType, mobile: bool, category_bucket: u32) -> Vec<f32> {
    let page = match page_type {
        PageType::Home => [1.0, 0.0, 0.0, 0.0],
        PageType::Category => [0.0, 1.0, 0.0, 0.0],
        PageType::Product => [0.0, 0.0, 1.0, 0.0],
        PageType::Cart => [0.0, 0.0, 0.0, 1.0],
    };
    let device = if mobile { [0.0, 1.0] } else { [1.0, 0.0] };
    let bucket = (category_bucket.min(3) as f32) / 3.0;
    let mut features = Vec::with_capacity(7);
    features.extend(page);
    features.extend(device);
    features.push(bucket);
    features
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_is_deterministic_and_bounded() {
        let mut bandit = ContextualBandit::new(7, 0.3);
        let context = context_features(PageType::Home, false, 1);
        let first = bandit
            .select(&context, &[21, 22, 23], 7, 0.05)
            .expect("selection");
        let second = bandit
            .select(&context, &[22, 21, 23], 7, 0.05)
            .expect("selection");
        assert_eq!(first, second, "the same context and seed must agree");
        assert!(first.propensity >= 0.05 && first.propensity <= 1.0);
    }

    #[test]
    fn rewards_shift_the_choice() {
        let context = context_features(PageType::Category, true, 2);
        let mut bandit = ContextualBandit::new(7, 0.1);
        for _ in 0..40 {
            bandit.reward(22, &context, 1.0);
            bandit.reward(21, &context, 0.0);
        }
        let mut chosen_22 = 0;
        for seed in 0..100 {
            if bandit
                .select(&context, &[21, 22], seed, 0.05)
                .expect("selection")
                .arm_id
                == 22
            {
                chosen_22 += 1;
            }
        }
        assert!(chosen_22 > 80, "the rewarded arm should dominate");
    }

    #[test]
    fn only_allowed_arms_are_returned() {
        let mut bandit = ContextualBandit::new(7, 0.2);
        let context = context_features(PageType::Product, false, 0);
        for seed in 0..50 {
            let selection = bandit
                .select(&context, &[31, 32], seed, 0.05)
                .expect("selection");
            assert!(selection.arm_id == 31 || selection.arm_id == 32);
        }
        assert!(bandit.select(&context, &[], 1, 0.05).is_err());
    }

    #[test]
    fn a_wrong_context_length_is_rejected() {
        let mut bandit = ContextualBandit::new(7, 0.2);
        assert!(bandit.select(&[1.0, 0.0], &[1], 1, 0.05).is_err());
    }

    #[test]
    fn the_default_context_is_seven_features() {
        assert_eq!(
            context_features(PageType::Cart, true, 9).len(),
            7,
            "page one-hot + device one-hot + bucket"
        );
        assert_eq!(context_features(PageType::Home, false, 0)[3], 0.0);
    }
}
