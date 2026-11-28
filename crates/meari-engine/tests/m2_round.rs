//! Contract tests for the sync round on real folders
//! (docs/modules/daemon/interface.md §5, docs/plans/M2.md M2-d, K1–K10, U5, U6).
//! Since M3-b every scenario runs with parallel transfers (`Device::sync` uses 8 and 2 permits).

#[expect(
    dead_code,
    reason = "The shared round support also serves the M3 controls tests (transfer counting)"
)]
mod round_support;

use std::sync::Arc;

use meari_core::index::{RemoteIdentity, StateIndex as _};
use meari_core::model::{EntryKey, ManifestEntry, blob_object_key, manifest_object_key};
use meari_core::policy::{HoldReason, SafetyThresholds};
use meari_core::storage::{ObjectStore, StorageError};
use meari_engine::round::{ApprovalReason, SkipReason, SkippedEntry};
use meari_engine::sync::{EngineError, SyncOutcome, SyncReport};
use meari_storage::memory::InMemoryObjectStore;
use round_support::{
    ContentEtagStore, Device, Fault, FaultStore, TestResult, VAULT, blake, blob_key, encode,
    options, put_blob, remote_manifest,
};

fn shared_store() -> Arc<dyn ObjectStore> {
    Arc::new(InMemoryObjectStore::new())
}

/// Operation counts as `(uploaded, downloaded, local_deleted, remote_trashed, conflicts)`.
fn ops(report: &SyncReport) -> (usize, usize, usize, usize, usize) {
    (
        report.uploaded,
        report.downloaded,
        report.local_deleted,
        report.remote_trashed,
        report.conflicts,
    )
}

fn completed(report: &SyncReport) -> bool {
    matches!(report.outcome, SyncOutcome::Completed)
}

fn approval(report: &SyncReport) -> Option<(Vec<ApprovalReason>, String)> {
    match &report.outcome {
        SyncOutcome::NeedsApproval { reasons, token } => Some((reasons.clone(), token.clone())),
        SyncOutcome::Completed => None,
    }
}

fn entry_keys(entries: &[ManifestEntry]) -> Vec<(String, String)> {
    entries
        .iter()
        .map(|entry| (entry.parent_dir.clone(), entry.name.clone()))
        .collect()
}

fn pair(parent: &str, name: &str) -> (String, String) {
    (parent.to_owned(), name.to_owned())
}

// ---------------------------------------------------------------------------------------------
// The everyday round

#[tokio::test]
async fn first_upload_then_download_then_quiet() {
    let store = shared_store();
    let a = Device::new("win-desktop", Arc::clone(&store)).expect("device a");
    let b = Device::new("linux-laptop", Arc::clone(&store)).expect("device b");
    a.write("notes.txt", b"hello").expect("write");
    a.write("docs/plan.md", b"v1").expect("write");

    let first = a.sync().await.expect("a uploads");
    assert!(completed(&first));
    assert_eq!(
        ops(&first),
        (3, 0, 0, 0, 0),
        "docs/, notes.txt, docs/plan.md"
    );
    let (etag, manifest) = remote_manifest(store.as_ref())
        .await
        .expect("read")
        .expect("manifest exists");
    assert_eq!(first.final_etag.as_ref(), Some(&etag));
    assert_eq!(a.last_etag().expect("etag"), Some(etag.0.clone()));
    assert_eq!(
        entry_keys(&manifest.entries),
        vec![
            pair("", "docs"),
            pair("", "notes.txt"),
            pair("docs", "plan.md")
        ]
    );
    assert_eq!(manifest.writer_device, "win-desktop");
    for bytes in [&b"hello"[..], b"v1"] {
        assert!(
            store
                .head(&blob_object_key(&blake(bytes)))
                .await
                .expect("head")
                .is_some(),
            "blob uploaded before the manifest"
        );
    }

    let second = b.sync().await.expect("b downloads");
    assert_eq!(ops(&second), (0, 3, 0, 0, 0));
    assert_eq!(second.final_etag.as_ref(), Some(&etag), "nothing to commit");
    assert_eq!(b.tree().expect("tree b"), a.tree().expect("tree a"));
    // The remote modification time travels with the file (E8).
    let a_time = std::fs::metadata(a.path("docs/plan.md"))
        .expect("stat")
        .modified()
        .expect("mtime");
    let b_time = std::fs::metadata(b.path("docs/plan.md"))
        .expect("stat")
        .modified()
        .expect("mtime");
    assert_eq!(a_time, b_time);

    // Nothing changed anywhere: no work, no rehashing surprises, same ETag.
    for device in [&a, &b] {
        let quiet = device.sync().await.expect("quiet round");
        assert_eq!(ops(&quiet), (0, 0, 0, 0, 0), "{}", device.name);
        assert_eq!(quiet.skipped, Vec::<SkippedEntry>::new());
        assert_eq!(quiet.final_etag.as_ref(), Some(&etag));
    }
}

#[tokio::test]
async fn concurrent_edits_become_a_conflict_copy() {
    let store = shared_store();
    conflict_scenario(store).await.expect("scenario");
}

#[tokio::test]
async fn conflict_scenario_holds_with_content_derived_etags() {
    // R2 derives the ETag from the content (K1); the round must not rely on fresh ETags.
    let store: Arc<dyn ObjectStore> = Arc::new(ContentEtagStore::default());
    conflict_scenario(store).await.expect("scenario");
}

async fn conflict_scenario(store: Arc<dyn ObjectStore>) -> TestResult {
    let a = Device::new("win-desktop", Arc::clone(&store))?;
    let b = Device::new("linux-laptop", Arc::clone(&store))?;
    a.write("docs/plan.md", b"v1")?;
    a.sync().await?;
    b.sync().await?;

    a.write("docs/plan.md", b"from A")?;
    b.write("docs/plan.md", b"from B")?;
    assert_eq!(ops(&a.sync().await?), (1, 0, 0, 0, 0), "a uploads its edit");
    let report = b.sync().await?;
    assert_eq!(ops(&report), (0, 0, 0, 0, 1), "b meets the conflict");
    assert_eq!(b.read("docs/plan.md")?, b"from A");
    assert_eq!(b.read("docs/plan (linux-laptop).md")?, b"from B");

    let report = a.sync().await?;
    assert_eq!(ops(&report), (0, 1, 0, 0, 0), "a fetches the copy");
    assert_eq!(a.tree()?, b.tree()?);
    Ok(())
}

#[tokio::test]
async fn deletion_goes_to_remote_trash_and_propagates() {
    let store = shared_store();
    let a = Device::new("win-desktop", Arc::clone(&store)).expect("device a");
    let b = Device::new("linux-laptop", Arc::clone(&store)).expect("device b");
    a.write("notes.txt", b"hello").expect("write");
    a.write("keep.txt", b"keep").expect("write");
    a.sync().await.expect("a uploads");
    b.sync().await.expect("b downloads");

    a.remove("notes.txt").expect("delete");
    assert_eq!(ops(&a.sync().await.expect("a trashes")), (0, 0, 0, 1, 0));
    let (_, manifest) = remote_manifest(store.as_ref())
        .await
        .expect("read")
        .expect("manifest");
    assert_eq!(entry_keys(&manifest.entries), vec![pair("", "keep.txt")]);
    assert_eq!(manifest.trash.len(), 1);
    assert_eq!(
        manifest.trash.first().map(|trash| trash.blob_hash.clone()),
        Some(blake(b"hello"))
    );

    assert_eq!(ops(&b.sync().await.expect("b deletes")), (0, 0, 1, 0, 0));
    assert!(!b.path("notes.txt").exists());
    assert!(
        store
            .head(&blob_object_key(&blake(b"hello")))
            .await
            .expect("head")
            .is_some(),
        "the trash keeps the blob"
    );
}

// ---------------------------------------------------------------------------------------------
// Commit races and lost replies (E1, K2)

#[tokio::test]
async fn losing_a_commit_race_rereads_and_merges() {
    let inner = shared_store();
    // The fault store passes everything through until a fault is armed.
    let faults = Arc::new(FaultStore::new(Arc::clone(&inner)));
    let a =
        Device::new("win-desktop", Arc::clone(&faults) as Arc<dyn ObjectStore>).expect("device a");
    a.write("mine.txt", b"base").expect("write");
    a.sync().await.expect("a uploads");

    // Another device commits theirs.txt between A's read and A's commit.
    let (_, mut theirs) = remote_manifest(inner.as_ref())
        .await
        .expect("read")
        .expect("manifest");
    let hash = put_blob(inner.as_ref(), b"from elsewhere")
        .await
        .expect("blob");
    theirs.entries.push(ManifestEntry {
        parent_dir: String::new(),
        name: "theirs.txt".to_owned(),
        is_dir: false,
        blob_hash: Some(hash),
        size: 14,
        mtime_ns: 1_700_000_000_000_000_000,
    });
    theirs.sort_entries();
    theirs.updated_at_ms += 1;
    theirs.writer_device = "elsewhere".to_owned();
    faults
        .set(Fault::CompetingCommit(encode(&theirs).expect("encode")))
        .expect("arm");

    a.write("new.txt", b"new").expect("write");
    let report = a.sync().await.expect("retry succeeds");
    assert_eq!(
        ops(&report),
        (1, 1, 0, 0, 0),
        "uploads new.txt, downloads theirs.txt"
    );
    assert_eq!(a.read("theirs.txt").expect("read"), b"from elsewhere");
    let (etag, manifest) = remote_manifest(inner.as_ref())
        .await
        .expect("read")
        .expect("manifest");
    assert_eq!(
        entry_keys(&manifest.entries),
        vec![
            pair("", "mine.txt"),
            pair("", "new.txt"),
            pair("", "theirs.txt")
        ]
    );
    assert_eq!(report.final_etag, Some(etag));
}

#[tokio::test]
async fn commit_applied_but_reply_lost_does_not_duplicate_copies() {
    for lost_reply in [
        StorageError::TransientNetwork("connection reset".to_owned()),
        StorageError::PreconditionFailed,
    ] {
        let label = format!("{lost_reply:?}");
        let inner = shared_store();
        let faults = Arc::new(FaultStore::new(Arc::clone(&inner)));
        let a = Device::new("win-desktop", Arc::clone(&inner)).expect("device a");
        let b = Device::new("linux-laptop", Arc::clone(&faults) as Arc<dyn ObjectStore>)
            .expect("device b");
        a.write("plan.md", b"v1").expect("write");
        a.sync().await.expect("a uploads");
        b.sync().await.expect("b downloads");
        a.write("plan.md", b"from A").expect("edit a");
        a.sync().await.expect("a uploads edit");
        b.write("plan.md", b"from B").expect("edit b");

        faults.set(Fault::LoseCommitReply(lost_reply)).expect("arm");
        let report = b.sync().await.expect("recovered by rereading");
        assert_eq!(ops(&report), (0, 0, 0, 0, 1), "{label}");

        let (_, manifest) = remote_manifest(inner.as_ref())
            .await
            .expect("read")
            .expect("manifest");
        assert_eq!(
            entry_keys(&manifest.entries),
            vec![pair("", "plan (linux-laptop).md"), pair("", "plan.md")],
            "{label}: exactly one copy"
        );
        let again = b.sync().await.expect("quiet");
        assert_eq!(ops(&again), (0, 0, 0, 0, 0), "{label}");
        assert_eq!(b.read("plan (linux-laptop).md").expect("copy"), b"from B");
    }
}

#[tokio::test]
async fn a_failed_commit_without_a_race_reports_the_real_error() {
    // The write failed and the remote did not move: not contention, so no blind retries
    // of a conditional write (engineering rules §5.2) and no error hidden behind
    // CommitContention.
    for failure in [
        StorageError::TransientNetwork("timed out".to_owned()),
        StorageError::Other("bad request".to_owned()),
    ] {
        let label = format!("{failure:?}");
        let inner = shared_store();
        let faults = Arc::new(FaultStore::new(Arc::clone(&inner)));
        let a = Device::new("win-desktop", Arc::clone(&faults) as Arc<dyn ObjectStore>)
            .expect("device a");
        a.write("notes.txt", b"hello").expect("write");
        a.sync().await.expect("a uploads");
        let etag_before = a.last_etag().expect("etag");
        let writes_before = faults.conditional_manifest_writes();

        a.write("more.txt", b"more").expect("write");
        faults.set(Fault::FailCommit(failure)).expect("arm");
        let result = a.sync().await;
        assert!(
            matches!(
                &result,
                Err(EngineError::Storage(
                    StorageError::TransientNetwork(_) | StorageError::Other(_)
                ))
            ),
            "{label}: {result:?}"
        );
        assert_eq!(
            faults.conditional_manifest_writes() - writes_before,
            1,
            "{label}: one attempt"
        );
        assert_eq!(a.last_etag().expect("etag"), etag_before, "{label}");
        assert!(a.path("more.txt").exists(), "{label}: local untouched");
    }
}

#[tokio::test]
async fn endless_contention_gives_up_without_local_changes() {
    let inner = shared_store();
    let faults = Arc::new(FaultStore::new(Arc::clone(&inner)));
    let a =
        Device::new("win-desktop", Arc::clone(&faults) as Arc<dyn ObjectStore>).expect("device a");
    a.write("notes.txt", b"hello").expect("write");
    a.sync().await.expect("a uploads");
    let etag_before = a.last_etag().expect("etag");

    a.write("more.txt", b"more").expect("write");
    faults.set(Fault::RejectCommits).expect("arm");
    let result = a.sync().await;
    assert!(
        matches!(result, Err(EngineError::CommitContention { attempts: 3 })),
        "{result:?}"
    );
    assert_eq!(a.last_etag().expect("etag"), etag_before);
    let (_, manifest) = remote_manifest(inner.as_ref())
        .await
        .expect("read")
        .expect("manifest");
    assert_eq!(entry_keys(&manifest.entries), vec![pair("", "notes.txt")]);
}

// ---------------------------------------------------------------------------------------------
// Files that change under the round (K6, K10, TOCTOU)

#[tokio::test]
async fn file_changed_during_upload_stops_before_the_commit() {
    let inner = shared_store();
    let faults = Arc::new(FaultStore::new(Arc::clone(&inner)));
    let a =
        Device::new("win-desktop", Arc::clone(&faults) as Arc<dyn ObjectStore>).expect("device a");
    a.write("keep.txt", b"keep").expect("write");
    a.sync().await.expect("a uploads");
    let (etag_before, _) = remote_manifest(inner.as_ref())
        .await
        .expect("read")
        .expect("manifest");

    a.write("draft.txt", b"as scanned").expect("write");
    let path = a.path("draft.txt");
    faults
        .set(Fault::BeforeBlobPut {
            key: Some(blob_key(b"as scanned")),
            hook: Box::new(move || {
                // The editor saves again while the round uploads.
                if let Err(error) = std::fs::write(&path, b"saved again, longer than before") {
                    eprintln!("could not edit during upload: {error}");
                }
            }),
        })
        .expect("arm");

    let result = a.sync().await;
    assert!(
        matches!(&result, Err(EngineError::FileChangedDuringUpload { key }) if *key == EntryKey::new("", "draft.txt")),
        "{result:?}"
    );
    let (etag_after, _) = remote_manifest(inner.as_ref())
        .await
        .expect("read")
        .expect("manifest");
    assert_eq!(etag_after, etag_before, "no commit");
    assert!(
        inner
            .head(&blob_object_key(&blake(b"as scanned")))
            .await
            .expect("head")
            .is_none(),
        "no blob stored under the planned hash"
    );
}

#[tokio::test]
async fn local_edit_during_download_is_kept_and_reported() {
    let inner = shared_store();
    let faults = Arc::new(FaultStore::new(Arc::clone(&inner)));
    let a = Device::new("win-desktop", Arc::clone(&inner)).expect("device a");
    let b =
        Device::new("linux-laptop", Arc::clone(&faults) as Arc<dyn ObjectStore>).expect("device b");
    a.write("a.txt", b"v1").expect("write");
    a.sync().await.expect("a uploads");
    b.sync().await.expect("b downloads");
    let b_etag = b.last_etag().expect("etag");

    a.write("a.txt", b"v2 from A").expect("edit a");
    a.sync().await.expect("a uploads edit");
    let path = b.path("a.txt");
    faults
        .set(Fault::BeforeBlobGet {
            key: Some(blob_key(b"v2 from A")),
            hook: Box::new(move || {
                if let Err(error) = std::fs::write(&path, b"edited on B meanwhile") {
                    eprintln!("could not edit during download: {error}");
                }
            }),
        })
        .expect("arm");

    let report = b.sync().await.expect("round finishes");
    assert_eq!(
        report.skipped,
        vec![SkippedEntry {
            key: EntryKey::new("", "a.txt"),
            reason: SkipReason::ChangedBeforeApply,
        }]
    );
    assert_eq!(b.read("a.txt").expect("read"), b"edited on B meanwhile");
    let row = b
        .index
        .get_entry(VAULT, "", "a.txt")
        .expect("index")
        .expect("Base row kept");
    assert_eq!(row.base_hash, Some(blake(b"v1")), "Base unchanged");
    assert_eq!(
        row.local_hash, None,
        "the hash cache is dropped so the next scan reads the file again"
    );
    assert_eq!(
        b.last_etag().expect("etag"),
        b_etag,
        "a skipped key keeps last_etag so the next round looks again"
    );

    let next = b.sync().await.expect("next round");
    assert_eq!(
        ops(&next),
        (0, 0, 0, 0, 1),
        "both sides changed: kept as a copy"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn unreadable_file_is_not_trashed() {
    use std::os::windows::fs::OpenOptionsExt as _;

    let store = shared_store();
    let a = Device::new("win-desktop", Arc::clone(&store)).expect("device a");
    a.write("report.docx", b"v1").expect("write");
    a.write("other.txt", b"x").expect("write");
    a.sync().await.expect("a uploads");
    a.write("report.docx", b"v2 being saved").expect("edit");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(a.path("report.docx"))
        .expect("exclusive open");

    let report = a.sync().await.expect("round");
    drop(lock);

    assert_eq!(ops(&report), (0, 0, 0, 0, 0));
    assert_eq!(
        report.skipped,
        vec![SkippedEntry {
            key: EntryKey::new("", "report.docx"),
            reason: SkipReason::Undecidable,
        }]
    );
    let (_, manifest) = remote_manifest(store.as_ref())
        .await
        .expect("read")
        .expect("manifest");
    assert_eq!(
        entry_keys(&manifest.entries),
        vec![pair("", "other.txt"), pair("", "report.docx")]
    );
}

#[tokio::test]
async fn a_folder_kept_by_r6_is_recreated_for_its_new_child() {
    // B deletes docs/ while A adds docs/new.txt. R6 keeps the remote folder without an
    // operation of its own; the download still needs the folder on B's disk.
    let store = shared_store();
    let a = Device::new("win-desktop", Arc::clone(&store)).expect("device a");
    let b = Device::new("linux-laptop", Arc::clone(&store)).expect("device b");
    a.write("keep.txt", b"keep").expect("write");
    a.write("docs/old.txt", b"old").expect("write");
    a.sync().await.expect("a uploads");
    b.sync().await.expect("b downloads");

    std::fs::remove_dir_all(b.path("docs")).expect("b removes the folder");
    a.write("docs/new.txt", b"new").expect("write");
    a.sync().await.expect("a uploads new.txt");

    let report = b.sync().await.expect("b round");
    assert_eq!(
        ops(&report),
        (0, 1, 0, 1, 0),
        "old.txt to the trash, new.txt downloaded"
    );
    assert_eq!(report.skipped, Vec::<SkippedEntry>::new());
    assert_eq!(b.read("docs/new.txt").expect("read"), b"new");

    let quiet = b.sync().await.expect("quiet round");
    assert_eq!(ops(&quiet), (0, 0, 0, 0, 0));
    assert_eq!(quiet.skipped, Vec::<SkippedEntry>::new());
}

#[tokio::test]
async fn an_invalid_device_name_is_refused_before_any_work() {
    // The name becomes part of conflict copy names on every OS, so Windows rules apply.
    let store = shared_store();
    let a = Device::new("win-desktop", Arc::clone(&store)).expect("device a");
    a.write("a.txt", b"a").expect("write");
    for name in ["bad:name", "", "CON", "trailing."] {
        let result = a.sync_with(&options(name)).await;
        assert!(
            matches!(&result, Err(EngineError::InvalidDeviceName { .. })),
            "{name:?}: {result:?}"
        );
    }
    assert!(
        remote_manifest(store.as_ref())
            .await
            .expect("read")
            .is_none()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn names_that_are_not_utf8_are_reported() {
    use std::os::unix::ffi::OsStrExt as _;

    let store = shared_store();
    let a = Device::new("linux-laptop", Arc::clone(&store)).expect("device a");
    a.write("ok.txt", b"ok").expect("write");
    std::fs::write(
        a.root().join(std::ffi::OsStr::from_bytes(b"bad-\xff.txt")),
        b"x",
    )
    .expect("write a raw name");

    let report = a.sync().await.expect("round");
    assert_eq!(ops(&report), (1, 0, 0, 0, 0));
    assert_eq!(report.unrepresentable.len(), 1);
    assert!(
        report
            .unrepresentable
            .first()
            .is_some_and(|path| path.starts_with("bad-"))
    );
}

#[tokio::test]
async fn marker_created_in_a_synced_folder_trashes_nothing() {
    let store = shared_store();
    let a = Device::new("win-desktop", Arc::clone(&store)).expect("device a");
    a.write("proj/main.py", b"print()").expect("write");
    a.sync().await.expect("a uploads");

    a.write("proj/pyvenv.cfg", b"home = /usr").expect("marker");
    let report = a.sync().await.expect("round");
    assert_eq!(ops(&report), (0, 0, 0, 0, 0));
    let (_, manifest) = remote_manifest(store.as_ref())
        .await
        .expect("read")
        .expect("manifest");
    assert_eq!(
        entry_keys(&manifest.entries),
        vec![pair("", "proj"), pair("proj", "main.py")],
        "the folder stays in the bucket"
    );
}

// ---------------------------------------------------------------------------------------------
// Approval (U5, K4)

#[tokio::test]
async fn emptied_root_needs_approval_then_proceeds() {
    let store = shared_store();
    let a = Device::new("win-desktop", Arc::clone(&store)).expect("device a");
    a.write("a.txt", b"a").expect("write");
    a.write("b.txt", b"b").expect("write");
    a.sync().await.expect("a uploads");
    let (etag_before, _) = remote_manifest(store.as_ref())
        .await
        .expect("read")
        .expect("manifest");

    a.remove("a.txt").expect("delete");
    a.remove("b.txt").expect("delete");
    let held = a.sync().await.expect("round");
    let (reasons, token) = approval(&held).expect("needs approval");
    assert_eq!(reasons, vec![ApprovalReason::EmptyLocal { base_count: 2 }]);
    assert_eq!(ops(&held), (0, 0, 0, 0, 0));
    let (etag_now, _) = remote_manifest(store.as_ref())
        .await
        .expect("read")
        .expect("manifest");
    assert_eq!(etag_now, etag_before, "nothing committed while waiting");

    let mut accepted = options(&a.name);
    accepted.accept_token = Some(token);
    let done = a.sync_with(&accepted).await.expect("approved round");
    assert!(completed(&done));
    assert_eq!(ops(&done), (0, 0, 0, 2, 0));
}

#[tokio::test]
async fn missing_remote_manifest_with_a_base_needs_approval() {
    let store = shared_store();
    let a = Device::new("win-desktop", Arc::clone(&store)).expect("device a");
    a.write("a.txt", b"a").expect("write");
    a.sync().await.expect("a uploads");
    store
        .delete_batch(&[manifest_object_key(VAULT)])
        .await
        .expect("bucket emptied");

    let held = a.sync().await.expect("round");
    let (reasons, _) = approval(&held).expect("needs approval");
    assert_eq!(reasons, vec![ApprovalReason::EmptyRemote { base_count: 1 }]);
    assert_eq!(a.read("a.txt").expect("untouched"), b"a");
    assert!(
        remote_manifest(store.as_ref())
            .await
            .expect("read")
            .is_none()
    );
}

#[tokio::test]
async fn hold_approval_is_bound_to_the_exact_plan() {
    let store = shared_store();
    let a = Device::new("win-desktop", Arc::clone(&store)).expect("device a");
    for name in ["1.txt", "2.txt", "3.txt", "4.txt"] {
        a.write(name, name.as_bytes()).expect("write");
    }
    a.sync().await.expect("a uploads");
    let mut strict = options(&a.name);
    strict.safety_limits = SafetyThresholds {
        max_batch_delete_count: 1,
        ..round_support::unlimited()
    };

    a.remove("1.txt").expect("delete");
    a.remove("2.txt").expect("delete");
    let first = a.sync_with(&strict).await.expect("round");
    let (reasons, first_token) = approval(&first).expect("held");
    assert!(
        matches!(
            reasons.as_slice(),
            [ApprovalReason::Hold {
                reason: HoldReason::MassDelete,
                ..
            }]
        ),
        "{reasons:?}"
    );

    // The plan grows before the user approves: the old token no longer fits.
    a.remove("3.txt").expect("delete");
    strict.accept_token = Some(first_token.clone());
    let second = a.sync_with(&strict).await.expect("round");
    let (_, second_token) = approval(&second).expect("held again");
    assert_ne!(second_token, first_token);

    strict.accept_token = Some(second_token);
    let done = a.sync_with(&strict).await.expect("approved round");
    assert!(completed(&done));
    assert_eq!(ops(&done), (0, 0, 0, 3, 0));
}

// ---------------------------------------------------------------------------------------------
// Refusals before any work (U6, K4)

#[tokio::test]
async fn a_different_bucket_is_refused() {
    let store = shared_store();
    let a = Device::new("win-desktop", Arc::clone(&store)).expect("device a");
    a.write("a.txt", b"a").expect("write");
    let mut wrong = options(&a.name);
    wrong.remote = RemoteIdentity::new("https://example.r2.cloudflarestorage.com", "other-bucket");

    let result = a.sync_with(&wrong).await;
    assert!(
        matches!(result, Err(EngineError::RemoteMismatch { .. })),
        "{result:?}"
    );
    assert!(
        remote_manifest(store.as_ref())
            .await
            .expect("read")
            .is_none(),
        "nothing uploaded"
    );
}

#[tokio::test]
async fn missing_root_and_unknown_vault_are_errors() {
    let store = shared_store();
    let a = Device::new("win-desktop", Arc::clone(&store)).expect("device a");
    std::fs::remove_dir(a.root()).expect("unmount");
    let result = a.sync().await;
    assert!(
        matches!(result, Err(EngineError::RootMissing(_))),
        "{result:?}"
    );

    let result = a
        .engine
        .sync_once("not-registered", &options(&a.name))
        .await;
    assert!(
        matches!(&result, Err(EngineError::VaultNotFound(id)) if id == "not-registered"),
        "{result:?}"
    );
}
