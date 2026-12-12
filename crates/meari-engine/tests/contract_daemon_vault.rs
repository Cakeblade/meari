//! Contract tests for the vault loop (docs/modules/daemon/interface.md §6 "런타임 API"
//! `run_vault`, "보류와 결재"; docs/plans/M3.md M3-d d-02). Every test runs on paused time with
//! the default timings, a fake watcher, and in-memory stores. Tests assert outcomes (what reached
//! the remote, issues, vault status) and, where timing is the contract, bounds on round counts.

#[expect(
    dead_code,
    reason = "each test binary uses part of the shared round setup"
)]
mod round_support;

#[expect(
    dead_code,
    reason = "the daemon tests share this setup with the vault loop tests"
)]
mod daemon_support;

use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use meari_core::index::{
    InboxIssue, IssueInbox as _, IssueKind, IssueResolution, StateIndex, VaultState,
};
use meari_engine::daemon::outcome::{CONFLICT_COPY_DETAIL, round_record};
use meari_engine::lock::lock_vault;
use meari_engine::sync::SyncOptions;

use daemon_support::{
    FILES, FakeEvents, FlakyIndex, LoopOptions, VaultLoop, delete_limit, eventually, memory, names,
    quiet_polls, remote_files, secs,
};
use round_support::{Device, Fault, FaultStore, TestResult, VAULT, blob_key, options};

/// A device "pc-a" with `files`, its loop started, and its startup round done.
async fn running(files: &[&str], options: LoopOptions) -> TestResult<VaultLoop> {
    let remote = memory();
    let device = Device::new("pc-a", Arc::clone(&remote))?;
    for file in files {
        device.write(file, file.as_bytes())?;
    }
    let daemon = VaultLoop::start(device, remote, options)?;
    daemon.synced(files).await?;
    Ok(daemon)
}

/// Four of five synced files deleted locally: the loop holds the vault for approval.
async fn held(options: LoopOptions) -> TestResult<(VaultLoop, InboxIssue)> {
    let options = LoopOptions {
        limits: delete_limit(),
        ..options
    };
    let daemon = running(&FILES, options).await?;
    for file in FILES.iter().take(4) {
        daemon.device.remove(file)?;
    }
    daemon.events.emit(None)?;
    eventually("a hold issue opens", secs(10), async || {
        Ok(daemon.open_holds()?.len() == 1)
    })
    .await?;
    let issue = daemon.open_holds()?.pop().ok_or("hold issue")?;
    Ok((daemon, issue))
}

fn append(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)?
        .write_all(bytes)
}

// ---------------------------------------------------------------------------------------------
// Propagation

#[tokio::test(start_paused = true)]
async fn edits_flow_both_ways() -> TestResult {
    let daemon = running(&["a.txt"], LoopOptions::default()).await?;
    daemon.edit("notes/b.txt", b"from a")?;
    eventually("pc-a's edit reaches the remote", secs(10), async || {
        Ok(daemon.remote_files().await?.contains("notes/b.txt"))
    })
    .await?;

    let b = Device::new("pc-b", Arc::clone(&daemon.remote))?;
    b.sync().await?;
    assert_eq!(b.read("notes/b.txt")?, b"from a");
    b.write("c.txt", b"from b")?;
    b.sync().await?;
    eventually(
        "pc-b's edit reaches pc-a by polling",
        secs(30),
        async || {
            Ok(daemon
                .device
                .read("c.txt")
                .is_ok_and(|bytes| bytes == b"from b"))
        },
    )
    .await?;
    daemon.stop().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn this_devices_conflict_copies_open_issues() -> TestResult {
    let daemon = running(&["f.txt"], LoopOptions::default()).await?;
    let b = Device::new("pc-b", Arc::clone(&daemon.remote))?;
    b.sync().await?;
    // Both devices edit the same file; pc-b commits first, then pc-a's watcher reports.
    daemon.device.write("f.txt", b"mine")?;
    b.write("f.txt", b"theirs")?;
    b.sync().await?;
    daemon.events.changed("f.txt")?;

    eventually("a conflict issue opens", secs(10), async || {
        Ok(daemon.open_issues(IssueKind::Conflict)?.len() == 1)
    })
    .await?;
    let issue = daemon
        .open_issues(IssueKind::Conflict)?
        .pop()
        .ok_or("conflict issue")?;
    assert_eq!(issue.detail_msg, CONFLICT_COPY_DETAIL);
    assert_eq!(daemon.device.read(&issue.target_path)?, b"mine");
    assert_eq!(daemon.device.read("f.txt")?, b"theirs");
    daemon.stop().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_file_that_keeps_changing_is_deferred_while_the_rest_syncs() -> TestResult {
    let remote = memory();
    let faults = Arc::new(FaultStore::new(Arc::clone(&remote)));
    let device = Device::new("pc-a", remote)?;
    device.write("other.txt", b"other")?;
    device.write("app.log", b"log v1")?;
    let log = device.path("app.log");
    faults.set(Fault::BeforeBlobPut {
        key: Some(blob_key(b"log v1")),
        hook: Box::new(move || {
            // The program appends while the round uploads.
            if let Err(error) = append(&log, b" and more") {
                eprintln!("could not append during upload: {error}");
            }
        }),
    })?;
    let daemon = VaultLoop::start(device, faults, LoopOptions::default())?;

    eventually("the other file is not held back", secs(10), async || {
        Ok(daemon.remote_files().await?.contains("other.txt"))
    })
    .await?;
    assert!(
        !daemon.remote_files().await?.contains("app.log"),
        "the changing file waits"
    );
    eventually(
        "the log goes up once its wait ends",
        secs(120),
        async || Ok(daemon.remote_files().await?.contains("app.log")),
    )
    .await?;
    daemon.stop().await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Holds and approvals

#[tokio::test(start_paused = true)]
async fn a_hold_waits_for_approval_then_proceeds() -> TestResult {
    let (daemon, issue) = held(LoopOptions::default()).await?;
    assert_eq!(daemon.vault()?.state, VaultState::Hold);
    tokio::time::sleep(secs(60)).await;
    assert_eq!(
        daemon.remote_files().await?,
        names(&FILES),
        "nothing is deleted before approval"
    );

    daemon.device.index.request_approval(issue.issue_id)?;
    eventually("the approved deletions run", secs(10), async || {
        Ok(daemon.remote_files().await? == names(&["f5.txt"]))
    })
    .await?;
    assert_eq!(
        daemon.issue(issue.issue_id)?.resolution,
        Some(IssueResolution::Completed)
    );
    assert_eq!(daemon.vault()?.state, VaultState::Synced);
    daemon.stop().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_changed_judgment_replaces_the_hold_instead_of_running_it() -> TestResult {
    let (daemon, first) = held(LoopOptions::default()).await?;
    // The last file goes too, and the approval of the old judgment arrives afterwards.
    daemon.device.remove("f5.txt")?;
    daemon.events.emit(None)?;
    daemon.device.index.request_approval(first.issue_id)?;

    eventually("the stale approval is superseded", secs(10), async || {
        Ok(daemon.issue(first.issue_id)?.resolution == Some(IssueResolution::Superseded))
    })
    .await?;
    let open = daemon.open_holds()?;
    assert_eq!(open.len(), 1);
    assert_ne!(open[0].approval_token, first.approval_token);
    assert_eq!(
        daemon.remote_files().await?,
        names(&FILES),
        "the stale approval deleted nothing"
    );
    daemon.stop().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_hold_released_by_the_cli_lets_the_daemon_go_on() -> TestResult {
    // No polls: only the mailbox can tell the loop that the hold went away.
    let quiet = LoopOptions {
        config: quiet_polls(),
        ..LoopOptions::default()
    };
    let (daemon, issue) = held(quiet).await?;
    let before = daemon.probe.manifest_gets();

    // `meari sync --accept <token>`: the CLI takes the vault lock, runs a round, and records it.
    let cli = lock_vault(daemon.state.path(), VAULT, Duration::ZERO)?;
    let accept = SyncOptions {
        safety_limits: delete_limit(),
        accept_token: issue.approval_token.clone(),
        ..options("pc-a")
    };
    let result = daemon.device.engine.sync_once(VAULT, &accept).await;
    let record = round_record(&result, 1, None).ok_or("the CLI round records nothing")?;
    daemon.device.index.record_round(VAULT, &record)?;
    drop(cli);
    assert_eq!(daemon.remote_files().await?, names(&["f5.txt"]));

    eventually("the loop notices and runs a round", secs(10), async || {
        Ok(daemon.probe.manifest_gets() > before)
    })
    .await?;
    tokio::time::sleep(secs(60)).await;
    assert_eq!(daemon.open_holds()?, Vec::new());
    assert_eq!(daemon.vault()?.state, VaultState::Synced);
    daemon.stop().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_held_vault_takes_no_remote_changes() -> TestResult {
    let (daemon, _issue) = held(LoopOptions::default()).await?;
    let b = Device::new("pc-b", Arc::clone(&daemon.remote))?;
    b.sync().await?;
    b.write("new.txt", b"from b")?;
    b.sync().await?;
    tokio::time::sleep(secs(90)).await;
    assert!(
        !daemon.device.path("new.txt").exists(),
        "a hold stops the whole vault"
    );
    assert_eq!(daemon.vault()?.state, VaultState::Hold);
    daemon.stop().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_failed_record_is_written_again_before_anything_else() -> TestResult {
    let remote = memory();
    let device = Device::new("pc-a", Arc::clone(&remote))?;
    for file in FILES {
        device.write(file, file.as_bytes())?;
    }
    let flaky = Arc::new(FlakyIndex::new(Arc::clone(&device.index)));
    let index: Arc<dyn StateIndex> = Arc::<FlakyIndex>::clone(&flaky);
    let options = LoopOptions {
        limits: delete_limit(),
        index: Some(index),
        ..LoopOptions::default()
    };
    let daemon = VaultLoop::start(device, remote, options)?;
    daemon.synced(&FILES).await?;

    flaky.fail_records(1)?;
    let before = daemon.probe.manifest_gets();
    for file in FILES.iter().take(4) {
        daemon.device.remove(file)?;
    }
    daemon.events.emit(None)?;
    eventually(
        "the hold issue opens once the record is written again",
        secs(15),
        async || Ok(daemon.open_holds()?.len() == 1),
    )
    .await?;
    tokio::time::sleep(secs(20)).await;
    assert_eq!(
        daemon.probe.manifest_gets() - before,
        1,
        "only the judging round ran; a missing record must not look like a released hold"
    );
    daemon.stop().await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Errors, locks, and signals

#[tokio::test(start_paused = true)]
async fn a_storage_outage_backs_off_then_recovers() -> TestResult {
    let daemon = running(&["a.txt"], LoopOptions::default()).await?;
    daemon.probe.set_down(true);
    daemon.edit("b.txt", b"b")?;
    eventually("the outage is recorded", secs(10), async || {
        Ok(daemon.vault()?.last_error.is_some())
    })
    .await?;

    let before = daemon.probe.manifest_gets();
    tokio::time::sleep(secs(600)).await;
    let retries = daemon.probe.manifest_gets() - before;
    assert!(
        (5..=8).contains(&retries),
        "{retries} rounds in 10 minutes; retries back off from 5 s, doubling up to 5 min"
    );

    daemon.probe.set_down(false);
    eventually("the edit goes up after the outage", secs(400), async || {
        Ok(daemon.remote_files().await?.contains("b.txt") && daemon.vault()?.last_error.is_none())
    })
    .await?;
    daemon.stop().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_vault_locked_by_the_cli_waits_without_an_error() -> TestResult {
    let daemon = running(&["a.txt"], LoopOptions::default()).await?;
    let cli = lock_vault(daemon.state.path(), VAULT, Duration::ZERO)?;
    daemon.edit("b.txt", b"b")?;
    tokio::time::sleep(secs(20)).await;
    assert!(!daemon.remote_files().await?.contains("b.txt"));
    assert_eq!(
        daemon.vault()?.last_error,
        None,
        "a busy lock is not an error"
    );

    drop(cli);
    eventually(
        "the edit goes through once the CLI is done",
        secs(6),
        async || Ok(daemon.remote_files().await?.contains("b.txt")),
    )
    .await?;
    daemon.stop().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn resuming_from_sleep_polls_at_once() -> TestResult {
    let quiet = LoopOptions {
        config: quiet_polls(),
        ..LoopOptions::default()
    };
    let daemon = running(&["a.txt"], quiet).await?;
    let heads = daemon.probe.manifest_heads();
    tokio::time::sleep(secs(60)).await;
    assert_eq!(
        daemon.probe.manifest_heads(),
        heads,
        "no polls with a one-hour interval"
    );
    daemon.resume();
    eventually("a poll right after resuming", secs(1), async || {
        Ok(daemon.probe.manifest_heads() > heads)
    })
    .await?;
    daemon.stop().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_cancels_a_running_round_without_recording_it() -> TestResult {
    let daemon = running(&["a.txt"], LoopOptions::default()).await?;
    daemon.probe.set_hang(true);
    daemon.edit("b.txt", b"b")?;
    tokio::time::sleep(secs(5)).await;
    let remote = Arc::clone(&daemon.remote);

    let device = daemon.stop().await?;
    let vault = device.index.get_vault(VAULT)?.ok_or("vault")?;
    assert_eq!(vault.last_error, None, "a cancelled round is not recorded");
    assert!(!remote_files(remote.as_ref()).await?.contains("b.txt"));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Watching

#[tokio::test(start_paused = true)]
async fn a_failed_watch_is_recorded_and_safety_scans_cover() -> TestResult {
    let events = Arc::new(FakeEvents::failing());
    let failing = LoopOptions {
        events: Arc::clone(&events),
        ..LoopOptions::default()
    };
    let daemon = running(&["a.txt"], failing).await?;
    assert!(daemon.vault()?.watch_error.is_some());

    daemon.device.write("b.txt", b"b")?;
    eventually(
        "a safety scan finds the unwatched edit",
        secs(90),
        async || Ok(daemon.remote_files().await?.contains("b.txt")),
    )
    .await?;
    events.set_failing(false);
    eventually("the watch is set up again", secs(90), async || {
        Ok(daemon.vault()?.watch_error.is_none())
    })
    .await?;
    daemon.edit("c.txt", b"c")?;
    eventually("the new watch reports edits", secs(10), async || {
        Ok(daemon.remote_files().await?.contains("c.txt"))
    })
    .await?;
    daemon.stop().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_lost_watch_is_set_up_again() -> TestResult {
    let daemon = running(&["a.txt"], LoopOptions::default()).await?;
    assert_eq!(daemon.events.calls(), 1);
    // A change whose path is unknown (overflow, a watch error) may mean the watch is gone.
    daemon.events.emit(None)?;
    eventually(
        "an unknown change sets the watch up again",
        secs(10),
        async || Ok(daemon.events.calls() == 2),
    )
    .await?;
    daemon.events.lose()?;
    eventually("a closed watch is set up again", secs(90), async || {
        Ok(daemon.events.calls() == 3)
    })
    .await?;
    daemon.edit("c.txt", b"c")?;
    eventually("the new watch reports edits", secs(10), async || {
        Ok(daemon.remote_files().await?.contains("c.txt"))
    })
    .await?;
    daemon.stop().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_vault_root_that_comes_back_is_watched_again() -> TestResult {
    let daemon = running(&["a.txt"], LoopOptions::default()).await?;
    let root = daemon.device.root().to_path_buf();
    let mut away_name = root.file_name().ok_or("root name")?.to_owned();
    away_name.push("-away");
    let away = root.with_file_name(away_name);
    std::fs::rename(&root, &away)?;
    daemon.events.emit(None)?;
    eventually("the missing root is recorded", secs(10), async || {
        Ok(daemon.vault()?.last_error.is_some())
    })
    .await?;

    std::fs::rename(&away, &root)?;
    let calls = daemon.events.calls();
    eventually(
        "the vault recovers after the configuration wait",
        secs(700),
        async || Ok(daemon.vault()?.last_error.is_none() && daemon.events.calls() > calls),
    )
    .await?;
    daemon.edit("b.txt", b"b")?;
    eventually("the new watch reports edits", secs(10), async || {
        Ok(daemon.remote_files().await?.contains("b.txt"))
    })
    .await?;
    daemon.stop().await?;
    Ok(())
}
