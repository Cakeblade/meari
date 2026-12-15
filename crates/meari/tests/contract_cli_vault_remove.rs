//! Contract tests for `meari vault remove` (docs/modules/frontend/interface.md §5② "볼트 해제";
//! docs/modules/daemon/interface.md §6 "볼트 해제"; docs/plans/M6.md "M6-b 설계" b-01b): with a
//! running daemon the command asks it over HTTP (`DELETE /api/v1/vaults/{id}`); without one it
//! removes the registration itself. Either way the vault folder and the remote are kept.
//! The real daemon runs in-process on a real loopback port; a fake daemon (the daemon lock,
//! `http.json`, and a listener with a fixed answer) checks the request and the error message.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other command-line tests share this setup")]
mod cli_support;

use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;

use meari::{EXIT_ERROR, EXIT_OK};
use meari_core::api::HttpDiscovery;
use meari_core::index::StateIndex as _;
use meari_engine::lock::{LOCK_WAIT, lock_daemon, lock_vault};
use meari_storage::memory::InMemoryObjectStore;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;

use cli_support::{Device, Output, TestResult, VAULT, eventually};

const WAIT: Duration = Duration::from_secs(20);
const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
/// An engine temporary file name of the generated shape.
const TEMP: &str = ".meari-ab12CD.tmp";

fn removed_line(id: &str) -> String {
    format!("removed {id} from this device; its folder and the remote are kept\n")
}

/// A command that must return by itself; fails instead of hanging when it does not.
async fn quick(device: &Device, args: &[&str]) -> TestResult<Output> {
    tokio::time::timeout(Duration::from_secs(15), device.run(args))
        .await
        .map_err(|_| "the command did not return within 15 s")?
}

async fn remove(device: &Device, id: &str) -> TestResult<Output> {
    quick(device, &["vault", "remove", id]).await
}

fn expect_removed(output: &Output, id: &str) -> TestResult {
    if output.code != EXIT_OK || output.stdout != removed_line(id) {
        return Err(format!("vault remove {id}: {output:?}").into());
    }
    Ok(())
}

fn expect_failed(output: &Output, mentions: &str) -> TestResult {
    if output.code != EXIT_ERROR || !output.stderr.contains(mentions) {
        return Err(format!("expected exit 1 mentioning {mentions:?}: {output:?}").into());
    }
    if output.all_text().contains(TOKEN) {
        return Err("the token was printed".into());
    }
    Ok(())
}

fn registered(device: &Device, id: &str) -> TestResult<bool> {
    Ok(device.index()?.get_vault(id)?.is_some())
}

async fn device(store: &Arc<InMemoryObjectStore>) -> TestResult<Device> {
    let device = Device::new("pc-a", store)?;
    device.write("a.txt", b"kept")?;
    device.add().await?;
    Ok(device)
}

/// Runs `body` next to `meari daemon --http-port 0` on `device`, then sends the stop signal; the
/// daemon must then stop cleanly.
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

/// Waits until this process's daemon serves HTTP and has recorded a round of `VAULT`. The
/// discovery file is written before the supervisor listens for removals; the round comes after.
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
    eventually("the daemon records a round", WAIT, async || {
        Ok(device
            .index()?
            .get_vault(VAULT)?
            .is_some_and(|vault| vault.last_synced_at_ms.is_some()))
    })
    .await?;
    found.ok_or_else(|| "no discovery file".into())
}

// ---------------------------------------------------------------------------------------------
// Without a daemon: the command removes the registration itself

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_daemon_it_cleans_up_and_forgets_the_vault() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    device.write(TEMP, b"partial download")?;

    expect_removed(&remove(&device, VAULT).await?, VAULT)?;
    assert!(!registered(&device, VAULT)?, "the registration is gone");
    assert!(
        !device.vault_dir().join(TEMP).exists(),
        "the leftover temporary file is removed"
    );
    assert_eq!(
        std::fs::read(device.vault_dir().join("a.txt"))?,
        b"kept",
        "the vault's files are kept"
    );
    let listed = quick(&device, &["vault", "list"]).await?;
    assert!(!listed.stdout.contains(VAULT), "{listed:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_or_invalid_vault_is_an_error() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let fresh = Device::new("pc-a", &store)?;
    expect_failed(&remove(&fresh, VAULT).await?, "not registered")?;
    let invalid = remove(&fresh, "Papers").await?;
    assert_eq!(invalid.code, EXIT_ERROR, "{invalid:?}");
    assert!(
        !fresh.state_dir().join("state.db").exists(),
        "no state database is created"
    );

    let device = device(&store).await?;
    expect_failed(&remove(&device, "notes").await?, "not registered")?;
    assert!(registered(&device, VAULT)?, "the other vault stays");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_vault_in_use_by_another_process_stays() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    let held = lock_vault(device.state_dir(), VAULT, Duration::ZERO)?;

    expect_failed(&remove(&device, VAULT).await?, "in use")?;
    assert!(registered(&device, VAULT)?, "the registration stays");
    drop(held);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_vault_whose_folder_was_deleted_is_removed() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    std::fs::remove_dir_all(device.vault_dir())?;

    expect_removed(&remove(&device, VAULT).await?, VAULT)?;
    assert!(!registered(&device, VAULT)?);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_discovery_file_is_ignored() -> TestResult {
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

    expect_removed(&remove(&device, VAULT).await?, VAULT)?;
    assert!(!registered(&device, VAULT)?);
    let accepted = listener.accept();
    assert!(
        matches!(&accepted, Err(error) if error.kind() == ErrorKind::WouldBlock),
        "the command connected to the stale port: {accepted:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_starting_or_stopping_is_an_error() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    // The daemon lock is held but no discovery file is published yet.
    let lock = lock_daemon(device.state_dir(), LOCK_WAIT)?;

    expect_failed(&remove(&device, VAULT).await?, "try again")?;
    assert!(registered(&device, VAULT)?, "the registration stays");
    drop(lock);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// With the real daemon: the command asks it over HTTP

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_a_daemon_it_asks_the_daemon_which_keeps_running() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    alongside_daemon(&device, async || {
        served(&device).await?;
        expect_removed(&remove(&device, VAULT).await?, VAULT)?;
        if registered(&device, VAULT)? {
            return Err("the registration stays".into());
        }
        if std::fs::read(device.vault_dir().join("a.txt"))? != b"kept" {
            return Err("the vault's files changed".into());
        }
        // The daemon still answers: the vault is no longer registered there.
        expect_failed(&remove(&device, VAULT).await?, "not registered")?;
        if !device.state_dir().join("http.json").exists() {
            return Err("the daemon stopped serving".into());
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_token_file_is_an_error() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    alongside_daemon(&device, async || {
        served(&device).await?;
        let token = device.state_dir().join("api.token");
        let original = std::fs::read_to_string(&token)?;
        let wrong = "f".repeat(64);
        std::fs::write(&token, &wrong)?;
        let refused = remove(&device, VAULT).await?;
        std::fs::write(&token, &original)?;

        if refused.code != EXIT_ERROR || refused.stderr.trim().is_empty() {
            return Err(format!("a token the daemon refuses: {refused:?}").into());
        }
        if refused.all_text().contains(&wrong) || refused.all_text().contains(&original) {
            return Err("a token was printed".into());
        }
        if !registered(&device, VAULT)? {
            return Err("the registration was removed".into());
        }
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// A fake daemon: the lock, the discovery file, and a listener with a fixed answer

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_request_carries_the_token_and_a_refusal_shows_its_message() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device(&store).await?;
    let _lock = lock_daemon(device.state_dir(), LOCK_WAIT)?;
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
    let message = "The vault did not stop in time. Try again.";
    let body = format!(r#"{{"error":"unavailable","message":"{message}","replaced_by":null}}"#);
    let response = format!(
        "HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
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
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(String::from_utf8(head)?)
    });

    let output = remove(&device, VAULT).await?;
    expect_failed(&output, message)?;
    assert!(registered(&device, VAULT)?, "nothing was removed here");
    let head = tokio::time::timeout(WAIT, answer)
        .await??
        .map_err(|error| error.to_string())?;
    let mut lines = head.lines();
    assert_eq!(
        lines.next(),
        Some(format!("DELETE /api/v1/vaults/{VAULT} HTTP/1.1").as_str()),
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
    Ok(())
}
