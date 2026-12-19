//! Standard OpenTelemetry metrics shared across `collector`, `event-sink`, `api`, and `workers`.
//!
//! Synthetic slot health (`04g`) also reports here: a degraded placement is an operational signal,
//! not a log line a human has to grep for.
//!
//! Metric names match the Grafana dashboard (`deploy/grafana/dashboards/pipeline.json`)
//! and SLO burn-rate alerts (`deploy/grafana/alerts/pipeline.yaml`).

use opentelemetry::metrics::{Counter, Gauge, Histogram};
use opentelemetry::{global, KeyValue};

#[derive(Clone)]
pub struct PipelineMetrics {
    http_requests_total: Counter<u64>,
    http_request_duration_seconds: Histogram<f64>,
    rejected_events_total: Counter<u64>,
    nats_publish_errors_total: Counter<u64>,
    spool_size: Gauge<u64>,
    consumer_lag: Gauge<u64>,
    clickhouse_insert_duration_seconds: Histogram<f64>,
    clickhouse_batch_size: Histogram<u64>,
    events_inserted_total: Counter<u64>,
}

impl PipelineMetrics {
    pub fn new(scope: &'static str) -> Self {
        let meter = global::meter(scope);
        Self {
            http_requests_total: meter
                .u64_counter("sc_http_requests_total")
                .with_description("Total HTTP requests handled per route and status")
                .build(),
            http_request_duration_seconds: meter
                .f64_histogram("sc_http_request_duration_seconds")
                .with_description("HTTP request latency in seconds per route")
                .with_unit("s")
                .build(),
            rejected_events_total: meter
                .u64_counter("sc_collector_rejected_events_total")
                .with_description("Rejected incoming event batches by validation reason")
                .build(),
            nats_publish_errors_total: meter
                .u64_counter("sc_collector_nats_publish_errors_total")
                .with_description("Failed NATS JetStream publish attempts")
                .build(),
            spool_size: meter
                .u64_gauge("sc_collector_spool_size")
                .with_description("Number of event batches spooled to local disk awaiting NATS")
                .build(),
            consumer_lag: meter
                .u64_gauge("sc_sink_consumer_lag")
                .with_description("Pending JetStream messages awaiting ClickHouse insertion")
                .build(),
            clickhouse_insert_duration_seconds: meter
                .f64_histogram("sc_sink_clickhouse_insert_duration_seconds")
                .with_description("Duration of ClickHouse batch inserts in seconds")
                .with_unit("s")
                .build(),
            clickhouse_batch_size: meter
                .u64_histogram("sc_sink_clickhouse_batch_size")
                .with_description("Number of events written per ClickHouse insert batch")
                .build(),
            events_inserted_total: meter
                .u64_counter("sc_sink_events_inserted_total")
                .with_description("Total events successfully persisted to ClickHouse")
                .build(),
        }
    }

    pub fn record_http_request(&self, route: &'static str, status: u16, duration_secs: f64) {
        let attrs = [
            KeyValue::new("route", route),
            KeyValue::new("status", status.to_string()),
            KeyValue::new("status_class", format!("{}xx", status / 100)),
        ];
        self.http_requests_total.add(1, &attrs);
        self.http_request_duration_seconds
            .record(duration_secs, &attrs);
    }

    pub fn record_rejected_event(&self, reason: &'static str) {
        self.rejected_events_total
            .add(1, &[KeyValue::new("reason", reason)]);
    }

    pub fn record_nats_publish_error(&self) {
        self.nats_publish_errors_total.add(1, &[]);
    }

    pub fn set_spool_size(&self, pending_files: u64) {
        self.spool_size.record(pending_files, &[]);
    }

    pub fn set_consumer_lag(&self, pending_messages: u64) {
        self.consumer_lag.record(pending_messages, &[]);
    }

    pub fn record_clickhouse_insert(&self, batch_len: u64, duration_secs: f64) {
        self.clickhouse_batch_size.record(batch_len, &[]);
        self.clickhouse_insert_duration_seconds
            .record(duration_secs, &[]);
        self.events_inserted_total.add(batch_len, &[]);
    }
}

/// Emits one `sc_slot_health_degraded` sample for a placement whose storefront error rate is too
/// high. Kept as a free function so the worker does not need to own a metrics scope.
pub fn slot_health_degraded(tenant_id: i64, shop_id: i64, placement_id: i64, error_rate_bp: u32) {
    let meter = global::meter("sc-workers");
    let gauge = meter
        .u64_gauge("sc_slot_health_degraded")
        .with_description("Placement error rate in basis points when it crosses the degraded floor")
        .build();
    gauge.record(
        u64::from(error_rate_bp),
        &[
            KeyValue::new("tenant_id", tenant_id.to_string()),
            KeyValue::new("shop_id", shop_id.to_string()),
            KeyValue::new("placement_id", placement_id.to_string()),
        ],
    );
}
