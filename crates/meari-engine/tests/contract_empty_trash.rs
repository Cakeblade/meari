//! Contract tests for emptying a vault's trash, which carries out `approve_gc`
//! (`Collector::empty_trash`; docs/modules/daemon/interface.md §8 "휴지통 비우기",
//! docs/plans/M5.md "M5-e 설계" 4), and for the unknown-result rule shared with the GC prune
//! commit (§8 step 4, §5 step 6).
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(
    dead_code,
    reason = "The shared GC support also serves the lease and run tests"
)]
mod gc_support;

use futures_util::FutureExt as _;
use gc_support::{Bucket, DAY_MS, Event, HOUR_MS, T0, TestResult, file, manifest, trashed};
use std::io::Cursor;
use std::sync::Arc;

use meari_core::model::{VaultManifest, manifest_object_key};
use meari_core::storage::{ManifestCodec as _, ObjectStore as _, StorageError, WriteCondition};
use meari_engine::gc::{EmptyTrashOutcome, GcError, GcMode, GcOptions, GcOutcome, GcTrigger};
use meari_storage::codec::EnvelopeManifestCodec;

/// A hook that runs `$body` once. Built inside a test function, where `expect` is allowed.
macro_rules! hook {
    ($($body:tt)*) => {
        Box::new(move || async move { $($body)* }.boxed()) as gc_support::Hook
    };
}

/// A vault "a" with two files and three trash entries, written an hour before `T0`.
fn full() -> VaultManifest {
    manifest(
        vec![file("keep1.txt", b"keep1"), file("keep2.txt", b"keep2")],
        vec![
            trashed("t1.txt", b"t1", T0 - 3 * DAY_MS),
            trashed("t2.txt", b"t2", T0 - 2 * DAY_MS),
            trashed("t3.txt", b"t3", T0 - DAY_MS),
        ],
        T0 - HOUR_MS,
    )
}

async fn empty(bucket: &Bucket, device: &str) -> Result<EmptyTrashOutcome, GcError> {
    bucket
        .collector()
        .empty_trash(device, "a", &bucket.control())
        .await
}

#[tokio::test]
async fn emptying_keeps_the_entries_and_dates_the_commit_by_the_remote_clock() -> TestResult {
    let bucket = Bucket::new();
    // The local clock runs ten days ahead; the commit must not use it.
    bucket.local.set_wall(T0 + 10 * DAY_MS);
    let before = full();
    bucket.put_manifest("a", &before).await?;

    let outcome = empty(&bucket, "pc-a").await?;
    assert_eq!(outcome, EmptyTrashOutcome::Emptied { removed: 3 });
    let (_, after) = bucket.manifest("a").await?.ok_or("manifest a")?;
    assert_eq!(after.entries, before.entries, "entries stay as they were");
    assert!(after.trash.is_empty(), "{:?}", after.trash);
    assert_eq!(after.writer_device, "pc-a");
    assert_eq!(
        after.updated_at_ms, T0,
        "the remote time, not the local one"
    );
    assert_eq!(bucket.store.conditional_puts(&manifest_object_key("a"))?, 1);
    assert_eq!(bucket.lease().await?, None, "emptying takes no lease");
    Ok(())
}

#[tokio::test]
async fn a_manifest_from_the_future_moves_forward_by_one() -> TestResult {
    let bucket = Bucket::new();
    let mut ahead = full();
    ahead.updated_at_ms = T0 + DAY_MS;
    bucket.put_manifest("a", &ahead).await?;

    empty(&bucket, "pc-a").await?;
    let (_, after) = bucket.manifest("a").await?.ok_or("manifest a")?;
    assert_eq!(after.updated_at_ms, T0 + DAY_MS + 1);
    Ok(())
}

#[tokio::test]
async fn an_empty_trash_or_a_missing_manifest_writes_nothing() -> TestResult {
    let bucket = Bucket::new();
    assert_eq!(
        empty(&bucket, "pc-a").await?,
        EmptyTrashOutcome::Emptied { removed: 0 },
        "a vault with no manifest yet has nothing to empty"
    );
    assert_eq!(bucket.manifest("a").await?, None);

    let quiet = manifest(vec![file("keep1.txt", b"keep1")], vec![], T0 - HOUR_MS);
    let etag = bucket.put_manifest("a", &quiet).await?;
    assert_eq!(
        empty(&bucket, "pc-a").await?,
        EmptyTrashOutcome::Emptied { removed: 0 }
    );
    let (after_etag, _) = bucket.manifest("a").await?.ok_or("manifest a")?;
    assert_eq!(after_etag, etag, "no commit");
    assert_eq!(bucket.store.conditional_puts(&manifest_object_key("a"))?, 0);
    Ok(())
}

#[tokio::test]
async fn a_concurrent_commit_is_read_again_and_emptied_again() -> TestResult {
    let bucket = Bucket::new();
    bucket.put_manifest("a", &full()).await?;
    let key = manifest_object_key("a");
    // Another device commits first: a new file and one more trash entry.
    let mut theirs = full();
    theirs.entries.push(file("new.txt", b"new"));
    theirs.trash.push(trashed("t4.txt", b"t4", T0));
    theirs.updated_at_ms = T0;
    theirs.writer_device = "pc-b".to_owned();
    let memory = Arc::clone(&bucket.memory);
    let bytes = EnvelopeManifestCodec::default().encode(&theirs)?;
    let len = u64::try_from(bytes.len())?;
    let put_key = key.clone();
    bucket.store.on(
        Event::ConditionalPut(key.clone()),
        hook! {
            memory
                .put_stream(&put_key, Box::pin(Cursor::new(bytes)), len, WriteCondition::Unconditional)
                .await
                .expect("the other device commits");
        },
    )?;

    let outcome = empty(&bucket, "pc-a").await?;
    assert_eq!(
        outcome,
        EmptyTrashOutcome::Emptied { removed: 4 },
        "the count of the attempt that went through"
    );
    let (_, after) = bucket.manifest("a").await?.ok_or("manifest a")?;
    assert!(after.trash.is_empty(), "{:?}", after.trash);
    assert_eq!(after.entries, theirs.entries, "their new file stays");
    assert_eq!(bucket.store.conditional_puts(&key)?, 2);
    Ok(())
}

#[tokio::test]
async fn three_lost_races_give_up_with_precondition_failed() -> TestResult {
    let bucket = Bucket::new();
    let etag = bucket.put_manifest("a", &full()).await?;
    let key = manifest_object_key("a");
    bucket.store.reject_commits(&key)?;

    let result = empty(&bucket, "pc-a").await;
    assert!(
        matches!(
            result,
            Err(GcError::Storage(StorageError::PreconditionFailed))
        ),
        "{result:?}"
    );
    assert_eq!(bucket.store.conditional_puts(&key)?, 3, "three attempts");
    let (after_etag, _) = bucket.manifest("a").await?.ok_or("manifest a")?;
    assert_eq!(after_etag, etag);
    Ok(())
}

#[tokio::test]
async fn a_lost_reply_of_a_commit_that_went_through_counts_as_emptied() -> TestResult {
    let bucket = Bucket::new();
    bucket.put_manifest("a", &full()).await?;
    let key = manifest_object_key("a");
    bucket.store.lose_reply_once(&key)?;

    assert_eq!(
        empty(&bucket, "pc-a").await?,
        EmptyTrashOutcome::Emptied { removed: 3 }
    );
    assert_eq!(
        bucket.store.conditional_puts(&key)?,
        1,
        "read again, not written again"
    );
    let (_, after) = bucket.manifest("a").await?.ok_or("manifest a")?;
    assert!(after.trash.is_empty(), "{:?}", after.trash);
    Ok(())
}

#[tokio::test]
async fn a_failed_commit_with_an_unchanged_manifest_is_not_retried() -> TestResult {
    let bucket = Bucket::new();
    let etag = bucket.put_manifest("a", &full()).await?;
    let key = manifest_object_key("a");
    bucket.store.fail_commit_once(&key)?;

    let result = empty(&bucket, "pc-a").await;
    assert!(
        matches!(result, Err(GcError::Storage(StorageError::Other(_)))),
        "the original error: {result:?}"
    );
    assert_eq!(bucket.store.conditional_puts(&key)?, 1, "no retry");
    let (after_etag, after) = bucket.manifest("a").await?.ok_or("manifest a")?;
    assert_eq!(after_etag, etag);
    assert_eq!(after.trash.len(), 3);
    Ok(())
}

#[tokio::test]
async fn a_failed_commit_after_someone_else_wrote_is_retried() -> TestResult {
    let bucket = Bucket::new();
    bucket.put_manifest("a", &full()).await?;
    let key = manifest_object_key("a");
    let mut theirs = full();
    theirs.trash.push(trashed("t4.txt", b"t4", T0));
    theirs.updated_at_ms = T0;
    theirs.writer_device = "pc-b".to_owned();
    let memory = Arc::clone(&bucket.memory);
    let bytes = EnvelopeManifestCodec::default().encode(&theirs)?;
    let len = u64::try_from(bytes.len())?;
    let put_key = key.clone();
    // Their commit lands, then ours fails without being applied.
    bucket.store.on(
        Event::ConditionalPut(key.clone()),
        hook! {
            memory
                .put_stream(&put_key, Box::pin(Cursor::new(bytes)), len, WriteCondition::Unconditional)
                .await
                .expect("the other device commits");
        },
    )?;
    bucket.store.fail_commit_once(&key)?;

    assert_eq!(
        empty(&bucket, "pc-a").await?,
        EmptyTrashOutcome::Emptied { removed: 4 }
    );
    assert_eq!(bucket.store.conditional_puts(&key)?, 2);
    let (_, after) = bucket.manifest("a").await?.ok_or("manifest a")?;
    assert!(after.trash.is_empty(), "{:?}", after.trash);
    Ok(())
}

#[tokio::test]
async fn a_cancel_before_the_commit_writes_nothing_and_one_during_it_is_ignored() -> TestResult {
    let bucket = Bucket::new();
    let etag = bucket.put_manifest("a", &full()).await?;
    let key = manifest_object_key("a");

    let control = bucket.control();
    control.cancel.cancel();
    let outcome = bucket
        .collector()
        .empty_trash("pc-a", "a", &control)
        .await?;
    assert_eq!(outcome, EmptyTrashOutcome::Cancelled);
    let (after_etag, _) = bucket.manifest("a").await?.ok_or("manifest a")?;
    assert_eq!(after_etag, etag);
    assert_eq!(bucket.store.conditional_puts(&key)?, 0);

    // A cancel that arrives while the commit is on its way does not cut it.
    let control = bucket.control();
    let cancel = control.cancel.clone();
    bucket.store.on(
        Event::ConditionalPut(key.clone()),
        hook! { cancel.cancel(); },
    )?;
    let outcome = bucket
        .collector()
        .empty_trash("pc-a", "a", &control)
        .await?;
    assert_eq!(
        outcome,
        EmptyTrashOutcome::Emptied { removed: 3 },
        "a commit that went through is reported as done"
    );
    let (_, after) = bucket.manifest("a").await?.ok_or("manifest a")?;
    assert!(after.trash.is_empty(), "{:?}", after.trash);
    Ok(())
}

#[tokio::test]
async fn the_device_name_is_checked_first() -> TestResult {
    let bucket = Bucket::new();
    bucket.put_manifest("a", &full()).await?;
    let result = empty(&bucket, "pc/a").await;
    assert!(
        matches!(result, Err(GcError::InvalidDeviceName { .. })),
        "{result:?}"
    );
    assert_eq!(bucket.store.probe_puts(), 0, "nothing was written");
    Ok(())
}

#[tokio::test]
async fn a_collector_runs_gc_like_the_engine() -> TestResult {
    let bucket = Bucket::new();
    bucket
        .put_manifest(
            "a",
            &manifest(
                vec![],
                vec![trashed("old.txt", b"old", T0 - 40 * DAY_MS)],
                T0 - DAY_MS,
            ),
        )
        .await?;
    let report = bucket
        .collector()
        .run_gc(
            &GcOptions::new("pc-a"),
            GcTrigger::Forced,
            GcMode::Run,
            &bucket.control(),
        )
        .await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    assert_eq!(report.pruned, vec![("a".to_owned(), 1)]);
    assert!(bucket.lease().await?.is_some(), "the run took the lease");

    // The engine's run_gc goes through the same collector.
    let engine = bucket.engine()?;
    let collector = engine.collector();
    assert!(Arc::ptr_eq(&collector.store, &engine.store));
    Ok(())
}

// ---- The GC prune commit follows the same rule (§8 step 4) ----

#[tokio::test]
async fn a_failed_prune_commit_with_an_unchanged_manifest_ends_the_run() -> TestResult {
    let bucket = Bucket::new();
    let etag = bucket
        .put_manifest(
            "a",
            &manifest(
                vec![],
                vec![trashed("old.txt", b"old", T0 - 40 * DAY_MS)],
                T0 - DAY_MS,
            ),
        )
        .await?;
    let key = manifest_object_key("a");
    bucket.store.fail_commit_once(&key)?;

    let result = bucket.run("pc-a", GcTrigger::Scheduled).await;
    assert!(
        matches!(result, Err(GcError::Storage(StorageError::Other(_)))),
        "the original error ends the run: {result:?}"
    );
    assert_eq!(bucket.store.conditional_puts(&key)?, 1, "no retry");
    let (after_etag, _) = bucket.manifest("a").await?.ok_or("manifest a")?;
    assert_eq!(after_etag, etag);
    let lease = bucket.lease().await?.ok_or("lease")?;
    assert_eq!(
        lease.get("state").and_then(|state| state.as_str()),
        Some("idle")
    );
    assert_eq!(
        lease.get("last_completed_at_ms"),
        Some(&serde_json::Value::Null),
        "a run that ended with an error records no completion"
    );
    Ok(())
}
