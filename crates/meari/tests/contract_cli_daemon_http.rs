//! Contract tests for how `meari daemon` puts its HTTP server together
//! (docs/modules/daemon/interface.md §6 "HTTP 계층과 조립"; docs/modules/frontend/interface.md
//! §2 서버 수명과 발견, §8②; docs/data-spec.md §5): the token file, the discovery file, the
//! loopback port, the startup and shutdown order, and the client's discovery steps. The daemon
//! runs in-process through `meari::run` on real time and a real loopback port (never paused
//! time), so the waits are generous.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other command-line tests share this setup")]
mod cli_support;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use meari::discovery::discover;
use meari::{EXIT_ERROR, EXIT_OK, EXIT_USAGE};
use meari_core::api::{HttpDiscovery, SessionCodeResponse, TOKEN_HEADER};
use meari_core::index::{IssueInbox as _, IssueKind};
use meari_engine::lock::{daemon_running, lock_daemon};
use meari_storage::memory::InMemoryObjectStore;
use tokio_util::sync::CancellationToken;

use cli_support::{Device, Output, TestResult, VAULT, eventually, remote_files};

const WAIT: Duration = Duration::from_secs(20);

fn discovery_path(state: &Path) -> std::path::PathBuf {
    state.join("http.json")
}

fn token_path(state: &Path) -> std::path::PathBuf {
    state.join("api.token")
}

fn is_lower_hex_64(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A command that must return by itself; fails instead of hanging when it does not.
async fn quick(device: &Device, args: &[&str]) -> TestResult<Output> {
    tokio::time::timeout(Duration::from_secs(15), device.run(args))
        .await
        .map_err(|_| "the command did not return within 15 s")?
}

/// Runs `body` next to `meari daemon --http-port 0 <flags>` on `device`, then sends the stop
/// signal; returns the daemon's output.
async fn alongside_daemon(
    device: &Device,
    flags: &[&str],
    body: impl AsyncFnOnce() -> TestResult,
) -> TestResult<Output> {
    let stop = CancellationToken::new();
    let mut args = vec!["daemon", "--http-port", "0"];
    args.extend_from_slice(flags);
    let daemon = device.run_until(&args, stop.clone());
    let driver = async {
        let result = body().await;
        stop.cancel();
        result
    };
    let (output, checked) = tokio::join!(daemon, driver);
    let output = output?;
    match checked {
        Ok(()) => Ok(output),
        Err(error) => Err(format!("{error}; the daemon said {output:?}").into()),
    }
}

/// The discovery file of this process's daemon, once it is there.
async fn served(device: &Device) -> TestResult<HttpDiscovery> {
    let path = discovery_path(device.state_dir());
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

fn client() -> TestResult<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()?)
}

fn token(device: &Device) -> TestResult<String> {
    Ok(std::fs::read_to_string(token_path(device.state_dir()))?)
}

async fn device(store: &Arc<InMemoryObjectStore>) -> TestResult<Device> {
    let device = Device::new("pc-a", store)?;
    device.add().await?;
    Ok(device)
}

// ---------------------------------------------------------------------------------------------
// Serving, discovery, and a clean stop

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daemon_serves_on_loopback_and_cleans_up_when_it_stops() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    // Left by a daemon that was killed: an old port, an old process.
    std::fs::write(
        discovery_path(device.state_dir()),
        br#"{"port":1,"pid":1,"started_at_ms":0}"#,
    )?;
    let output = alongside_daemon(&device, &[], async || {
        let discovery = served(&device).await?;
        if discovery.port == 1 || discovery.port == 0 {
            return Err(format!("not the bound port: {discovery:?}").into());
        }
        if discover(device.state_dir())? != Some(discovery) {
            return Err("discover does not see the running daemon".into());
        }
        let token = token(&device)?;
        if !is_lower_hex_64(&token) {
            return Err(format!("api.token is not 64 lowercase hex digits: {token:?}").into());
        }

        let client = client()?;
        let url = format!("http://127.0.0.1:{}/api/v1/session/code", discovery.port);
        let answer = client
            .post(&url)
            .header(TOKEN_HEADER, &token)
            .send()
            .await?;
        if answer.status() != reqwest::StatusCode::OK {
            return Err(format!("code request: {}", answer.status()).into());
        }
        let code: SessionCodeResponse = answer.json().await?;
        let expected = format!("http://127.0.0.1:{}/login?code=", discovery.port);
        if !code.login_url.starts_with(&expected) {
            return Err(format!("login_url {}", code.login_url).into());
        }
        let refused = client.post(&url).send().await?;
        if refused.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Err(format!("no token: {}", refused.status()).into());
        }
        // Only IPv4 loopback is bound.
        let ipv6 = format!("http://[::1]:{}/api/v1/session/code", discovery.port);
        if client
            .post(&ipv6)
            .header(TOKEN_HEADER, &token)
            .send()
            .await
            .is_ok()
        {
            return Err("the daemon answered on [::1]".into());
        }
        Ok(())
    })
    .await?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    assert!(
        !discovery_path(device.state_dir()).exists(),
        "a clean stop removes http.json"
    );
    assert!(!daemon_running(device.state_dir())?);
    assert_eq!(discover(device.state_dir())?, None);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_shutdown_endpoint_stops_the_daemon() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    let never = CancellationToken::new();
    let daemon = device.run_until(&["daemon", "--http-port", "0"], never);
    let driver = async {
        let discovery = served(&device).await?;
        let answer = client()?
            .post(format!(
                "http://127.0.0.1:{}/api/v1/shutdown",
                discovery.port
            ))
            .header(TOKEN_HEADER, token(&device)?)
            .send()
            .await?;
        if answer.status() != reqwest::StatusCode::ACCEPTED {
            return Err(format!("shutdown: {}", answer.status()).into());
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let (output, requested) =
        tokio::time::timeout(WAIT * 2, async { tokio::join!(daemon, driver) })
            .await
            .map_err(|_| "the daemon did not stop after the shutdown request")?;
    requested?;
    let output = output?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    assert!(!discovery_path(device.state_dir()).exists());
    assert!(!daemon_running(device.state_dir())?);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_keep_alive_connection_does_not_hold_up_the_stop() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    let client = client()?;
    let mut stopping = None;
    let output = alongside_daemon(&device, &[], async || {
        let discovery = served(&device).await?;
        // The response comes back and the connection stays open in the client's pool,
        // as a browser tab keeps it.
        let answer = client
            .post(format!(
                "http://127.0.0.1:{}/api/v1/session/code",
                discovery.port
            ))
            .header(TOKEN_HEADER, token(&device)?)
            .send()
            .await?;
        if !answer.status().is_success() {
            return Err(format!("code request: {}", answer.status()).into());
        }
        stopping = Some(Instant::now());
        Ok(())
    })
    .await?;
    let took = stopping.ok_or("never stopped")?.elapsed();
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    assert!(
        took < Duration::from_secs(10),
        "an idle connection held the stop for {took:?} (the grace is 30 s)"
    );
    drop(client);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The token file (data-spec §5)

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_token_file_is_made_once_and_kept() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    let mut first = String::new();
    let output = alongside_daemon(&device, &[], async || {
        served(&device).await?;
        first = token(&device)?;
        Ok(())
    })
    .await?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    assert!(is_lower_hex_64(&first), "{first:?}: no newline, lowercase");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(token_path(device.state_dir()))?
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "made with mode 600");
    }

    let output = alongside_daemon(&device, &[], async || {
        served(&device).await?;
        if token(&device)? != first {
            return Err("the token changed across a restart".into());
        }
        Ok(())
    })
    .await?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_token_file_stops_the_daemon_before_it_serves() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    std::fs::write(token_path(device.state_dir()), "not-a-token")?;
    let output = quick(&device, &["daemon", "--http-port", "0"]).await?;
    assert_eq!(output.code, EXIT_ERROR, "{output:?}");
    assert!(output.stderr.contains("api.token"), "{output:?}");
    assert!(
        !output.all_text().contains("not-a-token"),
        "the content is not echoed"
    );
    assert!(!discovery_path(device.state_dir()).exists());
    assert!(!daemon_running(device.state_dir())?);
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_file_others_can_read_stops_the_daemon() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    let path = token_path(device.state_dir());
    std::fs::write(&path, "a".repeat(64))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
    let output = quick(&device, &["daemon", "--http-port", "0"]).await?;
    assert_eq!(output.code, EXIT_ERROR, "{output:?}");
    assert!(output.stderr.contains("chmod 600"), "{output:?}");
    assert!(!discovery_path(device.state_dir()).exists());
    assert!(!daemon_running(device.state_dir())?);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The startup order

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_daemon_leaves_the_first_ones_discovery_file_alone() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    let output = alongside_daemon(&device, &[], async || {
        let discovery = served(&device).await?;
        let before = std::fs::read(discovery_path(device.state_dir()))?;
        let twin = quick(&device, &["daemon", "--http-port", "0"]).await?;
        if twin.code != EXIT_ERROR || !twin.stderr.contains("already running") {
            return Err(format!("the second daemon did not refuse: {twin:?}").into());
        }
        if std::fs::read(discovery_path(device.state_dir()))? != before {
            return Err("the second daemon touched http.json".into());
        }
        let answer = client()?
            .post(format!(
                "http://127.0.0.1:{}/api/v1/session/code",
                discovery.port
            ))
            .header(TOKEN_HEADER, token(&device)?)
            .send()
            .await?;
        if !answer.status().is_success() {
            return Err(format!("the first daemon stopped serving: {}", answer.status()).into());
        }
        Ok(())
    })
    .await?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_in_use_stops_the_daemon_without_a_discovery_file() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    // Exactly the address the daemon binds.
    let blocker = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = blocker.local_addr()?.port().to_string();
    let output = quick(&device, &["daemon", "--http-port", &port]).await?;
    assert_eq!(output.code, EXIT_ERROR, "{output:?}");
    assert!(
        output.stderr.contains(&port),
        "the message names the port: {output:?}"
    );
    assert!(!discovery_path(device.state_dir()).exists());
    assert!(!daemon_running(device.state_dir())?, "the lock is released");
    drop(blocker);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_port_flag_takes_zero_or_an_unprivileged_port() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    for port in ["80", "1023", "65536", "-1", "soon"] {
        let output = quick(&device, &["daemon", "--http-port", port]).await?;
        assert_eq!(output.code, EXIT_USAGE, "{port}: {output:?}");
    }
    assert!(!daemon_running(device.state_dir())?);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_requests_from_before_the_start_are_still_dropped() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    for file in ["a.txt", "b.txt", "c.txt"] {
        device.write(file, file.as_bytes())?;
    }
    assert_eq!(device.sync().await?.code, EXIT_OK);
    for file in ["a.txt", "b.txt", "c.txt"] {
        std::fs::remove_file(device.vault_dir().join(file))?;
    }
    // Emptying the vault holds the round; the approval comes while no daemon runs.
    device.sync().await?;
    let hold = device
        .index()?
        .list_issues(false)?
        .into_iter()
        .find(|issue| issue.kind == IssueKind::MassChangeHold)
        .ok_or("hold issue")?;
    // A request left behind by an earlier daemon that was killed before running it (the CLI
    // refuses to request approval while no daemon runs).
    device.index()?.request_approval(hold.issue_id)?;

    let output = alongside_daemon(&device, &[], async || {
        served(&device).await?;
        eventually("the old approval request is dropped", WAIT, async || {
            let issue = device
                .index()?
                .get_issue(hold.issue_id)?
                .ok_or("hold issue")?;
            Ok(!issue.approval_requested)
        })
        .await?;
        tokio::time::sleep(Duration::from_secs(3)).await;
        if remote_files(&store, VAULT).await?.len() != 3 {
            return Err("the dropped approval deleted files".into());
        }
        Ok(())
    })
    .await?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The client's discovery steps (frontend §2③)

#[test]
fn discovery_trusts_the_file_only_while_the_daemon_lock_is_held() -> TestResult {
    let state = tempfile::tempdir()?;
    assert_eq!(discover(state.path())?, None, "no file");
    assert!(
        !state.path().join("locks").exists(),
        "looking creates no lock folder"
    );

    let written = HttpDiscovery {
        port: 47_701,
        pid: 4242,
        started_at_ms: 1_765_000_000_000,
    };
    std::fs::write(discovery_path(state.path()), serde_json::to_vec(&written)?)?;
    assert_eq!(
        discover(state.path())?,
        None,
        "a stale file without the lock"
    );

    let lock = lock_daemon(state.path(), Duration::ZERO)?;
    assert_eq!(discover(state.path())?, Some(written));

    std::fs::write(discovery_path(state.path()), b"{not json")?;
    let broken = discover(state.path());
    assert!(
        matches!(&broken, Err(error) if error.kind() == std::io::ErrorKind::InvalidData),
        "{broken:?}"
    );
    drop(lock);
    assert_eq!(discover(state.path())?, None, "broken but stale");
    Ok(())
}
