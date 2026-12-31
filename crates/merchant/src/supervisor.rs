//! Combined-mode supervision for `merchant serve`: four role tasks in one process, one OS signal,
//! and a fixed shutdown order. Intake (`api`, `collector`, `workers`) stops first; `collector`
//! must finish its in-flight `POST /v1/e` publishes before the event sink settles its batch, so
//! every event accepted before shutdown reaches ClickHouse and the Parquet archive. Any role that
//! stops before shutdown is a failure: the whole process stops with it.

use std::future::Future;
use tokio::sync::watch;
use tokio::task::{JoinError, JoinHandle};

pub struct CombinedHandles {
    pub api: JoinHandle<anyhow::Result<()>>,
    pub collector: JoinHandle<anyhow::Result<()>>,
    pub event_sink: JoinHandle<anyhow::Result<()>>,
    pub workers: JoinHandle<anyhow::Result<()>>,
}

type RoleSlot = Option<JoinHandle<anyhow::Result<()>>>;
type RoleOutcome = Result<anyhow::Result<()>, JoinError>;

struct Roles {
    api: RoleSlot,
    collector: RoleSlot,
    event_sink: RoleSlot,
    workers: RoleSlot,
}

pub async fn wait_for_os_shutdown_signal() {
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate => {}
    }
    tracing::info!("shutdown signal received");
}

pub async fn supervise_combined(
    handles: CombinedHandles,
    intake_shutdown: watch::Sender<bool>,
    sink_shutdown: watch::Sender<bool>,
    external_shutdown: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    let mut roles = Roles {
        api: Some(handles.api),
        collector: Some(handles.collector),
        event_sink: Some(handles.event_sink),
        workers: Some(handles.workers),
    };
    tokio::pin!(external_shutdown);

    let unexpected = tokio::select! {
        () = &mut external_shutdown => None,
        outcome = join_role(&mut roles.api), if roles.api.is_some() => Some(("api", outcome)),
        outcome = join_role(&mut roles.collector), if roles.collector.is_some() => Some(("collector", outcome)),
        outcome = join_role(&mut roles.event_sink), if roles.event_sink.is_some() => Some(("event-sink", outcome)),
        outcome = join_role(&mut roles.workers), if roles.workers.is_some() => Some(("workers", outcome)),
    };

    match unexpected {
        None => {
            tracing::info!("merchant serve shutting down");
            finish(drain(&mut roles, &intake_shutdown, &sink_shutdown).await)
        }
        Some((name, outcome)) => {
            let primary = role_failure(name, outcome);
            tracing::error!(
                role = name,
                error = ?primary,
                "combined role stopped unexpectedly; shutting down the remaining roles"
            );
            let mut failures = vec![primary];
            failures.extend(drain(&mut roles, &intake_shutdown, &sink_shutdown).await);
            finish(failures)
        }
    }
}

async fn drain(
    roles: &mut Roles,
    intake_shutdown: &watch::Sender<bool>,
    sink_shutdown: &watch::Sender<bool>,
) -> Vec<anyhow::Error> {
    intake_shutdown.send_replace(true);
    let mut failures: Vec<anyhow::Error> = settle_role("collector", &mut roles.collector)
        .await
        .into_iter()
        .collect();
    sink_shutdown.send_replace(true);

    let (api, workers, event_sink) = tokio::join!(
        settle_role("api", &mut roles.api),
        settle_role("workers", &mut roles.workers),
        settle_role("event-sink", &mut roles.event_sink),
    );
    failures.extend(api);
    failures.extend(workers);
    failures.extend(event_sink);
    failures
}

fn finish(failures: Vec<anyhow::Error>) -> anyhow::Result<()> {
    let mut failures = failures.into_iter();
    let Some(primary) = failures.next() else {
        return Ok(());
    };
    for secondary in failures {
        tracing::error!(error = ?secondary, "additional role failure while shutting down");
    }
    Err(primary)
}

async fn join_role(slot: &mut RoleSlot) -> RoleOutcome {
    let Some(handle) = slot.as_mut() else {
        return std::future::pending().await;
    };
    let outcome = handle.await;
    *slot = None;
    outcome
}

async fn settle_role(name: &'static str, slot: &mut RoleSlot) -> Option<anyhow::Error> {
    let handle = slot.as_mut()?;
    let outcome = handle.await;
    *slot = None;
    match outcome {
        Ok(Ok(())) => None,
        outcome => Some(role_failure(name, outcome)),
    }
}

fn role_failure(name: &'static str, outcome: RoleOutcome) -> anyhow::Error {
    match outcome {
        Ok(Ok(())) => anyhow::anyhow!("role `{name}` exited unexpectedly"),
        Ok(Err(err)) => err.context(format!("role `{name}` failed")),
        Err(join) => anyhow::anyhow!("role `{name}` panicked: {join}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    type Log = Arc<Mutex<Vec<String>>>;

    #[derive(Clone, Copy)]
    enum Behavior {
        UntilShutdown,
        ExitOk,
        FailNow,
        PanicNow,
    }

    use Behavior::{ExitOk, FailNow, PanicNow, UntilShutdown};

    fn record(log: &Log, event: String) {
        log.lock().expect("supervisor test log").push(event);
    }

    fn spawn_role(
        name: &'static str,
        behavior: Behavior,
        mut shutdown: watch::Receiver<bool>,
        log: Log,
    ) -> JoinHandle<anyhow::Result<()>> {
        tokio::spawn(async move {
            match behavior {
                UntilShutdown => {
                    let _ = shutdown.wait_for(|&flag| flag).await;
                    record(&log, format!("{name}:shutdown-observed"));
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    record(&log, format!("{name}:stopped"));
                    Ok(())
                }
                ExitOk => {
                    record(&log, format!("{name}:exited"));
                    Ok(())
                }
                FailNow => {
                    record(&log, format!("{name}:failed"));
                    Err(anyhow::anyhow!("{name} boom"))
                }
                PanicNow => panic!("{name} exploded"),
            }
        })
    }

    async fn supervise(
        behaviors: [Behavior; 4],
        external: impl Future<Output = ()>,
    ) -> (anyhow::Result<()>, Vec<String>) {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let (intake_tx, intake_rx) = watch::channel(false);
        let (sink_tx, sink_rx) = watch::channel(false);
        let [api, collector, event_sink, workers] = behaviors;
        let handles = CombinedHandles {
            api: spawn_role("api", api, intake_rx.clone(), Arc::clone(&log)),
            collector: spawn_role("collector", collector, intake_rx.clone(), Arc::clone(&log)),
            event_sink: spawn_role("event-sink", event_sink, sink_rx, Arc::clone(&log)),
            workers: spawn_role("workers", workers, intake_rx, Arc::clone(&log)),
        };
        let result = supervise_combined(handles, intake_tx, sink_tx, external).await;
        let events = log.lock().expect("supervisor test log").clone();
        (result, events)
    }

    fn position(events: &[String], event: &str) -> usize {
        events
            .iter()
            .position(|recorded| recorded == event)
            .unwrap_or_else(|| panic!("missing event `{event}` in {events:?}"))
    }

    fn assert_all_stopped(events: &[String], names: &[&str]) {
        for name in names {
            position(events, &format!("{name}:stopped"));
        }
    }

    fn assert_intake_observed_before(events: &[String], collector_stopped: usize) {
        for name in ["api", "workers"] {
            assert!(
                position(events, &format!("{name}:shutdown-observed")) < collector_stopped,
                "{name} must observe intake shutdown before collector finishes: {events:?}"
            );
        }
    }

    #[tokio::test]
    async fn graceful_shutdown_stops_intake_then_collector_then_sink() {
        let external = tokio::time::sleep(Duration::from_millis(50));
        let (result, events) = supervise(
            [UntilShutdown, UntilShutdown, UntilShutdown, UntilShutdown],
            external,
        )
        .await;

        assert!(result.is_ok(), "graceful shutdown must succeed: {result:?}");
        assert_all_stopped(&events, &["api", "collector", "workers", "event-sink"]);
        let collector_stopped = position(&events, "collector:stopped");
        assert_intake_observed_before(&events, collector_stopped);
        assert!(
            collector_stopped < position(&events, "event-sink:shutdown-observed"),
            "event sink must be signalled only after collector stops: {events:?}"
        );
    }

    #[tokio::test]
    async fn unexpected_api_error_shuts_down_remaining_roles_and_names_api() {
        let (result, events) = supervise(
            [FailNow, UntilShutdown, UntilShutdown, UntilShutdown],
            std::future::pending(),
        )
        .await;

        let message = format!(
            "{:#}",
            result.expect_err("api failure must fail the supervisor")
        );
        assert!(message.contains("role `api` failed"), "{message}");
        assert!(message.contains("api boom"), "{message}");
        assert_all_stopped(&events, &["collector", "workers", "event-sink"]);
        assert!(
            position(&events, "collector:stopped")
                < position(&events, "event-sink:shutdown-observed"),
            "event sink must wait for collector: {events:?}"
        );
    }

    #[tokio::test]
    async fn unexpected_ok_exit_of_workers_is_an_error_naming_workers() {
        let (result, events) = supervise(
            [UntilShutdown, UntilShutdown, UntilShutdown, ExitOk],
            std::future::pending(),
        )
        .await;

        let message = format!("{:#}", result.expect_err("early workers exit must fail"));
        assert!(
            message.contains("role `workers` exited unexpectedly"),
            "{message}"
        );
        assert_all_stopped(&events, &["api", "collector", "event-sink"]);
        assert!(
            position(&events, "api:shutdown-observed") < position(&events, "collector:stopped"),
            "api must observe intake shutdown before collector finishes: {events:?}"
        );
    }

    #[tokio::test]
    async fn unexpected_exit_of_event_sink_signals_intake_and_names_event_sink() {
        let (result, events) = supervise(
            [UntilShutdown, UntilShutdown, ExitOk, UntilShutdown],
            std::future::pending(),
        )
        .await;

        let message = format!("{:#}", result.expect_err("early event-sink exit must fail"));
        assert!(
            message.contains("role `event-sink` exited unexpectedly"),
            "{message}"
        );
        assert_all_stopped(&events, &["api", "collector", "workers"]);
        assert_intake_observed_before(&events, position(&events, "collector:stopped"));
    }

    #[tokio::test]
    async fn collector_failure_signals_sink_immediately_because_collector_already_exited() {
        let (result, events) = supervise(
            [UntilShutdown, FailNow, UntilShutdown, UntilShutdown],
            std::future::pending(),
        )
        .await;

        let message = format!("{:#}", result.expect_err("collector failure must fail"));
        assert!(message.contains("role `collector` failed"), "{message}");
        assert_all_stopped(&events, &["api", "workers", "event-sink"]);
    }

    #[tokio::test]
    async fn role_panic_is_reported_without_panicking_the_supervisor() {
        let (result, events) = supervise(
            [UntilShutdown, UntilShutdown, UntilShutdown, PanicNow],
            std::future::pending(),
        )
        .await;

        let message = format!("{:#}", result.expect_err("a panicking role must fail"));
        assert!(message.contains("role `workers` panicked"), "{message}");
        assert_all_stopped(&events, &["api", "collector", "event-sink"]);
    }
}
