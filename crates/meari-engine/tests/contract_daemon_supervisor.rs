//! Contract tests for the daemon supervisor (docs/modules/daemon/interface.md §6 "런타임 API"
//! `run_daemon`, `resumed_from_sleep`; docs/plans/M3.md M3-d d-03). Paused time, a fake watcher,
//! and in-memory stores, as in the vault loop tests.

#[expect(
    dead_code,
    reason = "each test binary uses part of the shared round setup"
)]
mod round_support;

#[expect(dead_code, reason = "the vault loop tests share this setup")]
mod daemon_support;

use std::path::Path;
use std::sync::Arc;

use meari_core::index::{IssueInbox as _, RemoteIdentity, StateIndex};
use meari_core::model::manifest_object_key;
use meari_core::storage::ObjectStore;
use meari_engine::daemon::outcome::round_record;
use meari_engine::daemon::runtime::{DaemonError, resumed_from_sleep};
use meari_engine::lock::daemon_running;
use meari_engine::sync::{EngineError, SyncOptions};

use daemon_support::{
    DaemonRun, FILES, FlakyIndex, LoopOptions, StoreProbe, delete_limit, eventually, memory, names,
    remote_files_in, secs,
};
use round_support::{Device, TestResult, VAULT, options, remote_identity};

/// Device "pc-a", its store, and a probe over that store.
struct Setup {
    device: Device,
    remote: Arc<dyn ObjectStore>,
    probe: Arc<StoreProbe>,
}

/// Device "pc-a" with `files` in its vault.
fn device_with(files: &[&str]) -> TestResult<Setup> {
    let remote = memory();
    let device = Device::new("pc-a", Arc::clone(&remote))?;
    for file in files {
        device.write(file, file.as_bytes())?;
    }
    let probe = Arc::new(StoreProbe::new(Arc::clone(&remote)));
    Ok(Setup {
        device,
        remote,
        probe,
    })
}

fn utf8(path: &Path) -> TestResult<&str> {
    Ok(path.to_str().ok_or("non-UTF-8 temporary path")?)
}

#[tokio::test(start_paused = true)]
async fn only_one_daemon_runs_per_state_folder() -> TestResult {
    let Setup { device, probe, .. } = device_with(&[])?;
    let state = tempfile::tempdir()?;
    let daemon = DaemonRun::start(state.path(), &device.index, &probe, LoopOptions::default());
    eventually("the daemon takes its lock", secs(5), async || {
        Ok(daemon_running(state.path())?)
    })
    .await?;

    let twin = daemon.spawn_twin().await?;
    assert!(matches!(twin, Err(DaemonError::AlreadyRunning)), "{twin:?}");

    let (result, _) = daemon.stop().await?;
    result?;
    assert!(
        !daemon_running(state.path())?,
        "the lock goes with the daemon"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn vaults_registered_while_running_are_picked_up() -> TestResult {
    let Setup {
        device,
        remote,
        probe,
    } = device_with(&["a.txt"])?;
    let state = tempfile::tempdir()?;
    let daemon = DaemonRun::start(state.path(), &device.index, &probe, LoopOptions::default());
    eventually("the first vault syncs", secs(10), async || {
        Ok(remote_files_in(remote.as_ref(), VAULT).await? == names(&["a.txt"]))
    })
    .await?;

    let notes = tempfile::tempdir()?;
    std::fs::write(notes.path().join("n.txt"), b"n")?;
    device
        .index
        .register_vault("notes", utf8(notes.path())?, &remote_identity())?;
    eventually(
        "a vault registered while running syncs too",
        secs(15),
        async || Ok(remote_files_in(remote.as_ref(), "notes").await? == names(&["n.txt"])),
    )
    .await?;
    assert_eq!(daemon.events.calls(), 2, "one watch per vault");

    let (result, _) = daemon.stop().await?;
    result?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn approval_requests_from_before_the_start_are_dropped_unrun() -> TestResult {
    let Setup {
        device,
        remote,
        probe,
    } = device_with(&FILES)?;
    device.sync().await?;
    for file in FILES.iter().take(4) {
        device.remove(file)?;
    }
    // A hold judged and approved while no daemon ran.
    let limited = SyncOptions {
        safety_limits: delete_limit(),
        ..options("pc-a")
    };
    let judged = device.sync_with(&limited).await;
    let record = round_record(&judged, 1, None).ok_or("the judgment records nothing")?;
    device.index.record_round(VAULT, &record)?;
    let hold = device.index.list_issues(false)?.pop().ok_or("hold issue")?;
    device.index.request_approval(hold.issue_id)?;

    let state = tempfile::tempdir()?;
    let strict = LoopOptions {
        limits: delete_limit(),
        ..LoopOptions::default()
    };
    let daemon = DaemonRun::start(state.path(), &device.index, &probe, strict);
    eventually("the old request is dropped", secs(5), async || {
        let issue = device.index.get_issue(hold.issue_id)?.ok_or("issue")?;
        Ok(!issue.approval_requested)
    })
    .await?;
    tokio::time::sleep(secs(60)).await;
    assert_eq!(
        remote_files_in(remote.as_ref(), VAULT).await?,
        names(&FILES),
        "the dropped approval deleted nothing"
    );
    let issue = device.index.get_issue(hold.issue_id)?.ok_or("issue")?;
    assert_eq!(
        issue.resolution, None,
        "the hold waits for a fresh approval"
    );

    let (result, _) = daemon.stop().await?;
    result?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_vault_bound_to_another_remote_is_recorded_not_run() -> TestResult {
    let Setup {
        device,
        remote,
        probe,
    } = device_with(&["a.txt"])?;
    let elsewhere = tempfile::tempdir()?;
    std::fs::write(elsewhere.path().join("x.txt"), b"x")?;
    let other = RemoteIdentity::new("https://example.r2.cloudflarestorage.com", "another-bucket");
    device
        .index
        .register_vault("other", utf8(elsewhere.path())?, &other)?;

    let state = tempfile::tempdir()?;
    let daemon = DaemonRun::start(state.path(), &device.index, &probe, LoopOptions::default());
    let expected = EngineError::RemoteMismatch {
        registered: other,
        configured: remote_identity(),
    }
    .to_string();
    eventually("the mismatch is recorded", secs(10), async || {
        let vault = device.index.get_vault("other")?.ok_or("vault")?;
        Ok(vault.last_error.as_deref() == Some(expected.as_str()))
    })
    .await?;
    eventually("the matching vault still syncs", secs(10), async || {
        Ok(remote_files_in(remote.as_ref(), VAULT).await? == names(&["a.txt"]))
    })
    .await?;

    tokio::time::sleep(secs(60)).await;
    assert_eq!(
        daemon.events.calls(),
        1,
        "only the vault on the configured remote is watched"
    );
    assert!(
        remote.head(&manifest_object_key("other")).await?.is_none(),
        "no round ran for the other vault"
    );
    let (result, _) = daemon.stop().await?;
    result?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_remote_mismatch_that_could_not_be_recorded_is_recorded_later() -> TestResult {
    let Setup { device, probe, .. } = device_with(&[])?;
    let elsewhere = tempfile::tempdir()?;
    let other = RemoteIdentity::new("https://example.r2.cloudflarestorage.com", "another-bucket");
    // "other" sorts before "papers", so its record is the first one the daemon writes.
    device
        .index
        .register_vault("other", utf8(elsewhere.path())?, &other)?;
    let flaky = Arc::new(FlakyIndex::new(Arc::clone(&device.index)));
    flaky.fail_records(1)?;
    let index: Arc<dyn StateIndex> = Arc::<FlakyIndex>::clone(&flaky);
    let options = LoopOptions {
        index: Some(index),
        ..LoopOptions::default()
    };

    let state = tempfile::tempdir()?;
    let daemon = DaemonRun::start(state.path(), &device.index, &probe, options);
    eventually(
        "the mismatch is recorded on a later pass",
        secs(15),
        async || {
            let vault = device.index.get_vault("other")?.ok_or("vault")?;
            Ok(vault.last_error.is_some())
        },
    )
    .await?;
    let (result, _) = daemon.stop().await?;
    result?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_vault_loop_that_dies_is_started_again() -> TestResult {
    let Setup {
        device,
        remote,
        probe,
    } = device_with(&["a.txt"])?;
    probe.panic_next_read();
    let state = tempfile::tempdir()?;
    let daemon = DaemonRun::start(state.path(), &device.index, &probe, LoopOptions::default());
    eventually("a new loop syncs the vault", secs(15), async || {
        Ok(remote_files_in(remote.as_ref(), VAULT).await? == names(&["a.txt"]))
    })
    .await?;
    assert_eq!(
        daemon.events.calls(),
        2,
        "the new loop set up its own watch"
    );

    let (result, _) = daemon.stop().await?;
    result?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_idle_daemon_stops_at_once() -> TestResult {
    let Setup {
        device,
        remote,
        probe,
    } = device_with(&["a.txt"])?;
    let state = tempfile::tempdir()?;
    let daemon = DaemonRun::start(state.path(), &device.index, &probe, LoopOptions::default());
    eventually("the startup round", secs(10), async || {
        Ok(remote_files_in(remote.as_ref(), VAULT).await? == names(&["a.txt"]))
    })
    .await?;

    let (result, waited) = daemon.stop().await?;
    result?;
    assert!(waited < secs(1), "waited {waited:?} with nothing running");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_gives_up_on_a_round_stuck_in_its_commit_after_the_grace() -> TestResult {
    let Setup { device, probe, .. } = device_with(&["a.txt"])?;
    probe.set_hang_commits(true);
    let state = tempfile::tempdir()?;
    let daemon = DaemonRun::start(state.path(), &device.index, &probe, LoopOptions::default());
    eventually("the startup round starts", secs(10), async || {
        Ok(probe.manifest_gets() >= 1)
    })
    .await?;
    // The round is now waiting on its commit, which cancellation never interrupts.
    tokio::time::sleep(secs(1)).await;

    let (result, waited) = daemon.stop().await?;
    result?;
    assert!(
        waited >= secs(30) && waited < secs(32),
        "waited {waited:?}; the grace is 30 s"
    );
    Ok(())
}

#[test]
fn sleep_shows_as_the_wall_clock_running_ahead() {
    let gap = secs(10);
    let table = [
        (Some(secs(60)), secs(60), false),
        (Some(secs(70)), secs(60), false),
        (Some(secs(71)), secs(60), true),
        (Some(secs(3600)), secs(5), true),
        (Some(secs(5)), secs(60), false),
        (None, secs(60), false),
    ];
    for (wall, monotonic, resumed) in table {
        assert_eq!(
            resumed_from_sleep(wall, monotonic, gap),
            resumed,
            "wall {wall:?}, monotonic {monotonic:?}"
        );
    }
}
