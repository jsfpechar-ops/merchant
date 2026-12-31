//! Single-binary launcher for the control-plane roles: `merchant serve --role <role>`.
//!
//! Each role runs the same library entry point as its dedicated binary, so startup behaviour is
//! identical. Arguments are parsed before any Tokio runtime, telemetry or environment configuration
//! exists, so help, version and usage errors never touch external services.

use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

const USAGE: &str = "Usage: merchant serve --role <api|collector|event-sink|workers>";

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
    Serve(Role),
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
        ["serve", "--role", name] => match Role::from_name(name) {
            Some(role) => Invocation::Serve(role),
            None => Invocation::UsageError,
        },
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
        Invocation::Serve(role) => serve(role),
    }
}

fn serve(role: Role) -> ExitCode {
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
    match runtime.block_on(run_role(role)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            report_error(&error);
            ExitCode::FAILURE
        }
    }
}

async fn run_role(role: Role) -> anyhow::Result<()> {
    let _telemetry = sc_telemetry::init(role.service_name())?;
    match role {
        Role::Api => sc_api::service::run().await,
        Role::Collector => sc_collector::service::run().await,
        Role::EventSink => sc_event_sink::service::run().await,
        Role::Workers => sc_workers::service::run(sc_workers::sivt::Command::Daemon).await,
    }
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
    fn serve_maps_each_role_to_its_telemetry_service_name() {
        for (name, role, service) in [
            ("api", Role::Api, "sc-api"),
            ("collector", Role::Collector, "sc-collector"),
            ("event-sink", Role::EventSink, "sc-event-sink"),
            ("workers", Role::Workers, "sc-workers"),
        ] {
            assert_eq!(
                parse_args(&args(&["serve", "--role", name])),
                Invocation::Serve(role)
            );
            assert_eq!(role.service_name(), service);
        }
    }

    #[test]
    fn malformed_invocations_are_usage_errors() {
        let cases: &[&[&str]] = &[
            &[],
            &["serve"],
            &["serve", "--role"],
            &["serve", "--role", "fake"],
            &["serve", "--role", "api", "extra"],
            &["serve", "--role", "api", "--role", "collector"],
            &["--role", "api"],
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
            parse_args(&[OsString::from("serve"), OsString::from("--role"), bad]),
            Invocation::UsageError
        );
    }
}
