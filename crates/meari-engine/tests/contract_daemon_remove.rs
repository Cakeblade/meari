//! Contract tests for disconnecting a vault (docs/modules/daemon/interface.md §6 "볼트 해제",
//! "오류 분류"; docs/plans/M6.md "M6-a 설계" a-02a and a-02b): the vault loop's safety net, the
//! removal of leftover engine temporary files by name, `disconnect_vault`, and GC approvals whose
//! issue went with its vault. Loop and daemon tests run on paused time; `disconnect_vault` tests
//! run on real time because taking a lock sleeps for real.
//! Written by the lead before the implementation; workers must not edit this file.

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

#[expect(
    dead_code,
    reason = "The shared GC support also serves the lease and run tests"
)]
mod gc_support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::FutureExt as _;
use meari_core::builtin::DefaultPathFilter;
use meari_core::daemon::PathFilter;
use meari_core::index::{IssueInbox as _, IssueKind, RoundRecord, StateIndex, TrashCheck};
use meari_core::model::manifest_object_key;
use meari_core::storage::ObjectStore;
use meari_engine::daemon::gc_schedule::GcSchedule;
use meari_engine::daemon::outcome::TrashLimits;
use meari_engine::daemon::runtime::{RemoveVaultError, VaultExit, disconnect_vault};
use meari_engine::lock::lock_vault;
use meari_index::sqlite::SqliteStateIndex;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use daemon_support::{
    DaemonRun, FlakyIndex, LoopOptions, StoreProbe, VaultLoop, eventually, memory, quiet_polls,
    secs,
};
use gc_support::{Bucket, DAY_MS, Event, HOUR_MS, T0, file, lease, manifest, trashed};
use round_support::{Device, TestResult, VAULT, remote_identity};

const OTHER: &str = "notes";
/// An engine temporary file name of the generated shape (`.meari-` + six letters or digits).
const TEMP: &str = ".meari-ab12CD.tmp";

macro_rules! hook {
    ($($body:tt)*) => {
        Box::new(move || async move { $($body)* }.boxed()) as gc_support::Hook
    };
}

fn utf8(path: &Path) -> TestResult<&str> {
    path.to_str().ok_or_else(|| "non-UTF-8 temp path".into())
}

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

fn lock_is_free(state_dir: &Path) -> bool {
    lock_vault(state_dir, VAULT, Duration::ZERO).is_ok()
}

// ---- The vault loop's safety net (interface §6 "오류 분류": 해제됨) ----

#[tokio::test(start_paused = true)]
async fn a_loop_whose_registration_is_gone_ends_at_its_next_round() -> TestResult {
    let daemon = running(&["a.txt"], LoopOptions::default()).await?;
    daemon.device.index.remove_vault(VAULT)?;

    daemon.edit("b.txt", b"b")?;
    let ended = daemon.ended(secs(30)).await?;
    assert_eq!(ended.exit, VaultExit::Removed);
    assert!(
        lock_is_free(ended.state.path()),
        "the loop let go of the vault lock"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_round_record_that_finds_no_vault_ends_the_loop_without_retrying() -> TestResult {
    let remote = memory();
    let device = Device::new("pc-a", Arc::clone(&remote))?;
    device.write("a.txt", b"a")?;
    let flaky = Arc::new(FlakyIndex::new(Arc::clone(&device.index)));
    let index: Arc<dyn StateIndex> = Arc::<FlakyIndex>::clone(&flaky);
    let daemon = VaultLoop::start(
        device,
        remote,
        LoopOptions {
            index: Some(index),
            ..LoopOptions::default()
        },
    )?;
    daemon.synced(&["a.txt"]).await?;

    // The round itself still finds the vault; only writing its record finds it gone.
    flaky.set_vault_gone(true);
    daemon.edit("b.txt", b"b")?;
    let ended = daemon.ended(secs(30)).await?;
    assert_eq!(ended.exit, VaultExit::Removed);
    assert_eq!(flaky.gone_records(), 1, "the record was not written again");
    assert!(
        lock_is_free(ended.state.path()),
        "the loop let go of the vault lock"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn the_daemon_lets_a_loop_whose_registration_is_gone_end_for_good() -> TestResult {
    let remote = memory();
    let device = Device::new("pc-a", Arc::clone(&remote))?;
    device.write("a.txt", b"a")?;
    let probe = Arc::new(StoreProbe::new(Arc::clone(&remote)));
    let state = tempfile::tempdir()?;
    let run = DaemonRun::start(
        state.path(),
        &device.index,
        &probe,
        LoopOptions {
            config: quiet_polls(),
            ..LoopOptions::default()
        },
    );
    eventually("the startup round", secs(10), async || {
        Ok(daemon_support::remote_files(remote.as_ref()).await?.len() == 1)
    })
    .await?;
    let watches = run.events.calls();

    device.index.remove_vault(VAULT)?;
    device.write("b.txt", b"b")?;
    run.events.changed("b.txt")?;
    eventually("the loop lets go of the vault lock", secs(30), async || {
        Ok(lock_is_free(state.path()))
    })
    .await?;
    for _ in 0..6 {
        tokio::time::sleep(secs(10)).await;
        assert!(lock_is_free(state.path()), "no loop holds the vault again");
    }
    assert_eq!(run.events.calls(), watches, "no new loop was started");
    let (result, _) = run.stop().await?;
    result?;
    Ok(())
}

// ---- disconnect_vault (interface §6 "볼트 해제" step 4, the CLI without a daemon) ----

/// A state folder with its database and the test vault registered on a folder of its own.
/// Bind `_dirs` when destructuring: `..` would drop the folders.
struct Offline {
    _dirs: (TempDir, TempDir),
    state: PathBuf,
    vault: PathBuf,
    index: Arc<SqliteStateIndex>,
}

fn offline() -> TestResult<Offline> {
    let state = tempfile::tempdir()?;
    let vault = tempfile::tempdir()?;
    let index = Arc::new(SqliteStateIndex::open(state.path().join("state.db"))?);
    index.register_vault(VAULT, utf8(vault.path())?, &remote_identity())?;
    Ok(Offline {
        state: state.path().to_path_buf(),
        vault: vault.path().to_path_buf(),
        index,
        _dirs: (state, vault),
    })
}

async fn disconnect(
    offline: &Offline,
    vault_id: &str,
    cancel: &CancellationToken,
) -> Result<(), RemoveVaultError> {
    let index: Arc<dyn StateIndex> = Arc::<SqliteStateIndex>::clone(&offline.index);
    let filter: Arc<dyn PathFilter> = Arc::new(DefaultPathFilter);
    disconnect_vault(
        index,
        filter,
        &offline.state,
        vault_id,
        Duration::from_millis(50),
        cancel,
    )
    .await
}

fn put(root: &Path, rel: &str) -> TestResult {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, rel.as_bytes())?;
    Ok(())
}

fn present(root: &Path, rel: &str) -> bool {
    std::fs::symlink_metadata(root.join(rel)).is_ok()
}

/// Makes `link` point at the folder `target`: a symbolic link on Unix, a junction on Windows
/// (no administrator rights needed).
fn link_folder(target: &Path, link: &Path) -> TestResult {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link)?;
    #[cfg(windows)]
    {
        let shell = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
        let status = std::process::Command::new(shell)
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()?;
        if !status.success() {
            return Err(format!("mklink /J failed: {status}").into());
        }
    }
    Ok(())
}

#[tokio::test]
async fn disconnecting_removes_engine_temporaries_by_name_and_keeps_the_rest() -> TestResult {
    let setup = offline()?;
    let outside = tempfile::tempdir()?;
    put(outside.path(), TEMP)?;
    let root = setup.vault.as_path();
    let removed = [TEMP, "sub/deeper/.meari-Zz99zz.tmp"];
    let kept = [
        "notes.txt",
        // Engine-like names that are not of the generated shape.
        ".meari-ab12C.tmp",
        ".meari-notes.tmp",
        // Folders the path filter excludes, by name and by marker file.
        "node_modules/.meari-ab12CD.tmp",
        "cache/CACHEDIR.TAG",
        "cache/.meari-ab12CD.tmp",
        // A folder with an engine temporary name is not entered.
        ".meari-dir001.tmp/.meari-ab12CD.tmp",
    ];
    for rel in removed.iter().chain(&kept) {
        put(root, rel)?;
    }
    link_folder(outside.path(), &root.join("linked"))?;

    disconnect(&setup, VAULT, &CancellationToken::new()).await?;

    assert_eq!(setup.index.get_vault(VAULT)?, None);
    for rel in removed {
        assert!(!present(root, rel), "{rel} was removed");
    }
    for rel in kept {
        assert!(present(root, rel), "{rel} was kept");
    }
    assert!(present(outside.path(), TEMP), "links are not followed");
    assert!(present(root, "linked"), "the link itself stays");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_linked_temporary_name_is_left_alone() -> TestResult {
    let setup = offline()?;
    let outside = tempfile::tempdir()?;
    put(outside.path(), "target.txt")?;
    std::os::unix::fs::symlink(
        outside.path().join("target.txt"),
        setup.vault.join(".meari-ln0001.tmp"),
    )?;

    disconnect(&setup, VAULT, &CancellationToken::new()).await?;
    assert!(present(&setup.vault, ".meari-ln0001.tmp"), "the link stays");
    assert!(present(outside.path(), "target.txt"), "its target stays");
    Ok(())
}

#[tokio::test]
async fn a_missing_folder_still_disconnects() -> TestResult {
    let setup = offline()?;
    let gone = setup.vault.join("gone");
    setup.index.remove_vault(VAULT)?;
    setup
        .index
        .register_vault(VAULT, utf8(&gone)?, &remote_identity())?;

    disconnect(&setup, VAULT, &CancellationToken::new()).await?;
    assert_eq!(setup.index.get_vault(VAULT)?, None);
    Ok(())
}

#[tokio::test]
async fn a_vault_folder_that_is_a_link_is_not_followed() -> TestResult {
    let setup = offline()?;
    let outside = tempfile::tempdir()?;
    put(outside.path(), TEMP)?;
    let link = setup.vault.join("linked-root");
    link_folder(outside.path(), &link)?;
    setup.index.remove_vault(VAULT)?;
    setup
        .index
        .register_vault(VAULT, utf8(&link)?, &remote_identity())?;

    disconnect(&setup, VAULT, &CancellationToken::new()).await?;
    assert_eq!(setup.index.get_vault(VAULT)?, None);
    assert!(
        present(outside.path(), TEMP),
        "the link's target was not entered"
    );
    Ok(())
}

#[tokio::test]
async fn an_unregistered_vault_is_not_found_and_leaves_no_lock_file() -> TestResult {
    let setup = offline()?;
    let result = disconnect(&setup, "ghost", &CancellationToken::new()).await;
    assert!(
        matches!(&result, Err(RemoveVaultError::NotFound(id)) if id == "ghost"),
        "{result:?}"
    );
    assert!(
        !setup.state.join("locks").join("ghost.lock").exists(),
        "no lock file for a vault that is not registered"
    );
    assert!(setup.index.get_vault(VAULT)?.is_some());
    Ok(())
}

#[tokio::test]
async fn a_held_vault_lock_is_lock_busy_and_keeps_everything() -> TestResult {
    let setup = offline()?;
    put(&setup.vault, TEMP)?;
    let _held = lock_vault(&setup.state, VAULT, Duration::ZERO)?;

    let result = disconnect(&setup, VAULT, &CancellationToken::new()).await;
    assert!(
        matches!(&result, Err(RemoveVaultError::LockBusy(id)) if id == VAULT),
        "{result:?}"
    );
    assert!(setup.index.get_vault(VAULT)?.is_some());
    assert!(
        present(&setup.vault, TEMP),
        "nothing is cleaned without the lock"
    );
    Ok(())
}

#[tokio::test]
async fn a_cancelled_token_is_shutting_down_and_keeps_the_registration() -> TestResult {
    let setup = offline()?;
    put(&setup.vault, TEMP)?;
    let cancel = CancellationToken::new();
    cancel.cancel();

    let result = disconnect(&setup, VAULT, &cancel).await;
    assert!(
        matches!(&result, Err(RemoveVaultError::ShuttingDown)),
        "{result:?}"
    );
    assert!(setup.index.get_vault(VAULT)?.is_some());
    Ok(())
}

// ---- GC approvals whose issue went with its vault (interface §6 "볼트 해제": GC) ----

fn trash_issue(device: &Device, vault_id: &str) -> TestResult<i64> {
    device
        .index
        .list_issues(false)?
        .into_iter()
        .find(|issue| issue.vault_id == vault_id && issue.kind == IssueKind::TrashThreshold)
        .map(|issue| issue.issue_id)
        .ok_or_else(|| format!("{vault_id} has no open trash issue").into())
}

async fn trash_len(bucket: &Bucket, vault_id: &str) -> TestResult<usize> {
    Ok(bucket
        .manifest(vault_id)
        .await?
        .map_or(0, |(_, manifest)| manifest.trash.len()))
}

#[tokio::test(start_paused = true)]
async fn a_gc_approval_whose_issue_went_with_its_vault_counts_as_done() -> TestResult {
    let bucket = Bucket::paused();
    for name in ["keep.txt", "t1.txt", "x.txt"] {
        bucket.put_blob(name.as_bytes()).await?;
    }
    bucket
        .put_manifest(
            VAULT,
            &manifest(
                vec![file("keep.txt", b"keep.txt")],
                vec![trashed("t1.txt", b"t1.txt", T0 - DAY_MS)],
                T0 - HOUR_MS,
            ),
        )
        .await?;
    bucket
        .put_manifest(
            OTHER,
            &manifest(
                vec![],
                vec![trashed("x.txt", b"x.txt", T0 - DAY_MS)],
                T0 - HOUR_MS,
            ),
        )
        .await?;
    // A run completed at T0, so scheduled runs stay out of the way.
    bucket
        .put_lease(&lease("idle", "pc-b", T0, Some((T0, "pc-b"))))
        .await?;
    let store: Arc<dyn ObjectStore> = Arc::<gc_support::HookStore>::clone(&bucket.store);
    let device = Device::new("pc-a", Arc::clone(&store))?;
    let second = tempfile::tempdir()?;
    device
        .index
        .register_vault(OTHER, utf8(second.path())?, &remote_identity())?;
    let over = RoundRecord::Completed {
        at_ms: T0,
        conflict_copies: Vec::new(),
        trash: Some(TrashCheck {
            over_limit: true,
            detail: "full".to_owned(),
        }),
        blocked: None,
    };
    device.index.record_round(VAULT, &over)?;
    device.index.record_round(OTHER, &over)?;

    let mut config = quiet_polls();
    config.trash_limits = TrashLimits {
        max_entries: 0,
        max_bytes: u64::MAX,
    };
    config.gc = Some(GcSchedule {
        first_delay: Duration::from_mins(30),
        ..GcSchedule::default()
    });
    let probe = Arc::new(StoreProbe::new(Arc::clone(&store)));
    let state = tempfile::tempdir()?;
    let run = DaemonRun::start(
        state.path(),
        &device.index,
        &probe,
        LoopOptions {
            config,
            ..LoopOptions::default()
        },
    );
    tokio::time::sleep(secs(1)).await;
    let ours = trash_issue(&device, VAULT)?;
    let theirs = trash_issue(&device, OTHER)?;

    // The vault is disconnected while its trash is being emptied, and its issue goes with it.
    let index = Arc::clone(&device.index);
    let removed = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&removed);
    bucket.store.on(
        Event::ConditionalPut(manifest_object_key(VAULT)),
        hook! { flag.store(index.remove_vault(VAULT).is_ok(), Ordering::SeqCst); },
    )?;
    device.index.request_approval(ours)?;
    eventually("our trash is emptied", secs(10), async || {
        Ok(trash_len(&bucket, VAULT).await? == 0)
    })
    .await?;
    assert!(
        removed.load(Ordering::SeqCst),
        "the vault went away mid-way"
    );
    assert!(
        device.index.get_issue(ours)?.is_none(),
        "its issue went with it"
    );

    // Finishing that approval was not a failure: the next approval waits no retry delay (1 min).
    device.index.request_approval(theirs)?;
    eventually(
        "the other trash is emptied at the next mailbox read",
        secs(40),
        async || Ok(trash_len(&bucket, OTHER).await? == 0),
    )
    .await?;
    let (result, _) = run.stop().await?;
    result?;
    Ok(())
}
