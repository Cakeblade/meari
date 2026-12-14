//! Contract tests for disconnecting a vault (docs/modules/daemon/interface.md §6 "볼트 해제",
//! "오류 분류"; docs/plans/M6.md "M6-a 설계" a-02a and a-02b): the vault loop's safety net, the
//! removal of leftover engine temporary files by name, `disconnect_vault`, GC approvals whose
//! issue went with its vault, and the supervisor's removal through `VaultRemovals`. Loop and
//! daemon tests run on paused time; `disconnect_vault` tests run on real time because taking a
//! lock sleeps for real.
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
use meari_core::index::{
    ConflictCopyRecord, IssueInbox as _, IssueKind, RemoteIdentity, RoundRecord, StateIndex,
    TrashCheck,
};
use meari_core::model::manifest_object_key;
use meari_core::storage::ObjectStore;
use meari_engine::daemon::gc_schedule::GcSchedule;
use meari_engine::daemon::outcome::TrashLimits;
use meari_engine::daemon::runtime::{
    RemoveVaultError, RuntimeConfig, VaultExit, VaultRemovals, disconnect_vault,
};
use meari_engine::lock::lock_vault;
use meari_index::sqlite::SqliteStateIndex;
use tempfile::TempDir;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use daemon_support::{
    DaemonRun, FlakyIndex, LoopOptions, StoreProbe, VaultLoop, eventually, memory, names,
    quiet_polls, remote_files, remote_files_in, secs,
};
use gc_support::{Bucket, DAY_MS, Event, HOUR_MS, T0, file, lease, manifest, trashed};
use round_support::{Device, TestResult, VAULT, blob_key, remote_identity, remote_manifest};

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

// ---- The supervisor's removal (interface §6 "볼트 해제", a-02b) ----

/// A daemon of "pc-a" over a store probe, after its startup round put `files` on the remote.
struct Running {
    device: Device,
    remote: Arc<dyn ObjectStore>,
    probe: Arc<StoreProbe>,
    run: DaemonRun,
    state: TempDir,
}

async fn daemon_with(files: &[&str], config: RuntimeConfig) -> TestResult<Running> {
    let remote = memory();
    let device = Device::new("pc-a", Arc::clone(&remote))?;
    for file in files {
        device.write(file, file.as_bytes())?;
    }
    let probe = Arc::new(StoreProbe::new(Arc::clone(&remote)));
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
    let expected = names(files);
    eventually("the startup round", secs(10), async || {
        Ok(remote_files(remote.as_ref()).await? == expected)
    })
    .await?;
    Ok(Running {
        device,
        remote,
        probe,
        run,
        state,
    })
}

impl Running {
    fn removals(&self) -> VaultRemovals {
        self.run.context.removals.clone()
    }

    fn registered(&self, vault_id: &str) -> TestResult<bool> {
        Ok(self.device.index.get_vault(vault_id)?.is_some())
    }

    /// Edits a file with the commit gate closed and waits until the round's commit waits there.
    async fn stuck_in_commit(&self) -> TestResult {
        self.probe.set_commit_gate(true);
        self.device.write("b.txt", b"b")?;
        self.run.events.changed("b.txt")?;
        tokio::time::timeout(secs(10), self.probe.commit_waiting())
            .await
            .map_err(|_| "no commit reached the gate")?;
        Ok(())
    }

    async fn stop(self) -> TestResult {
        let (result, _) = self.run.stop().await?;
        Ok(result?)
    }
}

fn has_temporary(root: &Path) -> TestResult<bool> {
    for entry in std::fs::read_dir(root)? {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        if name
            .strip_prefix(".meari-")
            .is_some_and(|rest| rest.strip_suffix(".tmp").is_some())
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[tokio::test(start_paused = true)]
async fn removing_an_idle_vault_stops_its_loop_and_deletes_its_registration() -> TestResult {
    let daemon = daemon_with(&["a.txt"], quiet_polls()).await?;
    daemon.device.index.record_round(
        VAULT,
        &RoundRecord::Completed {
            at_ms: T0,
            conflict_copies: vec![ConflictCopyRecord {
                copy_path: "a (pc-b).txt".to_owned(),
                detail: "conflict copy".to_owned(),
            }],
            trash: None,
            blocked: None,
        },
    )?;
    let (etag, _) = remote_manifest(daemon.remote.as_ref())
        .await?
        .ok_or("no remote manifest")?;
    let watches = daemon.run.events.calls();

    daemon.removals().remove(VAULT).await?;

    assert!(!daemon.registered(VAULT)?);
    assert!(
        daemon.device.index.list_issues(true)?.is_empty(),
        "its issues went with it"
    );
    for _ in 0..6 {
        assert!(lock_is_free(daemon.state.path()), "no loop holds the vault");
        tokio::time::sleep(secs(10)).await;
    }
    assert_eq!(
        daemon.run.events.calls(),
        watches,
        "no loop was started again"
    );
    assert_eq!(daemon.device.read("a.txt")?, b"a.txt", "local files stay");
    let (after, _) = remote_manifest(daemon.remote.as_ref())
        .await?
        .ok_or("no remote manifest")?;
    assert_eq!(after, etag, "the remote stays");
    daemon.stop().await
}

#[tokio::test(start_paused = true)]
async fn removing_during_a_stalled_download_leaves_no_temporary_file() -> TestResult {
    let remote = memory();
    let other = Device::new("pc-b", Arc::clone(&remote))?;
    let big = vec![7_u8; 64 * 1024];
    other.write("big.bin", &big)?;
    other.sync().await?;
    let (etag, _) = remote_manifest(remote.as_ref())
        .await?
        .ok_or("no remote manifest")?;

    let device = Device::new("pc-a", Arc::clone(&remote))?;
    let probe = Arc::new(StoreProbe::new(Arc::clone(&remote)));
    probe.stall_next_download(&blob_key(&big), 1024)?;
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
    tokio::time::timeout(secs(10), probe.download_stalled())
        .await
        .map_err(|_| "the download did not stall")?;
    assert!(
        has_temporary(device.root())?,
        "the download wrote part of the file"
    );

    let started = Instant::now();
    run.context.removals.remove(VAULT).await?;
    assert!(started.elapsed() < secs(30), "{:?}", started.elapsed());
    assert_eq!(device.index.get_vault(VAULT)?, None);
    assert!(!has_temporary(device.root())?, "no temporary file is left");
    assert!(!device.path("big.bin").exists(), "the file never arrived");
    let (after, _) = remote_manifest(remote.as_ref())
        .await?
        .ok_or("no remote manifest")?;
    assert_eq!(after, etag, "the remote stays");
    let (result, _) = run.stop().await?;
    result?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_loop_stuck_in_its_commit_fails_the_removal_and_comes_back() -> TestResult {
    let daemon = daemon_with(&["a.txt"], quiet_polls()).await?;
    daemon.stuck_in_commit().await?;
    let watches = daemon.run.events.calls();

    let started = Instant::now();
    let result = daemon.removals().remove(VAULT).await;
    assert!(
        matches!(&result, Err(RemoveVaultError::LoopDidNotStop(id)) if id == VAULT),
        "{result:?}"
    );
    let waited = started.elapsed();
    assert!(
        waited >= secs(30) && waited < secs(35),
        "the removal waits 30 s: {waited:?}"
    );
    assert!(daemon.registered(VAULT)?, "the registration stays");

    // The commit is never cancelled; once it goes through, the cancelled loop ends and comes back.
    daemon.probe.set_commit_gate(false);
    eventually("the commit goes through", secs(10), async || {
        Ok(remote_files(daemon.remote.as_ref()).await? == names(&["a.txt", "b.txt"]))
    })
    .await?;
    eventually("a new loop is started", secs(30), async || {
        Ok(daemon.run.events.calls() > watches)
    })
    .await?;

    daemon.removals().remove(VAULT).await?;
    assert!(!daemon.registered(VAULT)?);
    daemon.stop().await
}

#[tokio::test(start_paused = true)]
async fn asking_again_after_a_timeout_waits_for_the_same_loop() -> TestResult {
    let daemon = daemon_with(&["a.txt"], quiet_polls()).await?;
    daemon.stuck_in_commit().await?;
    let result = daemon.removals().remove(VAULT).await;
    assert!(
        matches!(&result, Err(RemoveVaultError::LoopDidNotStop(..))),
        "{result:?}"
    );

    // The loop is still stuck; a second request waits for it instead of failing at once.
    let removals = daemon.removals();
    let again = tokio::spawn(async move { removals.remove(VAULT).await });
    tokio::time::sleep(secs(5)).await;
    assert!(!again.is_finished(), "the second request is waiting");
    daemon.probe.set_commit_gate(false);
    tokio::time::timeout(secs(40), again)
        .await
        .map_err(|_| "the second request did not finish")???;
    assert!(!daemon.registered(VAULT)?);
    daemon.stop().await
}

#[tokio::test(start_paused = true)]
async fn a_vault_on_another_remote_is_removed_at_once_and_forgotten() -> TestResult {
    let daemon = daemon_with(&["a.txt"], quiet_polls()).await?;
    let elsewhere = tempfile::tempdir()?;
    let other_remote = RemoteIdentity::new("https://other.r2.example.com", "other-bucket");
    let last_error = || -> TestResult<Option<String>> {
        Ok(daemon
            .device
            .index
            .get_vault(OTHER)?
            .and_then(|vault| vault.last_error))
    };
    daemon
        .device
        .index
        .register_vault(OTHER, utf8(elsewhere.path())?, &other_remote)?;
    eventually("the mismatch is recorded", secs(10), async || {
        Ok(last_error()?.is_some())
    })
    .await?;

    let started = Instant::now();
    daemon.removals().remove(OTHER).await?;
    assert!(started.elapsed() < secs(1), "no loop to wait for");
    assert!(!daemon.registered(OTHER)?);

    // Registered on the other remote again, it is recorded again: the supervisor forgot it.
    daemon
        .device
        .index
        .register_vault(OTHER, utf8(elsewhere.path())?, &other_remote)?;
    eventually("the mismatch is recorded again", secs(10), async || {
        Ok(last_error()?.is_some())
    })
    .await?;
    daemon.stop().await
}

#[tokio::test(start_paused = true)]
async fn a_vault_registered_a_moment_ago_is_removed_before_its_loop_starts() -> TestResult {
    let mut config = quiet_polls();
    // The supervisor reads the vault list at start and then only every hour.
    config.mailbox_interval = secs(3600);
    let daemon = daemon_with(&["a.txt"], config).await?;
    let second = tempfile::tempdir()?;
    std::fs::write(second.path().join("n.txt"), b"n")?;
    let watches = daemon.run.events.calls();
    daemon
        .device
        .index
        .register_vault(OTHER, utf8(second.path())?, &remote_identity())?;

    let started = Instant::now();
    daemon.removals().remove(OTHER).await?;
    assert!(started.elapsed() < secs(1), "no loop to wait for");
    assert!(!daemon.registered(OTHER)?);
    assert_eq!(
        daemon.run.events.calls(),
        watches,
        "no loop was started for it"
    );
    assert!(
        remote_files_in(daemon.remote.as_ref(), OTHER)
            .await?
            .is_empty(),
        "nothing was uploaded"
    );
    assert!(daemon.registered(VAULT)?, "the other vault stays");
    daemon.stop().await
}

#[tokio::test(start_paused = true)]
async fn removing_an_unregistered_vault_is_not_found() -> TestResult {
    let daemon = daemon_with(&["a.txt"], quiet_polls()).await?;
    let result = daemon.removals().remove("ghost").await;
    assert!(
        matches!(&result, Err(RemoveVaultError::NotFound(id)) if id == "ghost"),
        "{result:?}"
    );
    assert!(daemon.registered(VAULT)?);
    daemon.stop().await
}

#[tokio::test(start_paused = true)]
async fn a_second_removal_of_the_same_vault_is_in_progress() -> TestResult {
    let daemon = daemon_with(&["a.txt"], quiet_polls()).await?;
    daemon.stuck_in_commit().await?;
    let removals = daemon.removals();
    let first = tokio::spawn(async move { removals.remove(VAULT).await });
    tokio::time::sleep(secs(1)).await;

    let second = daemon.removals().remove(VAULT).await;
    assert!(
        matches!(&second, Err(RemoveVaultError::InProgress(id)) if id == VAULT),
        "{second:?}"
    );
    daemon.probe.set_commit_gate(false);
    tokio::time::timeout(secs(40), first)
        .await
        .map_err(|_| "the first request did not finish")???;
    assert!(!daemon.registered(VAULT)?);
    daemon.stop().await
}

#[tokio::test(start_paused = true)]
async fn a_vault_lock_held_elsewhere_fails_the_removal_and_the_loop_comes_back() -> TestResult {
    let mut config = quiet_polls();
    // Taking a lock sleeps for real while it waits; paused time must not race it.
    config.lock_wait = Duration::ZERO;
    let daemon = daemon_with(&["a.txt"], config).await?;
    let held = lock_vault(daemon.state.path(), VAULT, Duration::ZERO)?;
    let watches = daemon.run.events.calls();

    let result = daemon.removals().remove(VAULT).await;
    assert!(
        matches!(&result, Err(RemoveVaultError::LockBusy(id)) if id == VAULT),
        "{result:?}"
    );
    assert!(daemon.registered(VAULT)?, "the registration stays");

    drop(held);
    eventually("the loop is started again", secs(30), async || {
        Ok(daemon.run.events.calls() > watches)
    })
    .await?;
    daemon.stop().await
}

#[tokio::test(start_paused = true)]
async fn a_removal_with_no_supervisor_is_shutting_down() -> TestResult {
    let result = tokio::time::timeout(secs(1), VaultRemovals::new().remove(VAULT))
        .await
        .map_err(|_| "the request waited for an answer")?;
    assert!(
        matches!(&result, Err(RemoveVaultError::ShuttingDown)),
        "{result:?}"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_removal_after_the_daemon_stopped_is_shutting_down() -> TestResult {
    let daemon = daemon_with(&["a.txt"], quiet_polls()).await?;
    let removals = daemon.removals();
    let (result, _) = daemon.run.stop().await?;
    result?;

    let result = tokio::time::timeout(secs(1), removals.remove(VAULT))
        .await
        .map_err(|_| "the request waited for an answer")?;
    assert!(
        matches!(&result, Err(RemoveVaultError::ShuttingDown)),
        "{result:?}"
    );
    assert!(daemon.device.index.get_vault(VAULT)?.is_some());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_answers_a_waiting_removal_at_once() -> TestResult {
    let daemon = daemon_with(&["a.txt"], quiet_polls()).await?;
    daemon.stuck_in_commit().await?;
    let removals = daemon.removals();
    let waiting = tokio::spawn(async move { removals.remove(VAULT).await });
    tokio::time::sleep(secs(1)).await;

    daemon.run.begin_shutdown();
    let result = tokio::time::timeout(secs(1), waiting)
        .await
        .map_err(|_| "shutdown did not answer the request")??;
    assert!(
        matches!(&result, Err(RemoveVaultError::ShuttingDown)),
        "{result:?}"
    );
    assert!(daemon.registered(VAULT)?, "the registration stays");
    daemon.probe.set_commit_gate(false);
    daemon.stop().await
}
