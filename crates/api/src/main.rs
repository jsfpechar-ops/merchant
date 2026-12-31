//! Control-plane API binary (`docs/ARCHITECTURE.md` §3). The body lives in [`sc_api::service`] so
//! `merchant serve --role api` runs the same startup path.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _telemetry = sc_telemetry::init("sc-api")?;
    sc_api::service::run().await
}
