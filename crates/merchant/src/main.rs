//! Single binary for the control plane: every role, the combined `serve` mode and the schema
//! migrations. Each role runs the same library entry point as its dedicated `sc-*` binary, so
//! startup behaviour is identical. Arguments are parsed before any Tokio runtime, telemetry or
//! environment configuration exists, so help, version and usage errors never touch external
//! services.

mod supervisor;

use anyhow::Context;
use std::ffi::OsString;
use std::future::Future;
use std::io::Write;
use std::process::ExitCode;
use tokio::sync::watch;
use tracing::Instrument;

const USAGE: &str =
    "Usage: merchant <serve [--role <api|collector|event-sink|workers>] | migrate <pg|ch>>";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Api,
    Collector,
    EventSink,
    Workers,
}

impl Role {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "api" => Some(Self::Api),
            "collector" => Some(Self::Collector),
            "event-sink" => Some(Self::EventSink),
            "workers" => Some(Self::Workers),
            _ => None,
        }
    }

    fn service_name(self) -> &'static str {
        match self {
            Self::Api => "sc-api",
            Self::Collector => "sc-collector",
            Self::EventSink => "sc-event-sink",
            Self::Workers => "sc-workers",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Help,
    Version,
    ServeCombined,
    ServeRole(Role),
    MigratePg,
    MigrateCh,
    UsageError,
}

fn parse_args(args: &[OsString]) -> Invocation {
    let Some(args) = args
        .iter()
        .map(|arg| arg.to_str())
        .collect::<Option<Vec<&str>>>()
    else {
        return Invocation::UsageError;
    };
    match args.as_slice() {
        ["--help" | "-h"] => Invocation::Help,
        ["--version"] => Invocation::Version,
        ["serve"] => Invocation::ServeCombined,
        ["serve", "--role", name] => match Role::from_name(name) {
            Some(role) => Invocation::ServeRole(role),
            None => Invocation::UsageError,
        },
        ["migrate", "pg"] => Invocation::MigratePg,
        ["migrate", "ch"] => Invocation::MigrateCh,
        _ => Invocation::UsageError,
    }
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match parse_args(&args) {
        Invocation::Help => {
            write_line(std::io::stdout(), USAGE);
            ExitCode::SUCCESS
        }
        Invocation::Version => {
            write_line(
                std::io::stdout(),
                &format!("merchant {}", env!("CARGO_PKG_VERSION")),
            );
            ExitCode::SUCCESS
        }
        Invocation::UsageError => {
            write_line(std::io::stderr(), USAGE);
            ExitCode::from(2)
        }
        Invocation::ServeCombined => block_on_exit(serve_combined()),
        Invocation::ServeRole(role) => block_on_exit(serve_role(role)),
        Invocation::MigratePg => block_on_exit(migrate_pg()),
        Invocation::MigrateCh => block_on_exit(migrate_ch()),
    }
}

fn block_on_exit(operation: impl Future<Output = anyhow::Result<()>>) -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            report_error(&anyhow::Error::from(error).context("start Tokio runtime"));
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(operation) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            report_error(&error);
            ExitCode::FAILURE
        }
    }
}

async fn serve_role(role: Role) -> anyhow::Result<()> {
    let _telemetry = sc_telemetry::init(role.service_name())?;
    match role {
        Role::Api => sc_api::service::run().await,
        Role::Collector => sc_collector::service::run().await,
        Role::EventSink => sc_event_sink::service::run().await,
        Role::Workers => sc_workers::service::run(sc_workers::sivt::Command::Daemon).await,
    }
}

async fn serve_combined() -> anyhow::Result<()> {
    let _telemetry = sc_telemetry::init("merchant")?;

    let api = sc_api::service::prepare()
        .instrument(tracing::info_span!("role", role = "sc-api"))
        .await
        .context("prepare api role")?;
    let collector = sc_collector::service::prepare()
        .instrument(tracing::info_span!("role", role = "sc-collector"))
        .await
        .context("prepare collector role")?;
    let event_sink = sc_event_sink::service::prepare()
        .instrument(tracing::info_span!("role", role = "sc-event-sink"))
        .await
        .context("prepare event-sink role")?;
    let workers = sc_workers::service::prepare(sc_workers::sivt::Command::Daemon)
        .instrument(tracing::info_span!("role", role = "sc-workers"))
        .await
        .context("prepare workers role")?;

    let (intake_tx, intake_rx) = watch::channel(false);
    let (sink_tx, sink_rx) = watch::channel(false);
    let handles = supervisor::CombinedHandles {
        api: tokio::spawn(
            api.run(intake_rx.clone())
                .instrument(tracing::info_span!("role", role = "sc-api")),
        ),
        collector: tokio::spawn(
            collector
                .run(intake_rx.clone())
                .instrument(tracing::info_span!("role", role = "sc-collector")),
        ),
        event_sink: tokio::spawn(
            event_sink
                .run(sink_rx)
                .instrument(tracing::info_span!("role", role = "sc-event-sink")),
        ),
        workers: tokio::spawn(
            workers
                .run(intake_rx)
                .instrument(tracing::info_span!("role", role = "sc-workers")),
        ),
    };

    supervisor::supervise_combined(
        handles,
        intake_tx,
        sink_tx,
        supervisor::wait_for_os_shutdown_signal(),
    )
    .await
}

async fn migrate_pg() -> anyhow::Result<()> {
    let _telemetry = sc_telemetry::init("sc-migrate-pg")?;
    sc_db::run_migrations_from_env().await
}

async fn migrate_ch() -> anyhow::Result<()> {
    let _telemetry = sc_telemetry::init("sc-migrate-ch")?;
    sc_analytics::run_migrations_from_env().await
}

fn report_error(error: &anyhow::Error) {
    write_line(std::io::stderr(), &format!("merchant: {error:?}"));
}

fn write_line(mut out: impl Write, line: &str) {
    let _ = writeln!(out, "{line}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn help_flags_select_help() {
        assert_eq!(parse_args(&args(&["--help"])), Invocation::Help);
        assert_eq!(parse_args(&args(&["-h"])), Invocation::Help);
    }

    #[test]
    fn version_flag_selects_version() {
        assert_eq!(parse_args(&args(&["--version"])), Invocation::Version);
    }

    #[test]
    fn bare_serve_selects_combined_mode() {
        assert_eq!(parse_args(&args(&["serve"])), Invocation::ServeCombined);
    }

    #[test]
    fn serve_maps_each_role_to_its_telemetry_service_name() {
        for (name, role, service) in [
            ("api", Role::Api, "sc-api"),
            ("collector", Role::Collector, "sc-collector"),
            ("event-sink", Role::EventSink, "sc-event-sink"),
            ("workers", Role::Workers, "sc-workers"),
        ] {
            assert_eq!(
                parse_args(&args(&["serve", "--role", name])),
                Invocation::ServeRole(role)
            );
            assert_eq!(role.service_name(), service);
        }
    }

    #[test]
    fn migrate_selects_the_matching_store() {
        assert_eq!(parse_args(&args(&["migrate", "pg"])), Invocation::MigratePg);
        assert_eq!(parse_args(&args(&["migrate", "ch"])), Invocation::MigrateCh);
    }

    #[test]
    fn malformed_invocations_are_usage_errors() {
        let cases: &[&[&str]] = &[
            &[],
            &["serve", "extra"],
            &["serve", "--role"],
            &["serve", "--role", "fake"],
            &["serve", "--role", "api", "extra"],
            &["serve", "--role", "api", "--role", "collector"],
            &["--role", "api"],
            &["migrate"],
            &["migrate", "fake"],
            &["migrate", "pg", "extra"],
            &["--help", "extra"],
            &["--version", "extra"],
        ];
        for case in cases {
            assert_eq!(
                parse_args(&args(case)),
                Invocation::UsageError,
                "arguments: {case:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_argument_is_a_usage_error() {
        use std::os::unix::ffi::OsStrExt;

        let bad = std::ffi::OsStr::from_bytes(&[0xff]).to_os_string();
        assert_eq!(
            parse_args(std::slice::from_ref(&bad)),
            Invocation::UsageError
        );
        assert_eq!(
            parse_args(&[
                OsString::from("serve"),
                OsString::from("--role"),
                bad.clone()
            ]),
            Invocation::UsageError
        );
        assert_eq!(
            parse_args(&[OsString::from("migrate"), bad]),
            Invocation::UsageError
        );
    }
}
