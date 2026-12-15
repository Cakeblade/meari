//! Contract tests for the M3 round controls (docs/modules/daemon/interface.md §5,
//! docs/engineering-rules.md §5.4, docs/plans/M3.md M3-b): parallel transfers within their
//! permits, conflict copies in the report, the cancellation boundaries, and deferred keys.

#[expect(
    dead_code,
    reason = "The shared round support also serves the M2 scenarios (content ETags, approvals)"
)]
mod round_support;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use meari_core::index::StateIndex as _;
use meari_core::model::EntryKey;
use meari_core::storage::{ObjectStore, StorageError};
use meari_engine::round::SkipReason;
use meari_engine::sync::{EngineError, RoundControl, SyncOutcome, SyncReport, TransferLimits};
use meari_storage::memory::InMemoryObjectStore;
use round_support::{
    CountingStore, Device, Fault, FaultStore, TestResult, VAULT, blake, blob_key, remote_manifest,
};
use tokio_util::sync::CancellationToken;

const MIB: usize = 1024 * 1024;

fn memory() -> Arc<dyn ObjectStore> {
    Arc::new(InMemoryObjectStore::new())
}

fn limits(all: usize, large: usize) -> RoundControl {
    RoundControl {
        transfers: TransferLimits::new(all, large),
        ..RoundControl::default()
    }
}

fn cancelling(token: &CancellationToken) -> Box<dyn FnOnce() + Send> {
    let token = token.clone();
    Box::new(move || token.cancel())
}

/// Vault-relative paths of the skipped keys with `reason`, in key order.
fn skipped_with(report: &SyncReport, reason: &SkipReason) -> Vec<String> {
    report
        .skipped
        .iter()
        .filter(|entry| &entry.reason == reason)
        .map(|entry| entry.key.to_rel_path())
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Parallel transfers (M3-b-01)

#[tokio::test]
async fn transfers_run_in_parallel_within_their_permits() -> TestResult {
    let counting = Arc::new(CountingStore::new(memory(), Duration::from_millis(30)));
    let store = Arc::clone(&counting) as Arc<dyn ObjectStore>;
    let a = Device::new("win-desktop", Arc::clone(&store))?;
    let b = Device::new("linux-laptop", Arc::clone(&store))?;
    for index in 0..12 {
        a.write(
            &format!("small/{index:02}.txt"),
            format!("small file {index}").as_bytes(),
        )?;
    }
    for index in 0..3_u8 {
        a.write(&format!("large/{index}.bin"), &vec![index; 8 * MIB + 1])?;
    }

    let uploaded = a.sync_controlled(&limits(3, 1)).await?;
    assert_eq!(uploaded.uploaded, 17, "15 files and 2 folders");
    let uploads = counting.counts()?;
    assert!(
        (2..=3).contains(&uploads.max_puts),
        "uploads overlap within 3 permits: {uploads:?}"
    );
    assert_eq!(uploads.max_large_puts, 1, "{uploads:?}");

    counting.reset()?;
    let downloaded = b.sync_controlled(&limits(4, 2)).await?;
    assert_eq!(downloaded.downloaded, 17);
    let downloads = counting.counts()?;
    assert!(
        (2..=4).contains(&downloads.max_gets),
        "downloads overlap within 4 permits: {downloads:?}"
    );
    assert!((1..=2).contains(&downloads.max_large_gets), "{downloads:?}");
    assert_eq!(b.tree()?, a.tree()?);
    Ok(())
}

#[tokio::test]
async fn sync_once_transfers_one_file_at_a_time() -> TestResult {
    let counting = Arc::new(CountingStore::new(memory(), Duration::from_millis(10)));
    let store = Arc::clone(&counting) as Arc<dyn ObjectStore>;
    let a = Device::new("win-desktop", Arc::clone(&store))?;
    let b = Device::new("linux-laptop", Arc::clone(&store))?;
    for index in 0..6 {
        a.write(&format!("{index}.txt"), format!("file {index}").as_bytes())?;
    }
    a.sync_serial().await?;
    assert_eq!(counting.counts()?.max_puts, 1);
    b.sync_serial().await?;
    assert_eq!(counting.counts()?.max_gets, 1);
    assert_eq!(b.tree()?, a.tree()?);
    Ok(())
}

#[tokio::test]
async fn identical_contents_are_uploaded_once() -> TestResult {
    let counting = Arc::new(CountingStore::new(memory(), Duration::from_millis(20)));
    let a = Device::new("win-desktop", Arc::clone(&counting) as Arc<dyn ObjectStore>)?;
    for index in 0..6 {
        a.write(&format!("copy-{index}.txt"), b"same bytes")?;
    }
    let report = a.sync().await?;
    assert_eq!(report.uploaded, 6);
    assert_eq!(
        counting.counts()?.puts_by_key.get(&blob_key(b"same bytes")),
        Some(&1)
    );
    Ok(())
}

#[tokio::test]
async fn a_failed_upload_stops_the_round_before_the_commit() -> TestResult {
    let faults = Arc::new(FaultStore::new(memory()));
    let a = Device::new("win-desktop", Arc::clone(&faults) as Arc<dyn ObjectStore>)?;
    for index in 0..8 {
        a.write(&format!("f{index}.txt"), format!("file {index}").as_bytes())?;
    }
    faults.set(Fault::FailBlobPut {
        key: blob_key(b"file 3"),
        error: StorageError::Other("boom".to_owned()),
    })?;

    let result = a.sync().await;
    assert!(
        matches!(&result, Err(EngineError::Storage(StorageError::Other(message))) if message == "boom"),
        "{result:?}"
    );
    assert!(
        remote_manifest(faults.as_ref()).await?.is_none(),
        "no commit"
    );
    assert!(a.index.list_entries(VAULT)?.is_empty(), "index unchanged");

    let retry = a.sync().await?;
    assert_eq!(retry.uploaded, 8);
    Ok(())
}

#[tokio::test]
async fn conflict_copies_are_listed_in_the_report() -> TestResult {
    let store = memory();
    let a = Device::new("win-desktop", Arc::clone(&store))?;
    let b = Device::new("linux-laptop", Arc::clone(&store))?;
    a.write("notes.txt", b"v1")?;
    assert_eq!(a.sync().await?.conflict_copies, Vec::<EntryKey>::new());
    b.sync().await?;

    a.write("notes.txt", b"from A")?;
    b.write("notes.txt", b"from B")?;
    a.sync().await?;
    let report = b.sync().await?;
    assert_eq!(report.conflicts, 1);
    assert_eq!(
        report.conflict_copies,
        [EntryKey::new("", "notes (linux-laptop).txt")]
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Cancellation boundaries and deferred keys (M3-b-02)

#[tokio::test]
async fn a_round_cancelled_before_it_starts_changes_nothing() -> TestResult {
    let store = memory();
    let a = Device::new("win-desktop", Arc::clone(&store))?;
    a.write("a.txt", b"one")?;
    let control = RoundControl::default();
    control.cancel.cancel();

    let result = a.sync_controlled(&control).await;
    assert!(matches!(result, Err(EngineError::Cancelled)), "{result:?}");
    assert!(remote_manifest(store.as_ref()).await?.is_none());
    assert_eq!(a.index.list_entries(VAULT)?.len(), 0, "index unchanged");
    assert_eq!(a.last_etag()?, None);
    Ok(())
}

#[tokio::test]
async fn cancelling_during_uploads_leaves_the_remote_untouched() -> TestResult {
    let faults = Arc::new(FaultStore::new(memory()));
    let a = Device::new("win-desktop", Arc::clone(&faults) as Arc<dyn ObjectStore>)?;
    a.write("keep.txt", b"keep")?;
    a.sync().await?;
    let (etag_before, _) = remote_manifest(faults.as_ref()).await?.ok_or("manifest")?;
    let entries_before = a.index.list_entries(VAULT)?;

    for index in 0..6 {
        a.write(
            &format!("new-{index}.txt"),
            format!("new {index}").as_bytes(),
        )?;
    }
    let control = limits(8, 2);
    faults.set(Fault::BeforeBlobPut {
        key: None,
        hook: cancelling(&control.cancel),
    })?;
    let result = a.sync_controlled(&control).await;
    assert!(matches!(result, Err(EngineError::Cancelled)), "{result:?}");
    let (etag_after, _) = remote_manifest(faults.as_ref()).await?.ok_or("manifest")?;
    assert_eq!(etag_after, etag_before, "no commit after cancellation");
    assert_eq!(a.index.list_entries(VAULT)?, entries_before);

    let report = a.sync().await?;
    assert_eq!(report.uploaded, 6, "the next round uploads everything");
    Ok(())
}

#[tokio::test]
async fn cancelling_during_the_commit_still_finishes_the_round() -> TestResult {
    let faults = Arc::new(FaultStore::new(memory()));
    let a = Device::new("win-desktop", Arc::clone(&faults) as Arc<dyn ObjectStore>)?;
    a.write("a.txt", b"one")?;
    let control = limits(8, 2);
    faults.set(Fault::BeforeCommit(cancelling(&control.cancel)))?;

    let report = a.sync_controlled(&control).await?;
    assert_eq!(report.outcome, SyncOutcome::Completed);
    assert_eq!(report.uploaded, 1);
    let (etag, manifest) = remote_manifest(faults.as_ref()).await?.ok_or("manifest")?;
    assert_eq!(manifest.entries.len(), 1);
    assert_eq!(
        a.last_etag()?,
        Some(etag.0),
        "the committed round is recorded"
    );
    assert_eq!(a.index.list_entries(VAULT)?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn cancelling_during_downloads_keeps_finished_files_and_retries_the_rest() -> TestResult {
    let inner = memory();
    let faults = Arc::new(FaultStore::new(Arc::clone(&inner)));
    let a = Device::new("win-desktop", Arc::clone(&inner))?;
    let b = Device::new("linux-laptop", Arc::clone(&faults) as Arc<dyn ObjectStore>)?;
    for index in 0..10 {
        a.write(
            &format!("f{index:02}.txt"),
            format!("file {index}").as_bytes(),
        )?;
    }
    a.sync().await?;

    let control = limits(2, 1);
    faults.set(Fault::BeforeBlobGet {
        key: None,
        hook: cancelling(&control.cancel),
    })?;
    let report = b.sync_controlled(&control).await?;
    let cancelled = skipped_with(&report, &SkipReason::Cancelled);
    assert!(
        (0..=2).contains(&report.downloaded),
        "finished downloads stay, the rest are cancelled, none start: {report:?}"
    );
    assert_eq!(report.downloaded + cancelled.len(), 10, "{report:?}");
    assert_eq!(b.last_etag()?, None, "cancelled downloads keep last_etag");

    let next = b.sync().await?;
    assert_eq!(next.downloaded, cancelled.len());
    assert_eq!(b.tree()?, a.tree()?);
    assert!(b.last_etag()?.is_some());
    Ok(())
}

#[tokio::test]
async fn a_conflict_copy_whose_download_was_cancelled_recovers_next_round() -> TestResult {
    let inner = memory();
    let faults = Arc::new(FaultStore::new(Arc::clone(&inner)));
    let a = Device::new("win-desktop", Arc::clone(&inner))?;
    let b = Device::new("linux-laptop", Arc::clone(&faults) as Arc<dyn ObjectStore>)?;
    a.write("notes.txt", b"v1")?;
    a.sync().await?;
    b.sync().await?;
    a.write("notes.txt", b"from A")?;
    a.sync().await?;
    b.write("notes.txt", b"from B")?;

    // Cancelled while committing: the commit, the rename, and the index still finish; the
    // remote version is not downloaded.
    let control = limits(8, 2);
    faults.set(Fault::BeforeCommit(cancelling(&control.cancel)))?;
    let report = b.sync_controlled(&control).await?;
    assert_eq!(
        report.conflict_copies,
        [EntryKey::new("", "notes (linux-laptop).txt")]
    );
    assert_eq!(skipped_with(&report, &SkipReason::Cancelled), ["notes.txt"]);
    assert_eq!(b.read("notes (linux-laptop).txt")?, b"from B");
    assert!(!b.path("notes.txt").exists());

    // The next round restores the remote version (R9) without another copy.
    b.sync().await?;
    assert_eq!(b.read("notes.txt")?, b"from A");
    assert_eq!(b.read("notes (linux-laptop).txt")?, b"from B");
    let (_, manifest) = remote_manifest(inner.as_ref()).await?.ok_or("manifest")?;
    assert_eq!(manifest.entries.len(), 2, "no extra copies");
    a.sync().await?;
    assert_eq!(a.tree()?, b.tree()?);
    Ok(())
}

#[tokio::test]
async fn deferred_keys_are_left_alone_on_every_side() -> TestResult {
    let store = memory();
    let a = Device::new("win-desktop", Arc::clone(&store))?;
    a.write("edited.txt", b"v1")?;
    a.write("removed.txt", b"keep me")?;
    a.write("plain.txt", b"plain")?;
    a.sync().await?;
    let etag_before = a.last_etag()?;

    a.write("edited.txt", b"v2, still being written")?;
    a.remove("removed.txt")?;
    a.write("new.txt", b"new")?;
    let control = RoundControl {
        deferred: BTreeSet::from([
            EntryKey::new("", "edited.txt"),
            EntryKey::new("", "removed.txt"),
        ]),
        ..limits(8, 2)
    };
    let report = a.sync_controlled(&control).await?;
    assert_eq!(report.uploaded, 1, "only new.txt");
    assert_eq!(
        report.remote_trashed, 0,
        "a deferred deletion is not propagated"
    );
    assert_eq!(
        skipped_with(&report, &SkipReason::Deferred),
        ["edited.txt", "removed.txt"]
    );
    let (_, manifest) = remote_manifest(store.as_ref()).await?.ok_or("manifest")?;
    let remote = |name: &str| manifest.entries.iter().find(|entry| entry.name == name);
    assert_eq!(
        remote("edited.txt").and_then(|entry| entry.blob_hash.clone()),
        Some(blake(b"v1"))
    );
    assert!(remote("removed.txt").is_some());
    assert_eq!(
        a.last_etag()?,
        etag_before,
        "a deferred key keeps last_etag"
    );
    let row = a
        .index
        .get_entry(VAULT, "", "edited.txt")?
        .ok_or("Base row")?;
    assert_eq!(row.base_hash, Some(blake(b"v1")));

    // Without the deferral the next round catches up.
    let next = a.sync().await?;
    assert_eq!((next.uploaded, next.remote_trashed), (1, 1));
    Ok(())
}

// Paused time: the 50 ms below pass only once nothing else can run, that is, when the round
// waits for the permit (blocking work such as scanning holds the clock still).
#[tokio::test(start_paused = true)]
async fn a_download_waiting_for_a_shared_permit_stops_on_cancel() -> TestResult {
    let store = memory();
    let a = Device::new("win-desktop", Arc::clone(&store))?;
    let b = Device::new("linux-laptop", Arc::clone(&store))?;
    for index in 0..3 {
        a.write(&format!("f{index}.txt"), format!("file {index}").as_bytes())?;
    }
    a.sync().await?;

    // Another vault's round holds the only permit when shutdown cancels this round.
    let control = limits(1, 1);
    let held = Arc::clone(&control.transfers.all).acquire_owned().await?;
    let token = control.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        token.cancel();
    });
    let report =
        tokio::time::timeout(Duration::from_secs(10), b.sync_controlled(&control)).await??;
    drop(held);
    assert_eq!(report.downloaded, 0);
    assert_eq!(
        skipped_with(&report, &SkipReason::Cancelled),
        ["f0.txt", "f1.txt", "f2.txt"]
    );
    Ok(())
}

#[tokio::test]
async fn a_deferred_folder_keeps_everything_under_it() -> TestResult {
    let store = memory();
    let a = Device::new("win-desktop", Arc::clone(&store))?;
    a.write("drafts/old.txt", b"old")?;
    a.write("drafts/keep.txt", b"keep")?;
    a.write("plain.txt", b"plain")?;
    a.sync().await?;

    a.remove("drafts/old.txt")?;
    a.write("drafts/keep.txt", b"changed")?;
    a.write("drafts/new.txt", b"new")?;
    let control = RoundControl {
        deferred: BTreeSet::from([EntryKey::new("", "drafts")]),
        ..limits(8, 2)
    };
    let report = a.sync_controlled(&control).await?;
    assert_eq!((report.uploaded, report.remote_trashed), (0, 0));
    assert_eq!(
        skipped_with(&report, &SkipReason::Deferred),
        [
            "drafts",
            "drafts/keep.txt",
            "drafts/new.txt",
            "drafts/old.txt"
        ]
    );

    let next = a.sync().await?;
    assert_eq!((next.uploaded, next.remote_trashed), (2, 1));
    Ok(())
}

#[tokio::test]
async fn a_conflict_copy_avoids_a_deferred_sibling_immediately() -> TestResult {
    let store = memory();
    let a = Device::new("win-desktop", Arc::clone(&store))?;
    let b = Device::new("linux-laptop", Arc::clone(&store))?;
    a.write("notes.txt", b"v1")?;
    a.sync().await?;
    b.sync().await?;
    a.write("notes.txt", b"from A")?;
    a.sync().await?;
    b.write("notes.txt", b"from B")?;
    // A file with the default conflict copy name is still being written, so it is deferred;
    // the round passes deferred keys in `excluded_keys` (R5, M7), so the planner reserves that
    // name immediately and chooses the next numbered copy name without waiting a round.
    b.write(
        "notes (linux-laptop).txt",
        b"unrelated, still being written",
    )?;
    let control = RoundControl {
        deferred: BTreeSet::from([EntryKey::new("", "notes (linux-laptop).txt")]),
        ..limits(8, 2)
    };
    let report = b.sync_controlled(&control).await?;
    assert_eq!(report.conflicts, 1, "conflict resolves immediately");
    assert_eq!(
        report.conflict_copies,
        vec![EntryKey::new("", "notes (linux-laptop 2).txt")]
    );
    assert_eq!(
        skipped_with(&report, &SkipReason::Deferred),
        ["notes (linux-laptop).txt"]
    );
    assert_eq!(b.read("notes (linux-laptop 2).txt")?, b"from B");
    assert_eq!(b.read("notes.txt")?, b"from A");
    assert_eq!(
        b.read("notes (linux-laptop).txt")?,
        b"unrelated, still being written"
    );

    // Without the deferral the previously deferred file syncs normally.
    let next = b.sync().await?;
    assert_eq!(next.conflicts, 0);
    assert_eq!(next.uploaded, 1);
    assert_eq!(b.read("notes (linux-laptop 2).txt")?, b"from B");
    assert_eq!(b.read("notes.txt")?, b"from A");
    assert_eq!(
        b.read("notes (linux-laptop).txt")?,
        b"unrelated, still being written"
    );
    Ok(())
}
