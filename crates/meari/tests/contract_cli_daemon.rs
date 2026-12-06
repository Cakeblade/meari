//! Contract tests for `meari daemon` (docs/plans/M3.md M3-e e-02; docs/modules/daemon/interface.md
//! §6 "런타임 API", "보류와 결재"). The daemon runs in-process through `meari::run` with the fake
//! host; each test works next to it and then sends the stop signal. These run on real time with
//! the real file watcher, so the waits are generous.

#[expect(dead_code, reason = "the other command-line tests share this setup")]
mod cli_support;

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use meari::{EXIT_ERROR, EXIT_OK, EXIT_USAGE};
use meari_core::index::{IssueInbox as _, IssueKind};
use meari_engine::lock::daemon_running;
use meari_storage::memory::InMemoryObjectStore;
use tokio_util::sync::CancellationToken;

use cli_support::{Device, Output, TestResult, VAULT, eventually, expect_refusal, remote_files};

const WAIT: Duration = Duration::from_secs(20);

fn names(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|path| (*path).to_owned()).collect()
}

/// A command that must return by itself; fails instead of hanging when it does not.
async fn quick(command: impl Future<Output = TestResult<Output>>) -> TestResult<Output> {
    tokio::time::timeout(Duration::from_secs(10), command)
        .await
        .map_err(|_| "the command did not return within 10 s")?
}

/// Runs `body` next to `meari daemon --http-port 0 <flags>` on `device`, then sends the stop
/// signal; returns the daemon's output. Port 0 keeps parallel tests (and a real daemon on this
/// machine) off the default port.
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

/// A registered vault on device "pc-a" holding `files`.
async fn device_with(store: &Arc<InMemoryObjectStore>, files: &[&str]) -> TestResult<Device> {
    let device = Device::new("pc-a", store)?;
    device.add().await?;
    for file in files {
        device.write(file, file.as_bytes())?;
    }
    Ok(device)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daemon_syncs_until_it_is_told_to_stop() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device_with(&store, &["a.txt"]).await?;
    let output = alongside_daemon(&device, &["--debounce", "1"], async || {
        eventually("the startup round", WAIT, async || {
            Ok(remote_files(&store, VAULT).await? == names(&["a.txt"]))
        })
        .await?;
        let status = device.run(&["status"]).await?;
        if !status.stdout.starts_with("daemon: running\n") {
            return Err(format!("the status does not show the daemon: {status:?}").into());
        }
        device.write("b.txt", b"b")?;
        eventually("a watched edit goes up", WAIT, async || {
            Ok(remote_files(&store, VAULT).await?.contains("b.txt"))
        })
        .await
    })
    .await?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    assert!(
        !daemon_running(device.state_dir())?,
        "the daemon lock goes with the daemon"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approvals_from_the_inbox_run_in_the_daemon() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let files = ["a.txt", "b.txt", "c.txt"];
    let device = device_with(&store, &files).await?;
    let output = alongside_daemon(&device, &["--debounce", "1"], async || {
        eventually("the startup round", WAIT, async || {
            Ok(remote_files(&store, VAULT).await? == names(&files))
        })
        .await?;
        // Emptying the vault folder holds the vault until a person approves.
        for file in files {
            std::fs::remove_file(device.vault_dir().join(file))?;
        }
        eventually("a hold issue opens", WAIT, async || {
            Ok(device
                .run(&["inbox"])
                .await?
                .stdout
                .contains("mass_change_hold"))
        })
        .await?;
        let hold = device
            .index()?
            .list_issues(false)?
            .into_iter()
            .find(|issue| issue.kind == IssueKind::MassChangeHold)
            .ok_or("hold issue")?;
        if remote_files(&store, VAULT).await? != names(&files) {
            return Err("the remote changed before the approval".into());
        }

        let approve = device
            .run(&["inbox", "approve", &hold.issue_id.to_string()])
            .await?;
        if approve.code != EXIT_OK || !approve.stdout.contains("recorded") {
            return Err(format!("the approval was not recorded: {approve:?}").into());
        }
        eventually("the approved deletions run", WAIT, async || {
            Ok(remote_files(&store, VAULT).await?.is_empty())
        })
        .await?;
        eventually("the hold is resolved", WAIT, async || {
            Ok(device.run(&["inbox"]).await?.stdout == "no open issues\n")
        })
        .await
    })
    .await?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_daemon_on_the_same_state_folder_fails() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device_with(&store, &[]).await?;
    let output = alongside_daemon(&device, &[], async || {
        eventually("the daemon takes its lock", WAIT, async || {
            Ok(daemon_running(device.state_dir())?)
        })
        .await?;
        let twin = quick(Box::pin(device.run(&["daemon"]))).await?;
        if twin.code != EXIT_ERROR || !twin.stderr.contains("already running") {
            return Err(format!("the second daemon did not refuse: {twin:?}").into());
        }
        Ok(())
    })
    .await?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    Ok(())
}

#[tokio::test]
async fn the_daemon_refuses_bad_settings_and_flags_before_starting() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = device_with(&store, &[]).await?;
    let missing = quick(Box::pin(
        device.run_with(&[("MEARI_S3_SECRET_ACCESS_KEY", None)], &["daemon"]),
    ))
    .await?;
    expect_refusal(&missing, &["MEARI_S3_SECRET_ACCESS_KEY"])?;
    let bad_device = quick(Box::pin(
        device.run_with(&[("MEARI_DEVICE_NAME", Some("pc/a"))], &["daemon"]),
    ))
    .await?;
    expect_refusal(&bad_device, &["pc/a"])?;

    for flags in [
        ["--poll-interval", "0"],
        ["--debounce", "0"],
        ["--poll-interval", "soon"],
    ] {
        let mut args = vec!["daemon"];
        args.extend(flags);
        let output = quick(Box::pin(device.run(&args))).await?;
        assert_eq!(output.code, EXIT_USAGE, "{flags:?}: {output:?}");
    }
    assert!(!daemon_running(device.state_dir())?);
    Ok(())
}
