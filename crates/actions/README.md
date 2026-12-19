# sc-actions

The typed action layer and policy engine (`docs/AGENTIC.md` §2).

Every change anyone can make — from the dashboard, the REST API, the Advisor, Autopilot or an MCP
client — is a named action in `ActionRegistry`, with a JSON Schema, a risk class
(`observe`/`low`/`medium`/`high`), a dry-run diff and an undo payload. `PolicyEngine::decide`
combines the shop's autonomy level (`advisor`/`copilot`/`autopilot`), the risk class and the actor
into `Auto`, `Ask` or `Forbid`, and appends every decision to `action_executions`.

**Hard limits are non-overridable.** No autonomy level, token or model output can:
change a product price, discount or stock; publish a discount the catalog cannot support; exceed a
sponsor's contracted budget; target a checkout or payment page; or publish a creative that failed
its checks.

## Layout

| File | What it holds |
|---|---|
| `src/registry.rs` | the 29 registered actions, in deterministic order, with JSON Schemas |
| `src/risk.rs` | risk classes, autonomy levels, actors, `PolicyDecision`, `HardLimit` |
| `src/policy.rs` | the policy matrix, hard-limit checks, claims verification, guardrails |
| `src/layer.rs` | dry run, apply, approve, undo, `authorize_and_log` and the change log |
| `src/store.rs` | `action_executions` + `ai_usage_ledger` (Postgres and in-memory) |
| `src/diff.rs` | `ActionDiff`, `diff_sha256` (the hash an MCP confirmation token is bound to) |
| `src/read.rs` | the read-only tool catalogue used by the Advisor and MCP |

## How to run

```sh
cargo test -p sc-actions       # policy matrix, hard limits, undo, append-only log
cargo clippy -p sc-actions --all-targets -- -D warnings
```

No database is needed: `MemoryActionStore` + `MemoryDomainStore` drive every unit test, and the
`PostgresActionStore` path is exercised by the `integration` CI job.
