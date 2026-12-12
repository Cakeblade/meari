//! Contract tests for deleting blobs in a GC run (docs/modules/daemon/interface.md §8 steps 5-10
//! and "미리 보기", docs/plans/M5.md "M5-d 설계", d-02): listing again, listing blobs, planning,
//! deleting in checked batches, the five ways a run stops, and the dry run.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(
    dead_code,
    reason = "The shared GC support also serves the lease tests"
)]
mod gc_support;

use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::FutureExt as _;
use gc_support::{
    Bucket, DAY_MS, Event, Fail, HOUR_MS, LEASE_KEY, MINUTE_MS, SECOND_MS, T0, TestResult,
    blob_key, file, lease, manifest, trashed,
};
use meari_core::model::{TrashEntry, VaultManifest, manifest_object_key};
use meari_core::storage::{ManifestCodec as _, ObjectStore as _, WriteCondition};
use meari_engine::gc::{
    GcBlock, GcError, GcMode, GcOptions, GcOutcome, GcReport, GcStop, GcTrigger,
};
use meari_storage::codec::EnvelopeManifestCodec;
use meari_storage::memory::InMemoryObjectStore;
use serde_json::{Value, json};

/// A hook that runs `$body` once. Built inside a test function, where `expect` is allowed.
macro_rules! hook {
    ($($body:tt)*) => {
        Box::new(move || async move { $($body)* }.boxed()) as gc_support::Hook
    };
}

/// Past both the trash retention and the blob grace period at `T0`.
const OLD_MS: i64 = 40 * DAY_MS;

/// Writes the blob of `bytes` dated `age_ms` before `T0`, then puts the remote clock back.
async fn put_aged(bucket: &Bucket, bytes: &[u8], age_ms: i64) -> TestResult<String> {
    bucket.set_remote(T0 - age_ms);
    let key = bucket.put_blob(bytes).await;
    bucket.set_remote(T0);
    key
}

/// The blobs of `names`, dated `OLD_MS` ago; their keys in order.
async fn put_old(bucket: &Bucket, names: &[&str]) -> TestResult<Vec<String>> {
    let mut keys = Vec::new();
    for name in names {
        keys.push(put_aged(bucket, name.as_bytes(), OLD_MS).await?);
    }
    keys.sort();
    Ok(keys)
}

/// Writes `bytes` to `key` straight into the bucket, dated by the remote clock at that moment.
async fn put_now(memory: &InMemoryObjectStore, key: &str, bytes: &[u8]) -> TestResult {
    memory
        .put_stream(
            key,
            Box::pin(Cursor::new(bytes.to_vec())),
            u64::try_from(bytes.len())?,
            WriteCondition::Unconditional,
        )
        .await?;
    Ok(())
}

fn encode(manifest: &VaultManifest) -> TestResult<Vec<u8>> {
    Ok(EnvelopeManifestCodec::default().encode(manifest)?)
}

fn trashed_days_ago(name: &str, days: i64) -> TrashEntry {
    trashed(name, name.as_bytes(), T0 - days * DAY_MS)
}

fn options(batch_size: usize) -> GcOptions {
    let mut options = GcOptions::new("pc-a");
    options.batch_size = batch_size;
    options
}

async fn run(bucket: &Bucket, options: &GcOptions) -> Result<GcReport, GcError> {
    bucket
        .run_with(options, GcTrigger::Forced, GcMode::Run)
        .await
}

async fn dry_run(bucket: &Bucket) -> Result<GcReport, GcError> {
    bucket
        .run_with(
            &GcOptions::new("pc-a"),
            GcTrigger::Scheduled,
            GcMode::DryRun,
        )
        .await
}

fn field<'a>(value: &'a Value, name: &str) -> &'a Value {
    value.get(name).unwrap_or(&Value::Null)
}

/// The run let go of its lease and left `completed_at` as the last completion.
async fn assert_released(bucket: &Bucket, completed_at: Option<i64>, context: &str) -> TestResult {
    let after = bucket.lease().await?.ok_or("the lease stays")?;
    assert_eq!(field(&after, "state"), &json!("idle"), "{context}");
    assert_eq!(
        field(&after, "last_completed_at_ms"),
        &json!(completed_at),
        "{context}"
    );
    Ok(())
}

const FIVE: [&str; 5] = ["o1", "o2", "o3", "o4", "o5"];

// ---------------------------------------------------------------------------------------------
// What is deleted

#[tokio::test]
async fn only_unreferenced_blobs_past_the_grace_period_are_deleted() -> TestResult {
    let bucket = Bucket::new();
    bucket
        .put_manifest(
            "a",
            &manifest(
                vec![file("live.txt", b"live")],
                vec![trashed_days_ago("kept", 2)],
                T0 - DAY_MS,
            ),
        )
        .await?;
    bucket
        .put_raw("vaults/index.json", br#"{"vaults":["a"]}"#)
        .await?;
    let mut left = put_old(&bucket, &["live", "kept"]).await?;
    let mut gone = put_old(&bucket, &["orphan-1", "orphan-2"]).await?;
    gone.push(put_aged(&bucket, b"edge", 7 * DAY_MS).await?);
    left.push(put_aged(&bucket, b"young", 7 * DAY_MS - SECOND_MS).await?);
    left.push(put_aged(&bucket, b"undated", T0).await?);
    // Keys that do not parse back as blob keys are never touched.
    for odd in ["blobs/1/zz/not-a-hash", "blobs/readme.txt"] {
        bucket.set_remote(T0 - OLD_MS);
        bucket.put_raw(odd, b"odd").await?;
        bucket.set_remote(T0);
        left.push(odd.to_owned());
    }
    left.sort();
    gone.sort();

    let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    assert_eq!(report.blobs_listed, 7, "the two odd keys are not blobs");
    assert_eq!((report.deletable, report.deleted), (3, 3));
    let bytes = u64::try_from("orphan-1".len() + "orphan-2".len() + "edge".len())?;
    assert_eq!(
        (report.deletable_bytes, report.deleted_bytes),
        (bytes, bytes)
    );
    assert_eq!(bucket.blob_keys().await?, left);
    let mut deleted = bucket.store.deleted()?;
    deleted.sort();
    assert_eq!(deleted, gone, "only orphans past the grace period");
    assert_released(&bucket, Some(T0), "completed").await
}

#[tokio::test]
async fn a_vault_whose_prune_fails_keeps_its_expired_trash_blobs() -> TestResult {
    let bucket = Bucket::new();
    for vault in ["a", "b"] {
        bucket
            .put_manifest(
                vault,
                &manifest(vec![], vec![trashed_days_ago(vault, 40)], T0 - DAY_MS),
            )
            .await?;
    }
    put_old(&bucket, &["a", "b"]).await?;
    bucket.store.reject_commits(&manifest_object_key("a"))?;

    let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    assert_eq!(report.prune_failed, vec!["a".to_owned()]);
    assert_eq!(report.pruned, vec![("b".to_owned(), 1)]);
    assert_eq!(
        bucket.blob_keys().await?,
        vec![blob_key(b"a")],
        "a's trash entry still protects its blob"
    );
    assert_eq!(report.deleted, 1);
    Ok(())
}

#[tokio::test]
async fn candidates_are_deleted_in_batches_with_a_lease_check_each() -> TestResult {
    let bucket = Bucket::new();
    let orphans = put_old(&bucket, &FIVE).await?;
    let checks = Arc::new(AtomicUsize::new(0));
    for _ in 0..4 {
        let checks = Arc::clone(&checks);
        bucket.store.on(
            Event::HeadLease,
            hook! { checks.fetch_add(1, Ordering::SeqCst); },
        )?;
    }

    let report = run(&bucket, &options(2)).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    assert_eq!(
        (report.deleted, bucket.store.delete_calls()),
        (5, 3),
        "batches of two"
    );
    assert_eq!(
        checks.load(Ordering::SeqCst),
        3,
        "one lease check per batch"
    );
    let mut deleted = bucket.store.deleted()?;
    deleted.sort();
    assert_eq!(deleted, orphans);
    assert!(
        bucket.blob_keys().await?.is_empty(),
        "every orphan is deleted"
    );
    assert_released(&bucket, Some(T0), "completed").await
}

// ---------------------------------------------------------------------------------------------
// What blocks deletion

#[tokio::test]
async fn permanent_blocks_delete_nothing_but_record_the_completion() -> TestResult {
    for odd in ["unknown key", "bad manifest"] {
        let bucket = Bucket::new();
        let orphans = put_old(&bucket, &["orphan"]).await?;
        let block = if odd == "unknown key" {
            bucket.put_raw("vaults/a/notes.txt", b"?").await?;
            GcBlock::UnknownKey("vaults/a/notes.txt".to_owned())
        } else {
            bucket
                .put_raw(&manifest_object_key("c"), b"not a manifest")
                .await?;
            GcBlock::UnreadableManifest {
                vault_id: "c".to_owned(),
                transient: false,
            }
        };

        let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
        assert_eq!(
            report.outcome,
            GcOutcome::DeletionBlocked(vec![block]),
            "{odd}"
        );
        assert_eq!(bucket.blob_keys().await?, orphans, "{odd}");
        assert_eq!(bucket.store.delete_calls(), 0, "{odd}");
        assert_released(&bucket, Some(T0), odd).await?;
    }
    Ok(())
}

#[tokio::test]
async fn an_unreadable_manifest_protects_its_blobs() -> TestResult {
    for fail in [Fail::NotFound, Fail::Other, Fail::Transient] {
        let bucket = Bucket::new();
        bucket
            .put_manifest(
                "d",
                &manifest(vec![file("d.txt", b"d")], vec![], T0 - OLD_MS),
            )
            .await?;
        let blobs = put_old(&bucket, &["d", "orphan"]).await?;
        // Taken as an empty manifest, d's blob would look orphaned.
        bucket.store.fail_get(&manifest_object_key("d"), fail)?;

        let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
        assert_eq!(
            report.outcome,
            GcOutcome::DeletionBlocked(vec![GcBlock::UnreadableManifest {
                vault_id: "d".to_owned(),
                transient: true
            }]),
            "{fail:?}"
        );
        assert_eq!(bucket.blob_keys().await?, blobs, "{fail:?}");
        assert_eq!(bucket.store.delete_calls(), 0, "{fail:?}");
        assert_released(&bucket, None, &format!("{fail:?}")).await?;
    }
    Ok(())
}

#[tokio::test]
async fn blocks_found_when_listing_again_stop_deletion() -> TestResult {
    // Transient: the manifest read fine the first time but not the second.
    for fail in [Fail::NotFound, Fail::Other] {
        let bucket = Bucket::new();
        bucket
            .put_manifest(
                "d",
                &manifest(vec![file("d.txt", b"d")], vec![], T0 - OLD_MS),
            )
            .await?;
        let blobs = put_old(&bucket, &["d", "orphan"]).await?;
        let store = Arc::clone(&bucket.store);
        let key = manifest_object_key("d");
        bucket.store.on(
            Event::ListVaults(2),
            hook! { store.fail_get(&key, fail).expect("the failure"); },
        )?;

        let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
        assert_eq!(
            report.outcome,
            GcOutcome::DeletionBlocked(vec![GcBlock::UnreadableManifest {
                vault_id: "d".to_owned(),
                transient: true
            }]),
            "{fail:?}"
        );
        assert_eq!(bucket.blob_keys().await?, blobs, "{fail:?}");
        assert_released(&bucket, None, &format!("{fail:?}")).await?;
    }

    // Permanent: an unknown key appears under vaults/.
    let bucket = Bucket::new();
    let orphans = put_old(&bucket, &["orphan"]).await?;
    let memory = Arc::clone(&bucket.memory);
    bucket.store.on(
        Event::ListVaults(2),
        hook! { put_now(&memory, "vaults/x/junk", b"?").await.expect("the junk"); },
    )?;
    let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(
        report.outcome,
        GcOutcome::DeletionBlocked(vec![GcBlock::UnknownKey("vaults/x/junk".to_owned())])
    );
    assert_eq!(bucket.blob_keys().await?, orphans);
    assert_released(&bucket, Some(T0), "permanent").await
}

// ---------------------------------------------------------------------------------------------
// Races with other devices

#[tokio::test]
async fn manifests_written_during_the_run_protect_their_blobs() -> TestResult {
    let bucket = Bucket::new();
    bucket
        .put_manifest("a", &manifest(vec![], vec![], T0 - DAY_MS))
        .await?;
    put_old(&bucket, &["new-vault", "new-entry", "orphan"]).await?;
    // Before the second listing a new vault appears and vault a gains an entry. Both point at
    // blobs that looked orphaned when the run started.
    let new_vault = encode(&manifest(vec![file("n.txt", b"new-vault")], vec![], T0))?;
    let changed = encode(&manifest(vec![file("e.txt", b"new-entry")], vec![], T0))?;
    let memory = Arc::clone(&bucket.memory);
    bucket.store.on(
        Event::ListVaults(2),
        hook! {
            put_now(&memory, &manifest_object_key("n"), &new_vault).await.expect("vault n");
            put_now(&memory, &manifest_object_key("a"), &changed).await.expect("vault a");
        },
    )?;

    let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    assert_eq!(report.manifests, 2, "the listing the deletion used");
    let mut kept = vec![blob_key(b"new-entry"), blob_key(b"new-vault")];
    kept.sort();
    assert_eq!(bucket.blob_keys().await?, kept);
    assert_eq!(report.deleted, 1, "the real orphan");
    Ok(())
}

#[tokio::test]
async fn a_blob_uploaded_again_after_the_listing_is_kept() -> TestResult {
    let bucket = Bucket::new();
    put_old(&bucket, &["again", "gone"]).await?;
    // Another device uploads the same content again: a re-PUT refreshes its date.
    let memory = Arc::clone(&bucket.memory);
    let remote = Arc::clone(&bucket.remote);
    bucket.store.on(
        Event::ListedBlobs,
        hook! {
            remote.fetch_add(SECOND_MS, Ordering::SeqCst);
            put_now(&memory, &blob_key(b"again"), b"again").await.expect("upload");
        },
    )?;

    let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    assert_eq!(report.deletable, 2, "both looked orphaned in the listing");
    assert_eq!((report.deleted, report.deleted_bytes), (1, 4));
    assert_eq!(bucket.blob_keys().await?, vec![blob_key(b"again")]);
    Ok(())
}

#[tokio::test]
async fn candidates_gone_or_undated_when_checked_are_neither_deleted_nor_counted() -> TestResult {
    let bucket = Bucket::new();
    put_old(&bucket, &["vanished", "undated", "plain"]).await?;
    let memory = Arc::clone(&bucket.memory);
    let remote = Arc::clone(&bucket.remote);
    bucket.store.on(
        Event::ListedBlobs,
        hook! {
            memory.delete_batch(&[blob_key(b"vanished")]).await.expect("vanish");
            remote.store(0, Ordering::SeqCst);
            put_now(&memory, &blob_key(b"undated"), b"undated").await.expect("undate");
            remote.store(T0, Ordering::SeqCst);
        },
    )?;

    let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    assert_eq!(report.deletable, 3);
    assert_eq!((report.deleted, report.deleted_bytes), (1, 5));
    assert_eq!(
        bucket.store.deleted()?,
        vec![blob_key(b"plain")],
        "only checked candidates reach the delete"
    );
    assert_eq!(bucket.blob_keys().await?, vec![blob_key(b"undated")]);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Stopping: nothing is deleted after a stop

#[tokio::test]
async fn a_lease_taken_over_stops_deletion_and_is_left_alone() -> TestResult {
    // Taken over before the first batch, and between the first and the second batch.
    for (event, deleted) in [(Event::HeadLease, 0), (Event::Delete, 2)] {
        let bucket = Bucket::new();
        put_old(&bucket, &FIVE).await?;
        let theirs = serde_json::to_vec(&lease("running", "pc-b", T0, None))?;
        let written = theirs.clone();
        let memory = Arc::clone(&bucket.memory);
        bucket.store.on(
            event.clone(),
            hook! { put_now(&memory, LEASE_KEY, &written).await.expect("take over"); },
        )?;

        let report = run(&bucket, &options(2)).await?;
        assert_eq!(
            report.outcome,
            GcOutcome::Stopped(GcStop::LeaseLost),
            "{event:?}"
        );
        assert_eq!(report.deleted, deleted, "{event:?}");
        assert_eq!(bucket.blob_keys().await?.len(), 5 - deleted, "{event:?}");
        assert_eq!(
            bucket.raw(LEASE_KEY).await?.map(|(_, bytes)| bytes),
            Some(theirs),
            "{event:?}: their lease stands"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_lease_running_short_stops_before_deleting() -> TestResult {
    // Before the first batch: 56 of 60 minutes are gone, less than the 5-minute margin is left.
    let bucket = Bucket::new();
    put_old(&bucket, &["o1", "o2"]).await?;
    bucket
        .put_lease(&lease(
            "idle",
            "pc-b",
            T0 - 3 * DAY_MS,
            Some((T0 - 2 * DAY_MS, "pc-b")),
        ))
        .await?;
    let local = Arc::clone(&bucket.local);
    bucket
        .store
        .on(Event::ListedBlobs, hook! { local.advance(56 * 60_000); })?;
    let report = bucket.run("pc-a", GcTrigger::Forced).await?;
    assert_eq!(report.outcome, GcOutcome::Stopped(GcStop::LeaseExpiring));
    assert_eq!(bucket.store.delete_calls(), 0);
    assert_released(
        &bucket,
        Some(T0 - 2 * DAY_MS),
        "the previous completion stays",
    )
    .await?;

    // Right before deleting: the candidate checks used up the rest (inside the batch limit).
    let bucket = Bucket::new();
    put_old(&bucket, &["o1", "o2"]).await?;
    let mut five_minute_batches = GcOptions::new("pc-a");
    five_minute_batches.batch_limit_ms = 5 * MINUTE_MS;
    let local = Arc::clone(&bucket.local);
    bucket
        .store
        .on(Event::ListedBlobs, hook! { local.advance(52 * 60_000); })?;
    let local = Arc::clone(&bucket.local);
    bucket
        .store
        .on(Event::HeadBlob, hook! { local.advance(4 * 60_000); })?;
    let report = run(&bucket, &five_minute_batches).await?;
    assert_eq!(report.outcome, GcOutcome::Stopped(GcStop::LeaseExpiring));
    assert_eq!(bucket.store.delete_calls(), 0);
    assert_released(&bucket, None, "checked again before deleting").await
}

/// A case of the clock jump test: its name, wall clock jumps at points of the run, and how many
/// blobs are deleted before the run stops.
type JumpCase = (&'static str, Vec<(Event, i64)>, usize);

#[tokio::test]
async fn a_clock_jump_stops_deletion() -> TestResult {
    let cases: [JumpCase; 5] = [
        (
            "sleep before the first batch",
            vec![(Event::ListedBlobs, 2 * HOUR_MS)],
            0,
        ),
        (
            "jump while checking candidates",
            vec![(Event::HeadBlob, 31 * SECOND_MS)],
            0,
        ),
        (
            "clock set back",
            vec![(Event::HeadBlob, -31 * SECOND_MS)],
            0,
        ),
        (
            // The run drifts 11 s in all; the batch alone jumps 31 s.
            "jump inside a batch only",
            vec![
                (Event::ListedBlobs, -20 * SECOND_MS),
                (Event::HeadBlob, 31 * SECOND_MS),
            ],
            0,
        ),
        (
            "sleep between batches",
            vec![(Event::Delete, 2 * HOUR_MS)],
            2,
        ),
    ];
    for (name, jumps, deleted) in cases {
        let bucket = Bucket::new();
        put_old(&bucket, &FIVE).await?;
        for (event, ms) in jumps {
            let local = Arc::clone(&bucket.local);
            bucket.store.on(event, hook! { local.jump_wall(ms); })?;
        }
        let report = run(&bucket, &options(2)).await?;
        assert_eq!(
            report.outcome,
            GcOutcome::Stopped(GcStop::ClockJump),
            "{name}"
        );
        assert_eq!(report.deleted, deleted, "{name}");
        assert_eq!(bucket.blob_keys().await?.len(), 5 - deleted, "{name}");
        assert_released(&bucket, None, name).await?;
    }

    // Drift inside the tolerance is fine.
    let bucket = Bucket::new();
    put_old(&bucket, &FIVE).await?;
    let local = Arc::clone(&bucket.local);
    bucket
        .store
        .on(Event::HeadBlob, hook! { local.jump_wall(29 * SECOND_MS); })?;
    let report = run(&bucket, &options(2)).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    assert_eq!(report.deleted, 5);
    Ok(())
}

#[tokio::test]
async fn a_slow_batch_stops_before_deleting() -> TestResult {
    // A slow candidate check, and a slow lease check: the batch clock starts before the lease.
    for event in [Event::HeadBlob, Event::HeadLease] {
        let bucket = Bucket::new();
        let orphans = put_old(&bucket, &["o1", "o2"]).await?;
        let local = Arc::clone(&bucket.local);
        bucket
            .store
            .on(event.clone(), hook! { local.advance(61_000); })?;
        let report = bucket.run("pc-a", GcTrigger::Forced).await?;
        assert_eq!(
            report.outcome,
            GcOutcome::Stopped(GcStop::BatchTooSlow),
            "{event:?}"
        );
        assert_eq!(bucket.blob_keys().await?, orphans, "{event:?}");
        assert_released(&bucket, None, &format!("{event:?}")).await?;
    }
    Ok(())
}

#[tokio::test]
async fn cancelling_lets_the_batch_being_deleted_finish() -> TestResult {
    let bucket = Bucket::new();
    put_old(&bucket, &FIVE).await?;
    let engine = bucket.engine()?;
    let control = bucket.control();
    let token = control.cancel.clone();
    bucket.store.on(Event::Delete, hook! { token.cancel(); })?;

    let report = engine
        .run_gc(&options(2), GcTrigger::Forced, GcMode::Run, &control)
        .await?;
    assert_eq!(report.outcome, GcOutcome::Stopped(GcStop::Cancelled));
    assert_eq!(
        (report.deleted, bucket.store.delete_calls()),
        (2, 1),
        "the batch in flight is not cut, the next one never starts"
    );
    assert_eq!(bucket.blob_keys().await?.len(), 3);
    assert_released(&bucket, None, "cancelled").await
}

#[tokio::test]
async fn cancelling_while_checking_candidates_deletes_nothing() -> TestResult {
    let bucket = Bucket::new();
    let orphans = put_old(&bucket, &["o1", "o2"]).await?;
    let engine = bucket.engine()?;
    let control = bucket.control();
    let token = control.cancel.clone();
    bucket
        .store
        .on(Event::HeadBlob, hook! { token.cancel(); })?;

    let report = engine
        .run_gc(&options(2), GcTrigger::Forced, GcMode::Run, &control)
        .await?;
    assert_eq!(report.outcome, GcOutcome::Stopped(GcStop::Cancelled));
    assert_eq!(bucket.store.delete_calls(), 0);
    assert_eq!(bucket.blob_keys().await?, orphans);
    assert_released(&bucket, None, "cancelled").await
}

// ---------------------------------------------------------------------------------------------
// Errors

#[tokio::test]
async fn a_failed_delete_ends_the_run_with_an_error() -> TestResult {
    let bucket = Bucket::new();
    put_old(&bucket, &FIVE).await?;
    bucket.store.fail_next_delete(1)?;

    let result = run(&bucket, &options(2)).await;
    assert!(matches!(result, Err(GcError::Storage(_))), "{result:?}");
    assert_eq!(bucket.store.delete_calls(), 1, "no batch after the failure");
    assert_eq!(
        bucket.blob_keys().await?.len(),
        4,
        "the key deleted before the failure stays deleted"
    );
    assert_released(&bucket, None, "error").await
}

#[tokio::test]
async fn a_failed_candidate_check_ends_the_run_without_deleting() -> TestResult {
    let bucket = Bucket::new();
    let orphans = put_old(&bucket, &["o1", "o2"]).await?;
    bucket.store.fail_blob_heads(Fail::Other)?;

    let result = bucket.run("pc-a", GcTrigger::Forced).await;
    assert!(matches!(result, Err(GcError::Storage(_))), "{result:?}");
    assert_eq!(bucket.store.delete_calls(), 0);
    assert_eq!(bucket.blob_keys().await?, orphans);
    assert_released(&bucket, None, "error").await
}

// ---------------------------------------------------------------------------------------------
// The dry run

#[tokio::test]
async fn a_dry_run_changes_nothing_but_the_probe() -> TestResult {
    let bucket = Bucket::new();
    bucket
        .put_manifest(
            "a",
            &manifest(
                vec![file("live.txt", b"live")],
                vec![trashed_days_ago("expired", 40)],
                T0 - DAY_MS,
            ),
        )
        .await?;
    put_old(&bucket, &["live", "expired", "o1", "o2"]).await?;
    // Another device's run holds the lease and the cooldown is on: a dry run needs neither.
    bucket
        .put_lease(&lease(
            "running",
            "pc-b",
            T0 - MINUTE_MS,
            Some((T0 - HOUR_MS, "pc-b")),
        ))
        .await?;
    let manifest_before = bucket.raw(&manifest_object_key("a")).await?;
    let lease_before = bucket.raw(LEASE_KEY).await?;
    let blobs_before = bucket.blob_keys().await?;

    let report = dry_run(&bucket).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    assert_eq!(
        report.pruned,
        vec![("a".to_owned(), 1)],
        "what a run would prune"
    );
    assert_eq!(report.blobs_listed, 4);
    assert_eq!(
        (report.deletable, report.deletable_bytes),
        (2, 4),
        "o1 and o2: the expired entry still protects its blob until it is pruned"
    );
    assert_eq!((report.deleted, report.deleted_bytes), (0, 0));
    assert_eq!(
        bucket.raw(&manifest_object_key("a")).await?,
        manifest_before
    );
    assert_eq!(bucket.raw(LEASE_KEY).await?, lease_before);
    assert_eq!(bucket.blob_keys().await?, blobs_before);
    assert_eq!(bucket.store.delete_calls(), 0);
    assert_eq!(bucket.store.conditional_puts(&manifest_object_key("a"))?, 0);
    assert_eq!(
        bucket.memory.list("gc/").await?.len(),
        2,
        "the lease and the probe"
    );
    Ok(())
}

#[tokio::test]
async fn a_blocked_dry_run_counts_no_blobs() -> TestResult {
    let bucket = Bucket::new();
    bucket.put_raw("vaults/a/notes.txt", b"?").await?;
    put_old(&bucket, &["o1"]).await?;

    let report = dry_run(&bucket).await?;
    assert_eq!(
        report.outcome,
        GcOutcome::DeletionBlocked(vec![GcBlock::UnknownKey("vaults/a/notes.txt".to_owned())])
    );
    assert_eq!(
        (
            report.blobs_listed,
            report.deletable,
            report.deletable_bytes
        ),
        (0, 0, 0)
    );
    assert_eq!(bucket.lease().await?, None, "no lease in a dry run");
    Ok(())
}
