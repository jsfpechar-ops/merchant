//! Process-level checks for the `merchant` binary. Every invocation starts from a cleared
//! environment so help, version and usage paths are proven not to read configuration.

use std::ffi::OsStr;
use std::net::{SocketAddr, TcpListener};
use std::process::{Command, ExitStatus, Output};
use std::time::{Duration, Instant};

const USAGE: &str =
    "Usage: merchant <serve [--role <api|collector|event-sink|workers>] | migrate <pg|ch>>";

fn merchant() -> Command {
    Command::new(env!("CARGO_BIN_EXE_merchant"))
}

fn run_clean<I, S>(args: I) -> Output
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    merchant()
        .env_clear()
        .args(args)
        .output()
        .expect("spawn merchant")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_usage_error(output: &Output) {
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(output));
    assert_eq!(stdout(output), "");
    assert_eq!(stderr(output), format!("{USAGE}\n"));
}

fn reserve_free_addr() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .expect("reserve port")
        .local_addr()
        .expect("reserved local addr")
}

#[test]
fn help_flags_print_usage_and_exit_zero() {
    for flag in ["--help", "-h"] {
        let output = run_clean([flag]);
        assert_eq!(output.status.code(), Some(0), "flag: {flag}");
        assert_eq!(stdout(&output), format!("{USAGE}\n"), "flag: {flag}");
        assert_eq!(stderr(&output), "", "flag: {flag}");
    }
}

#[test]
fn version_flag_prints_package_version_and_exits_zero() {
    let output = run_clean(["--version"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        stdout(&output),
        format!("merchant {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(stderr(&output), "");
}

#[test]
fn missing_or_malformed_arguments_exit_two_with_usage_on_stderr() {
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
        let output = run_clean(*case);
        assert_usage_error(&output);
        assert_eq!(output.status.code(), Some(2), "arguments: {case:?}");
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_argument_exits_two_with_usage_on_stderr() {
    use std::os::unix::ffi::OsStrExt;

    let bad = OsStr::from_bytes(&[0xff]);
    assert_usage_error(&run_clean([bad]));
    assert_usage_error(&run_clean([OsStr::new("serve"), OsStr::new("--role"), bad]));
    assert_usage_error(&run_clean([OsStr::new("migrate"), bad]));
}

#[test]
fn serve_api_runs_the_auth_guard_before_binding() {
    let output = merchant()
        .env_clear()
        .env("APP_ENV", "production")
        .env("DEV_AUTH_BYPASS", "true")
        .env("OTEL_ENABLED", "false")
        .args(["serve", "--role", "api"])
        .output()
        .expect("spawn merchant");
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).contains("DEV_AUTH_BYPASS"),
        "stderr: {}",
        stderr(&output)
    );
}

#[test]
fn combined_serve_runs_the_auth_guard_before_binding_any_listener() {
    let api_addr = reserve_free_addr();
    let collector_addr = reserve_free_addr();

    let output = merchant()
        .env_clear()
        .env("APP_ENV", "production")
        .env("DEV_AUTH_BYPASS", "true")
        .env("OTEL_ENABLED", "false")
        .env("API_ADDR", api_addr.to_string())
        .env("COLLECTOR_ADDR", collector_addr.to_string())
        .arg("serve")
        .output()
        .expect("spawn merchant");

    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).contains("DEV_AUTH_BYPASS"),
        "stderr: {}",
        stderr(&output)
    );
    TcpListener::bind(api_addr).expect("api address must stay unbound");
    TcpListener::bind(collector_addr).expect("collector address must stay unbound");
}

#[test]
fn migrate_pg_without_a_database_url_names_the_missing_variable() {
    let output = merchant()
        .env_clear()
        .env("OTEL_ENABLED", "false")
        .args(["migrate", "pg"])
        .output()
        .expect("spawn merchant");
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).contains("MIGRATION_DATABASE_URL"),
        "stderr: {}",
        stderr(&output)
    );
}

#[test]
fn migrate_ch_reports_an_unreachable_clickhouse_and_exits_one() {
    let closed = reserve_free_addr();
    let output = merchant()
        .env_clear()
        .env("OTEL_ENABLED", "false")
        .env("CLICKHOUSE_URL", format!("http://{closed}"))
        .args(["migrate", "ch"])
        .output()
        .expect("spawn merchant");
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).starts_with("merchant: "),
        "stderr: {}",
        stderr(&output)
    );
}

struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct DirGuard(std::path::PathBuf);

impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn send_sigterm(pid: u32) {
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status()
        .expect("run kill -TERM");
    assert!(status.success(), "kill -TERM {pid} failed");
}

fn wait_for_exit(child: &mut std::process::Child, timeout: Duration) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("poll child") {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "merchant did not exit within {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn serve_collector_reports_spooling_when_nats_is_unavailable() {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let collector_addr = reserve_free_addr();
    let closed_nats_addr = reserve_free_addr();
    let spool_dir = std::env::temp_dir().join(format!(
        "merchant-cli-collector-spool-{}",
        std::process::id()
    ));
    let _spool_guard = DirGuard(spool_dir.clone());

    let child = merchant()
        .env_clear()
        .env("APP_ENV", "dev")
        .env("OTEL_ENABLED", "false")
        .env("COLLECTOR_ADDR", collector_addr.to_string())
        .env("NATS_URL", format!("nats://{closed_nats_addr}"))
        .env("SPOOL_DIR", &spool_dir)
        .args(["serve", "--role", "collector"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn merchant collector");
    let mut guard = ChildGuard(child);

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut response = String::new();
    while Instant::now() < deadline {
        if let Some(status) = guard.0.try_wait().expect("poll child") {
            panic!("merchant collector exited early with {status}");
        }
        if let Ok(mut stream) =
            TcpStream::connect_timeout(&collector_addr, Duration::from_millis(200))
        {
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("set read timeout");
            stream
                .write_all(b"GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .expect("write /readyz request");
            response.clear();
            stream
                .read_to_string(&mut response)
                .expect("read /readyz response");
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    assert!(
        response.starts_with("HTTP/1.1 200 OK\r\n"),
        "expected 200 OK from /readyz, got: {response:?}"
    );
    assert!(
        response.contains(r#"{"status":"spooling","nats_connected":false}"#),
        "expected spooling readiness body, got: {response:?}"
    );

    #[cfg(unix)]
    {
        send_sigterm(guard.0.id());
        let status = wait_for_exit(&mut guard.0, Duration::from_secs(20));
        assert_eq!(
            status.code(),
            Some(0),
            "merchant collector must exit cleanly on SIGTERM: {status}"
        );
    }
}
