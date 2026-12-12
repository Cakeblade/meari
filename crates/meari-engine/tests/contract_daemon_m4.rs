//! Contract tests for the M4 daemon runtime additions (docs/modules/daemon/interface.md §6
//! "런타임 API" `PollRequests`, `run_daemon_with_lock`; "`run_vault`" 폴링 요청): a vault loop
//! that is asked to poll takes a remote change at once, a request during a round is answered
//! right after it, and a daemon can run under a lock its caller holds. Paused time, a fake
//! watcher, and in-memory stores, as in the M3 runtime tests.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(
    dead_code,
    reason = "each test binary uses part of the shared round setup"
)]
mod round_support;

#[expect(dead_code, reason = "the vault loop tests share this setup")]
mod daemon_support;

use std::sync::Arc;
use std::time::Duration;

use meari_core::index::{IssueInbox as _, StateIndex as _};
use meari_core::model::{ManifestEntry, manifest_object_key};
use meari_core::storage::{ObjectStore, WriteCondition};
use meari_engine::daemon::outcome::round_record;
use meari_engine::daemon::runtime::{DaemonError, run_daemon, run_daemon_with_lock};
use meari_engine::lock::{daemon_running, lock_daemon};
use meari_engine::sync::SyncOptions;
use tokio_util::sync::CancellationToken;

use daemon_support::{
    FILES, LoopOptions, StoreProbe, VaultLoop, daemon_context, delete_limit, eventually, memory,
    names, quiet_polls, remote_files_in, secs,
};
use round_support::{Device, TestResult, VAULT, encode, options, put_blob, remote_manifest};

/// Device "pc-a" with `a.txt`, its loop running with polls an hour apart, after the startup
/// round.
async fn quiet_loop() -> TestResult<VaultLoop> {
    let remote = memory();
    let device = Device::new("pc-a", Arc::clone(&remote))?;
    device.write("a.txt", b"a")?;
    let options = LoopOptions {
        config: quiet_polls(),
        ..LoopOptions::default()
    };
    let vault_loop = VaultLoop::start(device, remote, options)?;
    vault_loop.synced(&["a.txt"]).await?;
    Ok(vault_loop)
}

/// Commits `name` to the remote manifest the way another device's restore would: one
/// conditional write, no round on this device.
async fn commit_elsewhere(store: &dyn ObjectStore, name: &str, bytes: &[u8]) -> TestResult {
    let (etag, mut manifest) = remote_manifest(store)
        .await?
        .ok_or("the startup round left no manifest")?;
    let hash = put_blob(store, bytes).await?;
    manifest.entries.push(ManifestEntry {
        parent_dir: String::new(),
        name: name.to_owned(),
        is_dir: false,
        blob_hash: Some(hash),
        size: u64::try_from(bytes.len())?,
        mtime_ns: 1,
    });
    manifest.sort_entries();
    manifest.updated_at_ms += 1;
    "pc-b".clone_into(&mut manifest.writer_device);
    let raw = encode(&manifest)?;
    let len = u64::try_from(raw.len())?;
    store
        .put_stream(
            &manifest_object_key(VAULT),
            Box::pin(std::io::Cursor::new(raw)),
            len,
            WriteCondition::IfMatch(etag),
        )
        .await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_poll_request_makes_a_waiting_loop_take_a_remote_change_at_once() -> TestResult {
    let vault_loop = quiet_loop().await?;
    commit_elsewhere(vault_loop.remote.as_ref(), "b.txt", b"b").await?;
    let heads = vault_loop.probe.manifest_heads();

    vault_loop.poll_requests.request("another-vault");
    tokio::time::sleep(secs(30)).await;
    assert_eq!(
        vault_loop.probe.manifest_heads(),
        heads,
        "another vault's request is not this loop's"
    );
    assert!(!vault_loop.device.path("b.txt").exists());

    vault_loop.poll_requests.request(VAULT);
    eventually("the requested poll brings b.txt", secs(5), async || {
        Ok(vault_loop.device.path("b.txt").exists())
    })
    .await?;
    assert_eq!(vault_loop.probe.manifest_heads(), heads + 1, "one poll");
    assert_eq!(vault_loop.device.read("b.txt")?, b"b");
    vault_loop.stop().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_poll_request_during_a_round_is_answered_right_after_it() -> TestResult {
    let vault_loop = quiet_loop().await?;
    let probe = Arc::clone(&vault_loop.probe);
    let heads = probe.manifest_heads();
    let gets = probe.manifest_gets();

    // The round stops at its manifest read; the request comes meanwhile.
    probe.set_read_gate(true);
    vault_loop.edit("c.txt", b"c")?;
    eventually(
        "the round reaches its manifest read",
        secs(10),
        async || Ok(probe.manifest_gets() > gets),
    )
    .await?;
    vault_loop.poll_requests.request(VAULT);
    tokio::time::sleep(secs(1)).await;
    assert_eq!(
        probe.manifest_heads(),
        heads,
        "no poll while the round runs"
    );

    probe.set_read_gate(false);
    eventually("the round uploads c.txt", secs(10), async || {
        Ok(vault_loop.remote_files().await? == names(&["a.txt", "c.txt"]))
    })
    .await?;
    eventually("a poll follows the round", secs(5), async || {
        Ok(probe.manifest_heads() > heads)
    })
    .await?;
    vault_loop.stop().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_daemon_under_its_callers_lock_keeps_later_approvals_and_the_lock() -> TestResult {
    let remote = memory();
    let device = Device::new("pc-a", Arc::clone(&remote))?;
    for file in FILES {
        device.write(file, file.as_bytes())?;
    }
    device.sync().await?;
    for file in FILES.iter().take(4) {
        device.remove(file)?;
    }
    let limited = SyncOptions {
        safety_limits: delete_limit(),
        ..options("pc-a")
    };
    let judged = device.sync_with(&limited).await;
    let record = round_record(&judged, 1, None).ok_or("the judgment records nothing")?;
    device.index.record_round(VAULT, &record)?;
    let hold = device.index.list_issues(false)?.pop().ok_or("hold issue")?;
    // The caller cleared older requests before serving HTTP; this one came through the API.
    device.index.request_approval(hold.issue_id)?;

    let state = tempfile::tempdir()?;
    let lock = lock_daemon(state.path(), Duration::ZERO)?;
    let probe = Arc::new(StoreProbe::new(Arc::clone(&remote)));
    let strict = LoopOptions {
        limits: delete_limit(),
        ..LoopOptions::default()
    };
    let context = daemon_context(&device.index, &probe, state.path(), strict);
    let shutdown = CancellationToken::new();
    let task = tokio::spawn({
        let context = Arc::clone(&context);
        let shutdown = shutdown.clone();
        async move {
            let result = run_daemon_with_lock(context, &lock, shutdown).await;
            (result, lock)
        }
    });

    eventually("the approved round runs", secs(15), async || {
        Ok(remote_files_in(remote.as_ref(), VAULT).await? == names(&["f5.txt"]))
    })
    .await?;
    let twin = run_daemon(Arc::clone(&context), shutdown.child_token()).await;
    assert!(
        matches!(twin, Err(DaemonError::AlreadyRunning)),
        "the caller's lock is the daemon lock: {twin:?}"
    );

    shutdown.cancel();
    let (result, lock) = tokio::time::timeout(secs(120), task).await??;
    result?;
    assert!(
        daemon_running(state.path())?,
        "the caller still holds the lock after the daemon returns"
    );
    drop(lock);
    assert!(!daemon_running(state.path())?);
    Ok(())
}
