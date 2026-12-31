//! Process-level checks for the `merchant` launcher. Every invocation starts from a cleared
//! environment so help, version and usage paths are proven not to read configuration.

use std::ffi::OsStr;
use std::process::{Command, Output};

const USAGE: &str = "Usage: merchant serve --role <api|collector|event-sink|workers>";

fn run_clean<I, S>(args: I) -> Output
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    Command::new(env!("CARGO_BIN_EXE_merchant"))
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
        let output = run_clean(*case);
        assert_eq!(output.status.code(), Some(2), "arguments: {case:?}");
        assert_eq!(stdout(&output), "", "arguments: {case:?}");
        assert_eq!(stderr(&output), format!("{USAGE}\n"), "arguments: {case:?}");
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_argument_exits_two_with_usage_on_stderr() {
    use std::os::unix::ffi::OsStrExt;

    let bad = OsStr::from_bytes(&[0xff]);
    assert_usage_error(&run_clean([bad]));
    assert_usage_error(&run_clean([OsStr::new("serve"), OsStr::new("--role"), bad]));
}

#[test]
fn serve_api_runs_the_auth_guard_before_binding() {
    let output = Command::new(env!("CARGO_BIN_EXE_merchant"))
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

#[test]
fn serve_collector_reports_spooling_when_nats_is_unavailable() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    let collector_addr = TcpListener::bind("127.0.0.1:0")
        .expect("reserve collector port")
        .local_addr()
        .expect("collector local addr");
    let closed_nats_addr = TcpListener::bind("127.0.0.1:0")
        .expect("reserve unused nats port")
        .local_addr()
        .expect("nats local addr");
    let spool_dir = std::env::temp_dir().join(format!(
        "merchant-cli-collector-spool-{}",
        std::process::id()
    ));
    let _spool_guard = DirGuard(spool_dir.clone());

    let child = Command::new(env!("CARGO_BIN_EXE_merchant"))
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
}
