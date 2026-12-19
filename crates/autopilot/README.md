# sc-autopilot

The optimizers and jobs that keep a shop running (`docs/AGENTIC.md` §3). Everything here is plain,
seeded Rust: **no optimizer calls a model**, so an AI outage leaves targeting, rotation, detection,
rollback and replay fully working.

- **Thompson sampling** (`bandit.rs`): Beta-Bernoulli with a split-mix generator seeded per
  decision, so the same arms and seed always produce the same `ArmSelection`. The logged
  `propensity` is clamped into `(0.05, 1.0]`, which is what makes offline replay divide safely.
- **Contextual ranking** (`contextual.rs`, `ranker.rs`): LinUCB over a seven-feature context
  (page type, device, category bucket), sampled from a temperature-scaled softmax so the logged
  propensity is a real probability. The ranker enforces in-stock, relevance floor, category
  diversity and the slot limit before any bandit score is consulted.
- **Anomaly detection** (`anomaly.rs`): hour-of-week median baseline, so a quiet Sunday is never an
  incident. Thin history is never an alert; the detector only observes.
- **Creative fatigue** (`fatigue.rs`): compares a creative's click rate with its own first week and
  the pooled prior, and only proposes a refresh — the proposal becomes a `medium` action.
- **Guardrails** (`guardrails.rs`): the daily `medium` change cap and the 48-hour sponsor-guarantee
  freeze downgrade `Auto` to `Ask`. A hard limit is never downgraded into an approval.
- **Holdout rollback** (`experiments.rs`): a treatment that underperforms past the significance
  threshold moves `Verifying → RolledBack`, calls `ActionLayer::undo` and marks the experiment
  `rolled_back`.
- **Offline IPS** (`ips.rs`, `bin/replay_ips.rs`): clipped (`MAX_WEIGHT = 10`) self-normalised
  inverse propensity scoring, so a candidate policy can be judged before anyone switches it on.

```sh
cargo test -p sc-autopilot
sc-replay-ips --days=30   # needs DATABASE_URL and the ClickHouse env vars
```

`crates/workers` runs `run_anomaly_loop`, `run_fatigue_loop` and `run_holdout_loop` against the
same shutdown signal as every other worker loop.
