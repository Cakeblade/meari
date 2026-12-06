//! Checks of the real `meari` binary (docs/plans/M2.md M2-e): it reads the process
//! environment, builds the S3 store, keeps logs off stdout, and exits with the documented codes.

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const ENDPOINT: &str = "https://account.r2.example.com";
const BUCKET: &str = "meari-test";
const SECRET: &str = "binary-test-secret-never-printed";

/// The binary with `--state-dir <state>`, without this process's `MEARI_*`, `AWS_*`, or
/// `RUST_LOG` variables (the developer's real credentials must not reach it).
fn meari(state: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_meari"));
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy();
        if text.starts_with("MEARI_") || text.starts_with("AWS_") {
            command.env_remove(&name);
        }
    }
    command.env_remove("RUST_LOG").arg("--state-dir").arg(state);
    command
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn normalized(path: &Path) -> TestResult<String> {
    let canonical = std::fs::canonicalize(path)?;
    let text = canonical.to_str().ok_or("non-UTF-8 path")?;
    Ok(match text.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(text).to_owned(),
    })
}

fn listed_line(output: &Output, vault_id: &str) -> TestResult<String> {
    text(&output.stdout)
        .lines()
        .find(|line| line.starts_with(vault_id))
        .map(str::to_owned)
        .ok_or_else(|| format!("{vault_id} is not listed: {output:?}").into())
}

#[test]
fn the_binary_reads_settings_from_the_process_environment() -> TestResult {
    let state = tempfile::tempdir()?;
    let vault = tempfile::tempdir()?;
    let added = meari(state.path())
        .args(["vault", "add", "papers"])
        .arg(vault.path())
        .env("MEARI_S3_ENDPOINT", ENDPOINT)
        .env("MEARI_S3_BUCKET", BUCKET)
        .output()?;
    assert_eq!(added.status.code(), Some(0), "{added:?}");

    // A relative folder is resolved against the working directory.
    let parent = tempfile::tempdir()?;
    std::fs::create_dir(parent.path().join("rel"))?;
    let relative = meari(state.path())
        .current_dir(parent.path())
        .args([
            "vault",
            "add",
            "notes",
            "rel",
            "--endpoint",
            ENDPOINT,
            "--bucket",
            BUCKET,
        ])
        .output()?;
    assert_eq!(relative.status.code(), Some(0), "{relative:?}");

    let listed = meari(state.path()).args(["vault", "list"]).output()?;
    assert_eq!(listed.status.code(), Some(0), "{listed:?}");
    let papers = listed_line(&listed, "papers")?;
    assert!(papers.contains(&normalized(vault.path())?), "{papers}");
    assert!(papers.contains(BUCKET), "{papers}");
    let notes = listed_line(&listed, "notes")?;
    assert!(
        notes.contains(&normalized(&parent.path().join("rel"))?),
        "{notes}"
    );
    Ok(())
}

#[test]
fn the_binary_exits_with_the_documented_codes() -> TestResult {
    let state = tempfile::tempdir()?;
    // Missing settings: exit 1, the message names them, and stdout stays empty.
    let sync = meari(state.path()).args(["sync", "papers"]).output()?;
    assert_eq!(sync.status.code(), Some(1), "{sync:?}");
    assert!(
        text(&sync.stderr).contains("MEARI_S3_SECRET_ACCESS_KEY"),
        "{sync:?}"
    );
    assert!(sync.stdout.is_empty(), "{sync:?}");

    let no_command = meari(state.path()).output()?;
    assert_eq!(no_command.status.code(), Some(2), "{no_command:?}");
    let version = meari(state.path()).arg("--version").output()?;
    assert_eq!(version.status.code(), Some(0), "{version:?}");
    assert!(text(&version.stdout).contains("meari"), "{version:?}");
    // The daemon needs the settings too (or says it is not implemented yet, before M3-e-02).
    let daemon = meari(state.path()).arg("daemon").output()?;
    assert_eq!(daemon.status.code(), Some(1), "{daemon:?}");
    // `status` needs no settings and reads an empty state folder without creating anything.
    let status = meari(state.path()).arg("status").output()?;
    assert_eq!(status.status.code(), Some(0), "{status:?}");
    assert_eq!(
        text(&status.stdout),
        "daemon: not running\nno vaults registered\n"
    );
    Ok(())
}

/// A loopback endpoint that answers every request with `403 Forbidden`. The store does not
/// retry a refusal, so the failure path runs without waiting on network retries (a closed
/// port is retried and takes about 30 seconds per command on Windows).
fn forbidding_endpoint() -> TestResult<String> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            // A client that hangs up early only ends its own exchange.
            respond_forbidden(&mut stream).ok();
        }
    });
    Ok(format!("http://{address}"))
}

/// Reads one request head and answers `403 Forbidden`.
fn respond_forbidden(stream: &mut TcpStream) -> std::io::Result<()> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        request.extend_from_slice(buffer.get(..read).unwrap_or_default());
    }
    stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

/// Settings for a store at `endpoint`.
fn settings(endpoint: &str) -> [(&'static str, &str); 5] {
    [
        ("MEARI_S3_ENDPOINT", endpoint),
        ("MEARI_S3_BUCKET", BUCKET),
        ("MEARI_S3_ACCESS_KEY_ID", "access-key-id"),
        ("MEARI_S3_SECRET_ACCESS_KEY", SECRET),
        ("MEARI_DEVICE_NAME", "pc-a"),
    ]
}

/// Checks `ready` every 100 ms for at most `limit`.
fn wait_for(limit: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if ready() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    ready()
}

#[test]
fn a_refusing_store_fails_cleanly_without_printing_the_secret() -> TestResult {
    let state = tempfile::tempdir()?;
    let vault = tempfile::tempdir()?;
    // Plain HTTP is allowed because the endpoint is a loopback address.
    let endpoint = forbidding_endpoint()?;
    let settings = settings(&endpoint);
    let added = meari(state.path())
        .args(["vault", "add", "papers"])
        .arg(vault.path())
        .envs(settings)
        .output()?;
    assert_eq!(added.status.code(), Some(0), "{added:?}");

    for args in [
        vec!["sync", "papers"],
        vec!["inspect-manifest", "--vault", "papers"],
    ] {
        let output = meari(state.path())
            .args(&args)
            .envs(settings)
            .env("RUST_LOG", "debug")
            .output()?;
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(
            text(&output.stderr).contains("unauthorized storage request"),
            "{args:?}: {output:?}"
        );
        // Logs go to stderr, so a failed command prints nothing on stdout.
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert!(
            !text(&output.stdout).contains(SECRET) && !text(&output.stderr).contains(SECRET),
            "the secret was printed"
        );
    }
    Ok(())
}

#[test]
fn the_daemon_writes_its_log_to_the_log_file() -> TestResult {
    let state = tempfile::tempdir()?;
    let log = state.path().join("daemon.log");
    let endpoint = forbidding_endpoint()?;
    let mut daemon = meari(state.path())
        .args(["daemon", "--http-port", "0", "--log-file"])
        .arg(&log)
        .envs(settings(&endpoint))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // The daemon logs at info level by default; with no vault it never contacts the store.
    let logged = wait_for(Duration::from_secs(10), || {
        std::fs::read_to_string(&log).is_ok_and(|text| text.contains("INFO"))
    });
    daemon.kill()?;
    let killed = daemon.wait()?;
    assert!(
        logged,
        "nothing was logged to {}; the daemon ended with {killed}",
        log.display()
    );
    assert!(
        !std::fs::read_to_string(&log)?.contains(SECRET),
        "the secret was logged"
    );
    Ok(())
}

#[test]
fn a_daemon_that_cannot_start_says_why_in_its_log_and_leaves_no_state() -> TestResult {
    let state = tempfile::tempdir()?;
    let log = state.path().join("daemon.log");
    // Plain HTTP to a host that is not a loopback address is refused when the store is built.
    let output = meari(state.path())
        .args(["daemon", "--log-file"])
        .arg(&log)
        .envs(settings("http://storage.example.com"))
        .output()?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        text(&output.stderr).contains("could not open remote store"),
        "{output:?}"
    );
    let logged = std::fs::read_to_string(&log)?;
    assert!(
        logged.contains("could not open remote store"),
        "the log does not say why: {logged:?}"
    );
    assert!(!logged.contains(SECRET), "the secret was logged");
    assert!(
        !state.path().join("state.db").exists(),
        "a daemon that never started created a state database"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn the_daemon_stops_cleanly_on_sigterm() -> TestResult {
    use meari_engine::lock::daemon_running;

    let state = tempfile::tempdir()?;
    let endpoint = forbidding_endpoint()?;
    let mut daemon = meari(state.path())
        .args(["daemon", "--http-port", "0"])
        .envs(settings(&endpoint))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let started = wait_for(Duration::from_secs(10), || {
        daemon_running(state.path()).unwrap_or(false)
    });
    let signalled = Command::new("kill")
        .args(["-TERM", &daemon.id().to_string()])
        .status()?;
    let mut exited = None;
    let finished = wait_for(Duration::from_secs(10), || {
        exited = daemon.try_wait().ok().flatten();
        exited.is_some()
    });
    if !finished {
        daemon.kill()?;
    }
    assert!(started, "the daemon never took its lock");
    assert!(signalled.success(), "kill failed: {signalled}");
    assert_eq!(
        exited.and_then(|status| status.code()),
        Some(0),
        "{exited:?}"
    );
    assert!(
        !daemon_running(state.path())?,
        "the lock goes with the daemon"
    );
    Ok(())
}
