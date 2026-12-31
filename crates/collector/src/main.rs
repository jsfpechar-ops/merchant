//! Collector binary. The intake body lives in [`sc_collector::service`] so
//! `merchant serve --role collector` runs the same startup path.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _telemetry = sc_telemetry::init("sc-collector")?;
    sc_collector::service::run().await
}
