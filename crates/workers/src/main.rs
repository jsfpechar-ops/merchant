//! Background workers binary (`docs/ARCHITECTURE.md` §3). The loops live in
//! [`sc_workers::service`] so `merchant serve --role workers` runs the same startup path.
//!
//! The subcommand is parsed before telemetry is initialised so a mistyped `replay-ivt` fails fast
//! without starting the daemon's exporters.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let command = sc_workers::sivt::parse_command(std::env::args().skip(1))?;
    let _telemetry = sc_telemetry::init("sc-workers")?;
    sc_workers::service::run(command).await
}
