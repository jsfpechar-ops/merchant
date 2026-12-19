//! Deterministic seeded Beta-Bernoulli Thompson sampling for creative rotation
//! (`docs/AGENTIC.md` §3 "Creative rotation").
//!
//! Every selection is reproducible from `(arms, seed)` and logs the **propensity** — the
//! probability the chosen arm was picked with — so a new policy can be evaluated offline on past
//! data with inverse propensity scoring before it goes live. The propensity is strictly inside
//! `(0.0, 1.0]` because of a configurable exploration floor: an arm that is never chosen cannot be
//! evaluated, and a zero propensity would make IPS divide by zero.

use serde::{Deserialize, Serialize};

/// One arm's observed outcomes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmStats {
    pub arm_id: i64,
    pub successes: u64,
    pub trials: u64,
}

impl ArmStats {
    pub fn new(arm_id: i64, successes: u64, trials: u64) -> Self {
        Self {
            arm_id,
            successes: successes.min(trials),
            trials,
        }
    }

    pub fn failures(&self) -> u64 {
        self.trials.saturating_sub(self.successes)
    }

    /// Posterior mean of the Beta(1 + successes, 1 + failures) arm.
    pub fn posterior_mean(&self) -> f64 {
        (self.successes as f64 + 1.0) / (self.trials as f64 + 2.0)
    }

    /// `alpha` and `beta` of the posterior as integers, for `bandit_snapshots`.
    pub fn posterior(&self) -> (i64, i64) {
        (
            i64::try_from(self.successes)
                .unwrap_or(i64::MAX)
                .saturating_add(1),
            i64::try_from(self.failures())
                .unwrap_or(i64::MAX)
                .saturating_add(1),
        )
    }
}

/// The chosen arm and the probability it was chosen with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmSelection {
    pub arm_id: i64,
    /// Strictly bounded in `(0.0, 1.0]` with an exploration floor (e.g. `>= 0.05`) so IPS stays
    /// unbiased.
    pub propensity: f32,
}

impl ArmSelection {
    /// The `propensity` column value for `bandit_snapshots`.
    pub fn propensity_bp(&self) -> i64 {
        i64::from((self.propensity * 10_000.0).round() as i32)
    }
}

/// Small, fast, fully deterministic generator (SplitMix64). No `rand` dependency, no OS entropy, so
/// the same seed produces the same decisions on every machine and in every test run.
#[derive(Debug, Clone)]
pub struct SeededRng {
    state: u64,
}

impl SeededRng {
    pub fn new(seed: u64) -> Self {
        Self {
            state: seed.wrapping_add(0x9E37_79B9_7F4A_7C15),
        }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `(0, 1]`: never exactly zero, so a logarithm is always defined.
    pub fn next_f64(&mut self) -> f64 {
        let bits = self.next_u64() >> 11;
        (bits as f64 + 1.0) / ((1_u64 << 53) as f64 + 1.0)
    }
}

fn sample_gamma(rng: &mut SeededRng, shape: f64) -> f64 {
    // Marsaglia & Tsang (2000). Shapes below 1 are boosted and corrected.
    if shape < 1.0 {
        let u = rng.next_f64();
        return sample_gamma(rng, shape + 1.0) * u.powf(1.0 / shape);
    }
    let d = shape - 1.0 / 3.0;
    let c = 1.0 / (9.0 * d).sqrt();
    loop {
        let mut x;
        let mut v;
        loop {
            let u1 = rng.next_f64();
            let u2 = rng.next_f64();
            x = (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos();
            v = 1.0 + c * x;
            if v > 0.0 {
                break;
            }
        }
        v = v * v * v;
        let u = rng.next_f64();
        if u < 1.0 - 0.0331 * x.powi(4) {
            return d * v;
        }
        if u.ln() < 0.5 * x * x + d * (1.0 - v + v.ln()) {
            return d * v;
        }
    }
}

/// Samples `Beta(alpha, beta)` for one arm.
fn sample_beta(rng: &mut SeededRng, alpha: f64, beta: f64) -> f64 {
    let x = sample_gamma(rng, alpha);
    let y = sample_gamma(rng, beta);
    if x + y <= 0.0 {
        0.5
    } else {
        x / (x + y)
    }
}

/// Probability of picking each arm, from a softmax over posterior means. The temperature widens the
/// distribution while data is thin, so a warm-up arm still gets a measurable propensity.
fn propensities(arms: &[ArmStats], exploration_floor: f32) -> Vec<f32> {
    let total_trials: f64 = arms.iter().map(|arm| arm.trials as f64).sum();
    let temperature = (1.0 + total_trials).sqrt().max(1.0);
    let scaled: Vec<f64> = arms
        .iter()
        .map(|arm| (arm.posterior_mean() / temperature).exp())
        .collect();
    let sum: f64 = scaled.iter().sum();
    let mut probabilities: Vec<f32> = if sum > 0.0 {
        scaled.iter().map(|value| (value / sum) as f32).collect()
    } else {
        vec![1.0 / arms.len() as f32; arms.len()]
    };

    let floor = exploration_floor.clamp(f32::MIN_POSITIVE, 1.0);
    for probability in probabilities.iter_mut() {
        *probability = probability.clamp(floor, 1.0);
    }
    let total: f32 = probabilities.iter().sum();
    if total > 0.0 {
        for probability in probabilities.iter_mut() {
            *probability = (*probability / total).clamp(floor.min(1.0), 1.0);
        }
    }
    probabilities
}

/// Selects one arm with Thompson sampling and reports the propensity it was chosen with.
pub fn select_thompson_arm(
    arms: &[ArmStats],
    seed: u64,
    exploration_floor: f32,
) -> anyhow::Result<ArmSelection> {
    if arms.is_empty() {
        anyhow::bail!("no arms to choose from");
    }
    if !(0.0..1.0).contains(&exploration_floor) || exploration_floor <= 0.0 {
        anyhow::bail!("exploration_floor must be in (0.0, 1.0)");
    }

    let probabilities = propensities(arms, exploration_floor);
    let mut rng = SeededRng::new(seed);
    let mut best: Option<(usize, f64)> = None;
    for (index, arm) in arms.iter().enumerate() {
        let (alpha, beta) = arm.posterior();
        let sample = sample_beta(&mut rng, alpha as f64, beta as f64);
        match best {
            Some((_, best_sample)) if sample <= best_sample => {}
            _ => best = Some((index, sample)),
        }
    }

    let (index, _) = best.ok_or_else(|| anyhow::anyhow!("no arm could be sampled"))?;
    let propensity = probabilities
        .get(index)
        .copied()
        .unwrap_or(exploration_floor)
        .clamp(exploration_floor, 1.0);
    Ok(ArmSelection {
        arm_id: arms[index].arm_id,
        propensity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arms() -> Vec<ArmStats> {
        vec![
            ArmStats::new(11, 40, 400),
            ArmStats::new(12, 120, 400),
            ArmStats::new(13, 0, 0),
        ]
    }

    #[test]
    fn selection_is_deterministic_for_a_seed() {
        let first = select_thompson_arm(&arms(), 42, 0.05).expect("selection");
        let second = select_thompson_arm(&arms(), 42, 0.05).expect("selection");
        assert_eq!(first, second);
    }

    #[test]
    fn propensity_is_bounded_and_above_the_floor() {
        for seed in 0..200 {
            let selection = select_thompson_arm(&arms(), seed, 0.05).expect("selection");
            assert!(
                selection.propensity >= 0.05,
                "propensity {} is below the floor",
                selection.propensity
            );
            assert!(selection.propensity <= 1.0);
            assert!(selection.propensity_bp() >= 500);
            assert!(selection.propensity_bp() <= 10_000);
        }
    }

    #[test]
    fn a_clearly_better_arm_is_chosen_most_of_the_time() {
        let arms = vec![ArmStats::new(1, 5, 400), ArmStats::new(2, 300, 400)];
        let mut chosen_second = 0;
        let runs = 200;
        for seed in 0..runs {
            let selection = select_thompson_arm(&arms, seed, 0.05).expect("selection");
            if selection.arm_id == 2 {
                chosen_second += 1;
            }
        }
        assert!(chosen_second > runs * 9 / 10);
    }

    #[test]
    fn an_unobserved_arm_still_gets_explored() {
        let arms = vec![ArmStats::new(1, 300, 300), ArmStats::new(2, 0, 0)];
        let mut explored = 0;
        for seed in 0..500 {
            if select_thompson_arm(&arms, seed, 0.05)
                .expect("selection")
                .arm_id
                == 2
            {
                explored += 1;
            }
        }
        assert!(explored > 0, "a fresh arm must still be tried");
    }

    #[test]
    fn empty_arms_and_bad_floors_are_rejected() {
        assert!(select_thompson_arm(&[], 1, 0.05).is_err());
        assert!(select_thompson_arm(&arms(), 1, 0.0).is_err());
        assert!(select_thompson_arm(&arms(), 1, 1.5).is_err());
    }

    #[test]
    fn posterior_counts_are_integers_for_bandit_snapshots() {
        assert_eq!(ArmStats::new(1, 2, 5).posterior(), (3, 4));
        assert_eq!(ArmStats::new(1, 0, 0).posterior(), (1, 1));
    }

    #[test]
    fn the_generator_never_returns_zero() {
        let mut rng = SeededRng::new(7);
        for _ in 0..10_000 {
            assert!(rng.next_f64() > 0.0);
        }
    }
}
