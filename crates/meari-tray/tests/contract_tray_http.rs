//! Contract tests for the Windows side of `meari-tray` that can run without a desktop
//! (docs/plans/M4.md "M4-f 설계" and its advisor review, f-02): the HTTP calls to the daemon
//! (status, login address, shutdown) against a fake daemon (the daemon lock, `http.json`,
//! `api.token`, and a listener with a fixed answer), the refusal to talk to a port left behind,
//! not following redirects, starting the daemon, and the icons. The tray window, menu, toasts, and
//! the real daemon start are checked by hand in M4-g.
//! Written by the lead before the implementation; workers must not edit this file.

#![cfg(windows)]

use std::io::{ErrorKind, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use meari_core::api::{DaemonState, DaemonStatusResponse};
use meari_engine::lock::{LOCK_WAIT, LockGuard, lock_daemon};
use meari_tray::{DaemonClient, ICON_SIZE, StartOutcome, TrayState, icon_rgba, start_daemon};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const CODE: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
const STATUS: &str = r#"{"daemon_state":"idle","unresolved_issue_count":0,"latest_issue_id":7,"active_transfers":{"uploading":0,"downloading":0},"vaults":[]}"#;

/// A daemon stand-in: its lock (unless `locked` is false), `http.json` naming the listener, the
/// token file, and one answer to the first request; the handle yields the request head.
struct FakeDaemon {
    _lock: Option<LockGuard>,
    port: u16,
    answer: JoinHandle<Result<String, String>>,
}

fn fake_daemon(
    state: &Path,
    locked: bool,
    response: impl FnOnce(u16) -> String,
) -> TestResult<FakeDaemon> {
    let lock = if locked {
        Some(lock_daemon(state, LOCK_WAIT)?)
    } else {
        None
    };
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    std::fs::write(
        state.join("http.json"),
        format!(
            r#"{{"port":{port},"pid":{},"started_at_ms":0}}"#,
            std::process::id()
        ),
    )?;
    std::fs::write(state.join("api.token"), TOKEN)?;
    let response = response(port);
    let answer = std::thread::spawn(move || serve_once(&listener, &response));
    Ok(FakeDaemon {
        _lock: lock,
        port,
        answer,
    })
}

fn serve_once(listener: &TcpListener, response: &str) -> Result<String, String> {
    // A client that never connects must fail the test, not hang it.
    listener
        .set_nonblocking(true)
        .map_err(|error| error.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(format!("no request within 10 s: {error}")),
        }
    };
    stream
        .set_nonblocking(false)
        .map_err(|error| error.to_string())?;
    let head = read_head(&mut stream)?;
    stream
        .write_all(response.as_bytes())
        .map_err(|error| error.to_string())?;
    Ok(head)
}

fn read_head(stream: &mut TcpStream) -> Result<String, String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|error| error.to_string())?;
    let mut head = Vec::new();
    let mut buffer = [0_u8; 1024];
    while !String::from_utf8_lossy(&head).contains("\r\n\r\n") {
        let read = stream
            .read(&mut buffer)
            .map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        head.extend_from_slice(buffer.get(..read).ok_or("read past the buffer")?);
    }
    String::from_utf8(head).map_err(|error| error.to_string())
}

fn http(status: &str, extra: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{extra}connection: close\r\n\r\n{body}",
        body.len()
    )
}

/// The request line and the lower-cased header names and values of a request head.
fn parse_head(head: &str) -> (String, Vec<(String, String)>) {
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default().to_owned();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    (request_line, headers)
}

fn check_request(head: &str, request_line: &str, port: u16) -> TestResult {
    let (line, headers) = parse_head(head);
    if line != request_line {
        return Err(format!("expected {request_line:?}, got {line:?}").into());
    }
    if !headers.contains(&("x-meari-token".to_owned(), TOKEN.to_owned())) {
        return Err(format!("no token header: {head}").into());
    }
    if !headers.contains(&("host".to_owned(), format!("127.0.0.1:{port}"))) {
        return Err(format!("not the loopback Host: {head}").into());
    }
    Ok(())
}

fn joined(daemon: FakeDaemon) -> TestResult<String> {
    Ok(daemon
        .answer
        .join()
        .map_err(|_| "server thread panicked")??)
}

/// A listener that must not be connected to; checked after the call returned.
fn silent_listener() -> TestResult<(TcpListener, u16)> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

fn saw_no_connection(listener: &TcpListener) -> bool {
    matches!(listener.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock)
}

// ---------------------------------------------------------------------------------------------
// The three requests (frontend §5①, §8①·②)

#[test]
fn status_is_read_with_the_token_from_the_discovered_port() -> TestResult {
    let state = tempfile::tempdir()?;
    let daemon = fake_daemon(state.path(), true, |_| http("200 OK", "", STATUS))?;
    let port = daemon.port;
    let client = DaemonClient::new()?;

    let status: Option<DaemonStatusResponse> = client.status(state.path());
    let status = status.ok_or("the status was read")?;
    assert_eq!(status.daemon_state, DaemonState::Idle);
    assert_eq!(status.latest_issue_id, Some(7));
    check_request(&joined(daemon)?, "GET /api/v1/status HTTP/1.1", port)?;
    Ok(())
}

#[test]
fn a_failing_or_garbled_status_means_offline() -> TestResult {
    let client = DaemonClient::new()?;
    for response in [
        http("500 Internal Server Error", "", r#"{"error":"internal"}"#),
        http("200 OK", "", "not json"),
        http("401 Unauthorized", "", r#"{"error":"unauthorized"}"#),
    ] {
        let state = tempfile::tempdir()?;
        let daemon = fake_daemon(state.path(), true, |_| response.clone())?;
        assert!(client.status(state.path()).is_none(), "{response}");
        joined(daemon)?;
    }
    let empty = tempfile::tempdir()?;
    assert!(
        client.status(empty.path()).is_none(),
        "no daemon at all is offline"
    );
    Ok(())
}

#[test]
fn the_login_address_is_asked_for_and_checked() -> TestResult {
    let client = DaemonClient::new()?;

    let state = tempfile::tempdir()?;
    let daemon = fake_daemon(state.path(), true, |port| {
        let url = format!("http://127.0.0.1:{port}/login?code={CODE}");
        let body = format!(r#"{{"code":"{CODE}","login_url":"{url}","expires_in_secs":60}}"#);
        http("200 OK", "", &body)
    })?;
    let port = daemon.port;
    let expected = format!("http://127.0.0.1:{port}/login?code={CODE}");
    assert_eq!(client.login_url(state.path()).ok(), Some(expected));
    check_request(&joined(daemon)?, "POST /api/v1/session/code HTTP/1.1", port)?;

    for body in [
        format!(r#"{{"code":"{CODE}","login_url":"http://evil.example/login?code={CODE}","expires_in_secs":60}}"#),
        r#"{"code":"short","login_url":"http://127.0.0.1:1/login?code=short","expires_in_secs":60}"#.to_owned(),
    ] {
        let state = tempfile::tempdir()?;
        let daemon = fake_daemon(state.path(), true, |_| http("200 OK", "", &body))?;
        let refused = client.login_url(state.path());
        assert!(refused.is_err(), "an odd address is never handed out: {body}");
        joined(daemon)?;
    }

    let state = tempfile::tempdir()?;
    let daemon = fake_daemon(state.path(), true, |_| {
        http("401 Unauthorized", "", r#"{"error":"unauthorized"}"#)
    })?;
    let refused = client.login_url(state.path());
    let message = refused.err().ok_or("a refusal is an error")?;
    assert!(!message.contains(TOKEN), "the token is never in a message");
    joined(daemon)?;
    Ok(())
}

#[test]
fn shutdown_is_posted_and_202_is_success() -> TestResult {
    let client = DaemonClient::new()?;
    let state = tempfile::tempdir()?;
    let daemon = fake_daemon(state.path(), true, |_| http("202 Accepted", "", ""))?;
    let port = daemon.port;
    client
        .shutdown(state.path())
        .map_err(|error| format!("shutdown: {error}"))?;
    check_request(&joined(daemon)?, "POST /api/v1/shutdown HTTP/1.1", port)?;

    let state = tempfile::tempdir()?;
    let daemon = fake_daemon(state.path(), true, |_| {
        http("503 Service Unavailable", "", r#"{"error":"unavailable"}"#)
    })?;
    assert!(client.shutdown(state.path()).is_err());
    joined(daemon)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// What the client must not do

#[test]
fn a_port_left_behind_gets_no_request_and_no_token() -> TestResult {
    let client = DaemonClient::new()?;
    let state = tempfile::tempdir()?;
    let (listener, port) = silent_listener()?;
    // http.json and the token are there, but no daemon holds the lock.
    std::fs::write(
        state.path().join("http.json"),
        format!(r#"{{"port":{port},"pid":1,"started_at_ms":0}}"#),
    )?;
    std::fs::write(state.path().join("api.token"), TOKEN)?;

    assert!(client.status(state.path()).is_none());
    assert!(client.login_url(state.path()).is_err());
    assert!(client.shutdown(state.path()).is_err());
    assert!(
        saw_no_connection(&listener),
        "none of the three calls connected"
    );
    Ok(())
}

#[test]
fn redirects_are_not_followed() -> TestResult {
    let client = DaemonClient::new()?;
    let (elsewhere, elsewhere_port) = silent_listener()?;
    let state = tempfile::tempdir()?;
    let location = format!("location: http://127.0.0.1:{elsewhere_port}/api/v1/status\r\n");
    let daemon = fake_daemon(state.path(), true, |_| http("302 Found", &location, ""))?;

    assert!(
        client.status(state.path()).is_none(),
        "a redirect is no status"
    );
    joined(daemon)?;
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        saw_no_connection(&elsewhere),
        "the redirect target was not contacted"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Starting the daemon (W6; advisor review; user memo on a missing program)

#[test]
fn a_running_daemon_is_not_started_again() -> TestResult {
    let state = tempfile::tempdir()?;
    let _lock = lock_daemon(state.path(), LOCK_WAIT)?;
    let program = Path::new(r"C:\Windows\System32\whoami.exe");
    let outcome = start_daemon(program, state.path(), Duration::from_secs(5));
    assert!(
        matches!(outcome, StartOutcome::AlreadyRunning),
        "{outcome:?}"
    );
    Ok(())
}

#[test]
fn a_missing_program_is_a_start_failure_that_names_it() -> TestResult {
    let state = tempfile::tempdir()?;
    let program = state.path().join("no-such-meari.exe");
    let started = Instant::now();
    let outcome = start_daemon(&program, state.path(), Duration::from_secs(5));
    let StartOutcome::Failed(message) = outcome else {
        return Err(format!("expected a failure: {outcome:?}").into());
    };
    assert!(message.contains("no-such-meari"), "{message}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "no need to wait out the watch"
    );
    Ok(())
}

#[test]
fn a_program_that_exits_at_once_is_a_start_failure_pointing_at_the_log() -> TestResult {
    let state = tempfile::tempdir()?;
    // whoami refuses the daemon arguments and exits with an error code right away.
    let program = Path::new(r"C:\Windows\System32\whoami.exe");
    let started = Instant::now();
    let outcome = start_daemon(program, state.path(), Duration::from_secs(5));
    let StartOutcome::Failed(message) = outcome else {
        return Err(format!("expected a failure: {outcome:?}").into());
    };
    assert!(message.contains("daemon.log"), "{message}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "an early exit ends the watch"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Icons

#[test]
fn every_icon_is_accepted_by_the_tray() -> TestResult {
    for state in [
        TrayState::Offline,
        TrayState::Normal,
        TrayState::Transferring,
        TrayState::Attention,
    ] {
        tray_icon::Icon::from_rgba(icon_rgba(state), ICON_SIZE, ICON_SIZE)
            .map_err(|error| format!("{state:?}: {error}"))?;
    }
    Ok(())
}
