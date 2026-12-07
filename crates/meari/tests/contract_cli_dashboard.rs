//! Contract tests for `meari dashboard` (docs/modules/frontend/interface.md §2③ 발견 절차, §8①;
//! docs/plans/M4.md "M4-d 설계" and its advisor review, d-03): it finds the running daemon, asks
//! it for a one-time login address with the token, checks that address, and opens the browser
//! (the fake host records the address) or, with `--no-open`, prints it. Most tests run the real
//! daemon in-process on a real loopback port; a fake daemon (the daemon lock, `http.json`, and a
//! listener with a fixed answer) checks the request and refuses odd answers.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other command-line tests share this setup")]
mod cli_support;

use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;

use meari::{EXIT_ERROR, EXIT_OK};
use meari_core::api::HttpDiscovery;
use meari_engine::lock::{LOCK_WAIT, LockGuard, lock_daemon};
use meari_storage::memory::InMemoryObjectStore;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use cli_support::{Device, Output, TestResult, eventually};

const WAIT: Duration = Duration::from_secs(20);

/// A result a spawned task can hand back across threads.
type SendResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const CODE: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

/// A command that must return by itself; fails instead of hanging when it does not.
async fn quick(
    device: &Device,
    changes: &[(&str, Option<&str>)],
    args: &[&str],
) -> TestResult<Output> {
    tokio::time::timeout(Duration::from_secs(15), device.run_with(changes, args))
        .await
        .map_err(|_| "the command did not return within 15 s")?
}

/// Runs `body` next to `meari daemon --http-port 0` on `device`, then sends the stop signal.
async fn alongside_daemon(device: &Device, body: impl AsyncFnOnce() -> TestResult) -> TestResult {
    let stop = CancellationToken::new();
    let daemon = device.run_until(&["daemon", "--http-port", "0"], stop.clone());
    let driver = async {
        let result = body().await;
        stop.cancel();
        result
    };
    let (output, checked) = tokio::join!(daemon, driver);
    let output = output?;
    match checked {
        Ok(()) if output.code == EXIT_OK => Ok(()),
        Ok(()) => Err(format!("the daemon failed: {output:?}").into()),
        Err(error) => Err(format!("{error}; the daemon said {output:?}").into()),
    }
}

/// The discovery file of this process's daemon, once it is there.
async fn served(device: &Device) -> TestResult<HttpDiscovery> {
    let path = device.state_dir().join("http.json");
    let mut found = None;
    eventually("the daemon writes http.json", WAIT, async || {
        found = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<HttpDiscovery>(&bytes).ok())
            .filter(|discovery| discovery.pid == std::process::id());
        Ok(found.is_some())
    })
    .await?;
    found.ok_or_else(|| "no discovery file".into())
}

async fn device(store: &Arc<InMemoryObjectStore>) -> TestResult<Device> {
    let device = Device::new("pc-a", store)?;
    device.add().await?;
    Ok(device)
}

fn login_prefix(port: u16) -> String {
    format!("http://127.0.0.1:{port}/login?code=")
}

/// Logs in with `url`; the code works once, so the command must not have used it.
async fn logs_in(url: &str, port: u16) -> TestResult {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()?;
    let response = client.get(url).send().await?;
    if response.status() != reqwest::StatusCode::SEE_OTHER {
        return Err(format!("login with {url}: {}", response.status()).into());
    }
    let cookie = format!("meari_session_{port}=");
    let set = response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| value.starts_with(&cookie));
    if !set {
        return Err("the login set no session cookie".into());
    }
    Ok(())
}

fn is_code(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

// ---------------------------------------------------------------------------------------------
// With the real daemon

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_open_prints_a_login_address_that_works() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    alongside_daemon(&device, async || {
        let discovery = served(&device).await?;
        let output = quick(&device, &[], &["dashboard", "--no-open"]).await?;
        if output.code != EXIT_OK {
            return Err(format!("dashboard --no-open failed: {output:?}").into());
        }
        let url = output.stdout.trim();
        let code = url
            .strip_prefix(&login_prefix(discovery.port))
            .ok_or(format!("not a login address: {url:?}"))?;
        if !is_code(code) || output.stdout.lines().count() != 1 {
            return Err(format!("one line with the address: {output:?}").into());
        }
        if !output.browsed.is_empty() {
            return Err("--no-open opened a browser".into());
        }
        logs_in(url, discovery.port).await
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_browser_gets_the_address_and_the_terminal_does_not() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    alongside_daemon(&device, async || {
        let discovery = served(&device).await?;
        let output = quick(&device, &[], &["dashboard"]).await?;
        if output.code != EXIT_OK {
            return Err(format!("dashboard failed: {output:?}").into());
        }
        let [url] = output.browsed.as_slice() else {
            return Err(format!("expected one browser call: {output:?}").into());
        };
        if !url.starts_with(&login_prefix(discovery.port)) {
            return Err(format!("the browser got {url}").into());
        }
        if output.all_text().contains("code=") || !output.stdout.contains("--no-open") {
            return Err(format!("a note without the code that names --no-open: {output:?}").into());
        }
        logs_in(url, discovery.port).await
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_that_fails_leaves_the_address_in_the_error() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    alongside_daemon(&device, async || {
        let discovery = served(&device).await?;
        let output = quick(&device, &[("FAKE_BROWSER", Some("fail"))], &["dashboard"]).await?;
        if output.code != EXIT_ERROR {
            return Err(format!("expected exit code 1: {output:?}").into());
        }
        if !output.stderr.contains(&login_prefix(discovery.port)) {
            return Err(format!("the error names the address to open: {output:?}").into());
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_or_wrong_token_file_is_an_error() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    alongside_daemon(&device, async || {
        served(&device).await?;
        let token = device.state_dir().join("api.token");
        let original = std::fs::read_to_string(&token)?;

        std::fs::remove_file(&token)?;
        let missing = quick(&device, &[], &["dashboard", "--no-open"]).await?;
        let wrong = "f".repeat(64);
        std::fs::write(&token, &wrong)?;
        let refused = quick(&device, &[], &["dashboard", "--no-open"]).await?;
        std::fs::write(&token, &original)?;

        if missing.code != EXIT_ERROR || !missing.stderr.contains("api.token") {
            return Err(format!("a missing token file: {missing:?}").into());
        }
        if refused.code != EXIT_ERROR || refused.stderr.trim().is_empty() {
            return Err(format!("a token the daemon refuses: {refused:?}").into());
        }
        if refused.all_text().contains(&wrong) || missing.all_text().contains(&original) {
            return Err("a token was printed".into());
        }
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Without a daemon

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_daemon_it_says_to_start_one() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    let output = quick(&device, &[], &["dashboard"]).await?;
    assert_eq!(output.code, EXIT_ERROR, "{output:?}");
    assert!(output.stderr.contains("meari daemon"), "{output:?}");
    assert!(output.browsed.is_empty(), "no browser was opened");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_discovery_file_gets_no_connection() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    // Another program now listens on the port a killed daemon left behind.
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    std::fs::write(
        device.state_dir().join("http.json"),
        format!(r#"{{"port":{port},"pid":1,"started_at_ms":0}}"#),
    )?;
    std::fs::write(device.state_dir().join("api.token"), TOKEN)?;

    let output = quick(&device, &[], &["dashboard", "--no-open"]).await?;
    assert_eq!(output.code, EXIT_ERROR, "{output:?}");
    assert!(output.stderr.contains("meari daemon"), "{output:?}");
    let accepted = listener.accept();
    assert!(
        matches!(&accepted, Err(error) if error.kind() == ErrorKind::WouldBlock),
        "the command connected to the stale port: {accepted:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// A fake daemon: the lock, the discovery file, and a listener with a fixed answer

/// Holds the daemon lock of `device`, writes `http.json` for a listener and the token file, and
/// answers the first request with `status` and `body`; the handle yields the request head.
async fn fake_daemon(
    device: &Device,
    status: &str,
    body: impl FnOnce(u16) -> String,
) -> TestResult<(LockGuard, u16, JoinHandle<SendResult<String>>)> {
    let lock = lock_daemon(device.state_dir(), LOCK_WAIT)?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    std::fs::write(
        device.state_dir().join("http.json"),
        format!(
            r#"{{"port":{port},"pid":{},"started_at_ms":0}}"#,
            std::process::id()
        ),
    )?;
    std::fs::write(device.state_dir().join("api.token"), TOKEN)?;
    let body = body(port);
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let answer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        let mut head = Vec::new();
        let mut buffer = [0_u8; 4096];
        while !String::from_utf8_lossy(&head).contains("\r\n\r\n") {
            let read = stream.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            head.extend_from_slice(buffer.get(..read).ok_or("read past the buffer")?);
        }
        stream.write_all(response.as_bytes()).await?;
        stream.shutdown().await?;
        Ok(String::from_utf8(head)?)
    });
    Ok((lock, port, answer))
}

fn code_answer(login_url: &str) -> String {
    format!(r#"{{"code":"{CODE}","login_url":"{login_url}","expires_in_secs":60}}"#)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_request_carries_the_token_to_the_discovered_port() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    let (_lock, port, answer) = fake_daemon(&device, "200 OK", |port| {
        code_answer(&format!("{}{CODE}", login_prefix(port)))
    })
    .await?;

    let output = quick(&device, &[], &["dashboard", "--no-open"]).await?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    assert_eq!(
        output.stdout.trim(),
        format!("{}{CODE}", login_prefix(port))
    );
    let head = tokio::time::timeout(WAIT, answer)
        .await??
        .map_err(|error| error.to_string())?;
    let mut lines = head.lines();
    assert_eq!(
        lines.next(),
        Some("POST /api/v1/session/code HTTP/1.1"),
        "{head}"
    );
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    assert!(
        headers.contains(&("x-meari-token".to_owned(), TOKEN.to_owned())),
        "{head}"
    );
    assert!(
        headers.contains(&("host".to_owned(), format!("127.0.0.1:{port}"))),
        "{head}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_from_the_daemon_is_an_error() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    let (_lock, _port, answer) = fake_daemon(&device, "401 Unauthorized", |_| {
        r#"{"error":"unauthorized","message":"A valid API token is required.","replaced_by":null}"#
            .to_owned()
    })
    .await?;

    let output = quick(&device, &[], &["dashboard"]).await?;
    assert_eq!(output.code, EXIT_ERROR, "{output:?}");
    assert!(output.browsed.is_empty(), "no browser was opened");
    assert!(
        !output.all_text().contains(TOKEN),
        "the token is not printed"
    );
    tokio::time::timeout(WAIT, answer)
        .await??
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_address_elsewhere_is_never_opened() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    for args in [&["dashboard"][..], &["dashboard", "--no-open"][..]] {
        let (lock, _port, answer) = fake_daemon(&device, "200 OK", |_| {
            code_answer(&format!("http://evil.example/login?code={CODE}"))
        })
        .await?;
        let output = quick(&device, &[], args).await?;
        assert_eq!(output.code, EXIT_ERROR, "{args:?}: {output:?}");
        assert!(
            output.browsed.is_empty(),
            "{args:?}: opened {:?}",
            output.browsed
        );
        assert!(
            !output.stdout.contains("evil.example"),
            "{args:?}: {output:?}"
        );
        tokio::time::timeout(WAIT, answer)
            .await??
            .map_err(|error| error.to_string())?;
        drop(lock);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_lock_with_a_closed_port_is_an_error() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    let _lock = lock_daemon(device.state_dir(), LOCK_WAIT)?;
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()?
        .port();
    std::fs::write(
        device.state_dir().join("http.json"),
        format!(
            r#"{{"port":{port},"pid":{},"started_at_ms":0}}"#,
            std::process::id()
        ),
    )?;
    std::fs::write(device.state_dir().join("api.token"), TOKEN)?;

    let output = quick(&device, &[], &["dashboard", "--no-open"]).await?;
    assert_eq!(output.code, EXIT_ERROR, "{output:?}");
    assert!(!output.stderr.trim().is_empty(), "{output:?}");
    assert!(
        !output.all_text().contains(TOKEN),
        "the token is not printed"
    );
    Ok(())
}
