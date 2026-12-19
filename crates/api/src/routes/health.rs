//! Liveness and readiness probes. Readiness verifies both data stores before reporting `200`.

use crate::AppState;
use axum::extract::State;
use axum::http::StatusCode;

pub async fn healthz() -> StatusCode {
    StatusCode::OK
}

pub async fn readyz(State(state): State<AppState>) -> (StatusCode, &'static str) {
    if let Err(error) = sc_db::health_check(&state.pool).await {
        tracing::warn!(%error, "readiness: Postgres unavailable");
        return (StatusCode::SERVICE_UNAVAILABLE, "postgres unavailable");
    }

    if let Err(error) = state.ch.query("SELECT 1").execute().await {
        tracing::warn!(%error, "readiness: ClickHouse unavailable");
        return (StatusCode::SERVICE_UNAVAILABLE, "clickhouse unavailable");
    }

    (StatusCode::OK, "ok")
}
