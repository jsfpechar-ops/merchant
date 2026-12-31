//! Event-sink binary. The consumer, archive and health probe live in
//! [`sc_event_sink::service`] so `merchant serve --role event-sink` runs the same startup path.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _telemetry = sc_telemetry::init("sc-event-sink")?;
    sc_event_sink::service::run().await
}
