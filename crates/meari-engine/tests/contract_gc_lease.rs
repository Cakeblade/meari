//! Contract tests for the first half of a GC run (docs/modules/daemon/interface.md §8,
//! docs/data-spec.md §4 ③, docs/plans/M5.md "M5-d 설계", d-01): the remote clock probe, the
//! lease, listing and reading manifests, pruning expired trash, what blocks deletion, and when a
//! run records its completion. Blobs here stay inside the grace period, so nothing is deleted
//! even once the run deletes blobs (d-02).
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(
    dead_code,
    reason = "The shared GC support also serves the deletion tests"
)]
mod gc_support;

use futures_util::FutureExt as _;
use gc_support::{
    Bucket, DAY_MS, Event, Fail, HOUR_MS, LEASE_KEY, MINUTE_MS, T0, TestResult, file, lease,
    manifest, trashed,
};
use meari_core::model::manifest_object_key;
use meari_engine::gc::{GcBlock, GcError, GcMode, GcOptions, GcOutcome, GcSkip, GcTrigger};
use serde_json::{Value, json};

/// A trash entry this many days old at `T0`.
fn trashed_days_ago(name: &str, days: i64) -> meari_core::model::TrashEntry {
    trashed(name, name.as_bytes(), T0 - days * DAY_MS)
}

/// The blob of every trash entry and file named here, dated now (inside the grace period).
async fn put_blobs(bucket: &Bucket, names: &[&str]) -> TestResult {
    for name in names {
        bucket.put_blob(name.as_bytes()).await?;
    }
    Ok(())
}

fn field<'a>(lease: &'a Value, name: &str) -> &'a Value {
    lease.get(name).unwrap_or(&Value::Null)
}

// ---------------------------------------------------------------------------------------------
// The lease

#[tokio::test]
async fn a_live_lease_of_another_device_is_left_alone() -> TestResult {
    let bucket = Bucket::new();
    bucket
        .put_lease(&lease("running", "pc-b", T0 - 10 * MINUTE_MS, None))
        .await?;
    let before = bucket.raw(LEASE_KEY).await?;
    let report = bucket.run("pc-a", GcTrigger::Forced).await?;
    assert_eq!(
        report.outcome,
        GcOutcome::Skipped(GcSkip::LeaseHeld {
            holder: "pc-b".to_owned()
        })
    );
    assert_eq!(
        bucket.raw(LEASE_KEY).await?,
        before,
        "the lease is untouched"
    );
    Ok(())
}

#[tokio::test]
async fn an_expired_or_idle_lease_is_taken_over() -> TestResult {
    // Expired: running, but acquired two hours ago with a one-hour duration.
    let expired = Bucket::new();
    expired
        .put_lease(&lease("running", "pc-b", T0 - 2 * HOUR_MS, None))
        .await?;
    let report = expired.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    assert_eq!(report.remote_now_ms, Some(T0));

    // Idle counts as free even while its time has not run out.
    let idle = Bucket::new();
    idle.put_lease(&lease("idle", "pc-b", T0 - MINUTE_MS, None))
        .await?;
    let report = idle.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);

    for bucket in [&expired, &idle] {
        let after = bucket.lease().await?.ok_or("the lease stays")?;
        assert_eq!(field(&after, "format"), &json!(1));
        assert_eq!(field(&after, "state"), &json!("idle"));
        assert_eq!(field(&after, "holder"), &json!("pc-a"));
        assert_eq!(field(&after, "last_completed_at_ms"), &json!(T0));
        assert_eq!(field(&after, "last_completed_by"), &json!("pc-a"));
    }
    Ok(())
}

#[tokio::test]
async fn a_first_run_creates_the_lease() -> TestResult {
    let bucket = Bucket::new();
    let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    let created = bucket.lease().await?.ok_or("a lease now")?;
    assert_eq!(field(&created, "state"), &json!("idle"));
    assert_eq!(field(&created, "last_completed_at_ms"), &json!(T0));
    assert_eq!(
        field(&created, "acquired_at_ms"),
        &json!(T0),
        "lease times are remote times"
    );
    assert_eq!(field(&created, "duration_ms"), &json!(HOUR_MS));
    Ok(())
}

#[tokio::test]
async fn scheduled_runs_wait_for_the_cooldown_and_forced_runs_do_not() -> TestResult {
    let bucket = Bucket::new();
    bucket
        .put_lease(&lease(
            "idle",
            "pc-b",
            T0 - 2 * HOUR_MS,
            Some((T0 - HOUR_MS, "pc-b")),
        ))
        .await?;
    let before = bucket.raw(LEASE_KEY).await?;
    let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(
        report.outcome,
        GcOutcome::Skipped(GcSkip::Cooldown {
            last_completed_at_ms: T0 - HOUR_MS
        })
    );
    assert_eq!(bucket.raw(LEASE_KEY).await?, before);

    let report = bucket.run("pc-a", GcTrigger::Forced).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    let after = bucket.lease().await?.ok_or("lease")?;
    assert_eq!(field(&after, "last_completed_at_ms"), &json!(T0));
    assert_eq!(field(&after, "last_completed_by"), &json!("pc-a"));

    // Without a completion yet, a scheduled run goes ahead at once.
    let fresh = Bucket::new();
    fresh
        .put_lease(&lease("idle", "pc-b", T0 - MINUTE_MS, None))
        .await?;
    let report = fresh.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    Ok(())
}

#[tokio::test]
async fn an_unknown_lease_is_left_untouched() -> TestResult {
    let mut padded = lease("idle", "pc-b", T0 - 2 * HOUR_MS, None);
    if let Some(object) = padded.as_object_mut() {
        object.insert("holder".to_owned(), json!("x".repeat(66 * 1024)));
    }
    let mut variants: Vec<Vec<u8>> = vec![b"not json".to_vec(), serde_json::to_vec(&padded)?];
    for (name, value) in [
        ("format", json!(2)),
        ("format", json!(0)),
        ("state", json!("paused")),
        ("duration_ms", json!(0)),
    ] {
        let mut changed = lease("idle", "pc-b", T0 - 2 * HOUR_MS, None);
        if let Some(object) = changed.as_object_mut() {
            object.insert(name.to_owned(), value);
        }
        variants.push(serde_json::to_vec(&changed)?);
    }
    for bytes in variants {
        let bucket = Bucket::new();
        bucket.put_raw(LEASE_KEY, &bytes).await?;
        let before = bucket.raw(LEASE_KEY).await?;
        let report = bucket.run("pc-a", GcTrigger::Forced).await?;
        assert_eq!(
            report.outcome,
            GcOutcome::Skipped(GcSkip::UnknownLease),
            "{}",
            String::from_utf8_lossy(bytes.get(..80).unwrap_or(&bytes))
        );
        assert_eq!(bucket.raw(LEASE_KEY).await?, before, "never overwritten");
    }
    Ok(())
}

#[tokio::test]
async fn two_runs_at_once_take_the_lease_once() -> TestResult {
    let bucket = Bucket::new();
    let first = bucket.engine()?;
    let second = bucket.engine()?;
    let options = GcOptions::new("pc-a");
    let other = GcOptions::new("pc-b");
    let (control_a, control_b) = (bucket.control(), bucket.control());
    let (a, b) = tokio::join!(
        first.run_gc(&options, GcTrigger::Scheduled, GcMode::Run, &control_a),
        second.run_gc(&other, GcTrigger::Scheduled, GcMode::Run, &control_b),
    );
    let outcomes = [a?.outcome, b?.outcome];
    let completed = outcomes
        .iter()
        .filter(|outcome| **outcome == GcOutcome::Completed)
        .count();
    assert_eq!(completed, 1, "{outcomes:?}");
    assert!(
        outcomes.iter().all(|outcome| matches!(
            outcome,
            GcOutcome::Completed
                | GcOutcome::Skipped(
                    GcSkip::LeaseContended | GcSkip::LeaseHeld { .. } | GcSkip::Cooldown { .. }
                )
        )),
        "{outcomes:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The remote clock

#[tokio::test]
async fn trash_expires_by_the_remote_clock_not_the_local_one() -> TestResult {
    let bucket = Bucket::new();
    bucket
        .put_manifest(
            "a",
            &manifest(vec![], vec![trashed_days_ago("old", 29)], T0 - DAY_MS),
        )
        .await?;
    put_blobs(&bucket, &["old"]).await?;
    // The local clock runs forty days ahead; the remote clock decides.
    bucket.local.set_wall(T0 + 40 * DAY_MS);
    let before = bucket.manifest("a").await?;
    let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    assert!(report.pruned.is_empty(), "29 days is not expired");
    assert_eq!(bucket.manifest("a").await?, before);

    bucket.advance_remote(2 * DAY_MS);
    let report = bucket.run("pc-a", GcTrigger::Forced).await?;
    assert_eq!(report.pruned, vec![("a".to_owned(), 1)]);
    Ok(())
}

#[tokio::test]
async fn an_undated_probe_stops_the_run() -> TestResult {
    let bucket = Bucket::new();
    bucket.set_remote(0);
    let result = bucket.run("pc-a", GcTrigger::Forced).await;
    assert!(matches!(result, Err(GcError::ProbeUndated)), "{result:?}");
    assert_eq!(
        bucket.lease().await?,
        None,
        "no lease without a remote time"
    );
    Ok(())
}

#[tokio::test]
async fn options_and_the_device_name_are_checked() -> TestResult {
    let bucket = Bucket::new();
    let mut cases: Vec<GcOptions> = Vec::new();
    let mut add = |change: &dyn Fn(&mut GcOptions)| {
        let mut options = GcOptions::new("pc-a");
        change(&mut options);
        cases.push(options);
    };
    add(&|options| options.grace_ms = 59_999);
    add(&|options| options.retention_ms = -1);
    add(&|options| options.cooldown_ms = -1);
    add(&|options| options.lease_margin_ms = options.lease_ms);
    add(&|options| options.batch_limit_ms = options.lease_margin_ms + 1);
    add(&|options| options.batch_limit_ms = 0);
    add(&|options| options.batch_size = 0);
    add(&|options| options.head_concurrency = 0);
    add(&|options| options.clock_tolerance_ms = -1);
    for options in &cases {
        let result = bucket
            .run_with(options, GcTrigger::Forced, GcMode::Run)
            .await;
        assert!(
            matches!(result, Err(GcError::InvalidOptions(_))),
            "{options:?}: {result:?}"
        );
    }
    let result = bucket
        .run_with(&GcOptions::new("a/b"), GcTrigger::Forced, GcMode::Run)
        .await;
    assert!(
        matches!(result, Err(GcError::InvalidDeviceName { .. })),
        "{result:?}"
    );
    assert_eq!(bucket.lease().await?, None, "nothing written");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Pruning

#[tokio::test]
async fn expired_trash_is_pruned_with_one_commit_per_vault() -> TestResult {
    let bucket = Bucket::new();
    bucket
        .put_manifest(
            "a",
            &manifest(
                vec![file("keep.txt", b"keep")],
                vec![
                    trashed_days_ago("x", 31),
                    trashed_days_ago("y", 2),
                    trashed_days_ago("w", 30),
                ],
                T0 - DAY_MS,
            ),
        )
        .await?;
    // Vault b was last written a little after the remote clock: the commit still moves forward.
    bucket
        .put_manifest(
            "b",
            &manifest(vec![], vec![trashed_days_ago("z", 40)], T0 + 5_000),
        )
        .await?;
    bucket
        .put_manifest(
            "c",
            &manifest(vec![], vec![trashed_days_ago("v", 1)], T0 - DAY_MS),
        )
        .await?;
    put_blobs(&bucket, &["keep", "x", "y", "w", "z", "v"]).await?;
    let untouched = bucket.raw(&manifest_object_key("c")).await?;

    let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    assert_eq!(report.manifests, 3);
    assert_eq!(
        report.pruned,
        vec![("a".to_owned(), 2), ("b".to_owned(), 1)]
    );
    assert!(report.prune_failed.is_empty(), "every vault was pruned");

    let (_, a) = bucket.manifest("a").await?.ok_or("a")?;
    assert_eq!(
        a.entries,
        vec![file("keep.txt", b"keep")],
        "entries untouched"
    );
    assert_eq!(
        a.trash,
        vec![trashed_days_ago("y", 2)],
        "30 days is the boundary"
    );
    assert_eq!(a.updated_at_ms, T0, "the remote time");
    assert_eq!(a.writer_device, "pc-a");
    let (_, b) = bucket.manifest("b").await?.ok_or("b")?;
    assert!(b.trash.is_empty(), "z was 40 days old");
    assert_eq!(b.updated_at_ms, T0 + 5_001, "still later than before");
    assert_eq!(
        bucket.raw(&manifest_object_key("c")).await?,
        untouched,
        "nothing expired in c"
    );
    Ok(())
}

#[tokio::test]
async fn a_vault_that_keeps_losing_the_race_is_not_pruned() -> TestResult {
    let bucket = Bucket::new();
    for vault in ["a", "b"] {
        bucket
            .put_manifest(
                vault,
                &manifest(vec![], vec![trashed_days_ago(vault, 40)], T0 - DAY_MS),
            )
            .await?;
    }
    put_blobs(&bucket, &["a", "b"]).await?;
    let a_key = manifest_object_key("a");
    bucket.store.reject_commits(&a_key)?;
    let before = bucket.manifest("a").await?;

    let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    assert_eq!(report.prune_failed, vec!["a".to_owned()]);
    assert_eq!(report.pruned, vec![("b".to_owned(), 1)]);
    assert_eq!(bucket.store.conditional_puts(&a_key)?, 3, "three attempts");
    assert_eq!(bucket.manifest("a").await?, before);
    Ok(())
}

#[tokio::test]
async fn a_lost_commit_reply_counts_as_pruned() -> TestResult {
    let bucket = Bucket::new();
    bucket
        .put_manifest(
            "a",
            &manifest(vec![], vec![trashed_days_ago("x", 40)], T0 - DAY_MS),
        )
        .await?;
    put_blobs(&bucket, &["x"]).await?;
    let a_key = manifest_object_key("a");
    bucket.store.lose_reply_once(&a_key)?;

    let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(report.pruned, vec![("a".to_owned(), 1)]);
    assert_eq!(
        bucket.store.conditional_puts(&a_key)?,
        1,
        "re-read, not re-written"
    );
    let (_, a) = bucket.manifest("a").await?.ok_or("a")?;
    assert!(a.trash.is_empty(), "x was pruned once");
    Ok(())
}

#[tokio::test]
async fn a_retry_that_finds_nothing_left_writes_nothing() -> TestResult {
    let bucket = Bucket::new();
    let original = manifest(vec![], vec![trashed_days_ago("x", 40)], T0 - DAY_MS);
    bucket.put_manifest("a", &original).await?;
    put_blobs(&bucket, &["x"]).await?;
    let a_key = manifest_object_key("a");
    // Another device empties the trash first, so the commit gets a 412.
    let mut emptied = original;
    emptied.trash.clear();
    emptied.updated_at_ms = T0 - DAY_MS + 1;
    let memory = std::sync::Arc::clone(&bucket.memory);
    let bytes = {
        use meari_core::storage::ManifestCodec as _;
        meari_storage::codec::EnvelopeManifestCodec::default().encode(&emptied)?
    };
    let key = a_key.clone();
    bucket.store.on(
        Event::ConditionalPut(a_key.clone()),
        Box::new(move || {
            async move {
                use meari_core::storage::{ObjectStore as _, WriteCondition};
                let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                memory
                    .put_stream(
                        &key,
                        Box::pin(std::io::Cursor::new(bytes)),
                        len,
                        WriteCondition::Unconditional,
                    )
                    .await
                    .expect("the competing commit");
            }
            .boxed()
        }),
    )?;

    let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    assert!(report.pruned.is_empty(), "nothing left to prune");
    assert_eq!(
        bucket.store.conditional_puts(&a_key)?,
        1,
        "no empty commit after the retry"
    );
    let (_, a) = bucket.manifest("a").await?.ok_or("a")?;
    assert_eq!(a.writer_device, "seed", "the other device's commit stands");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// What blocks deletion, and the completion record

#[tokio::test]
async fn permanent_blocks_still_prune_and_record_the_completion() -> TestResult {
    // An unknown key under vaults/ and a manifest that does not decode.
    let bucket = Bucket::new();
    bucket
        .put_manifest(
            "b",
            &manifest(vec![], vec![trashed_days_ago("x", 40)], T0 - DAY_MS),
        )
        .await?;
    put_blobs(&bucket, &["x"]).await?;
    bucket
        .put_raw("vaults/a/notes.txt", b"not a manifest key")
        .await?;
    bucket
        .put_raw(&manifest_object_key("c"), b"not a manifest")
        .await?;

    let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(
        report.outcome,
        GcOutcome::DeletionBlocked(vec![
            GcBlock::UnknownKey("vaults/a/notes.txt".to_owned()),
            GcBlock::UnreadableManifest {
                vault_id: "c".to_owned(),
                transient: false
            },
        ])
    );
    assert_eq!(
        report.pruned,
        vec![("b".to_owned(), 1)],
        "readable manifests are still pruned"
    );
    let after = bucket.lease().await?.ok_or("lease")?;
    assert_eq!(field(&after, "state"), &json!("idle"));
    assert_eq!(
        field(&after, "last_completed_at_ms"),
        &json!(T0),
        "a person must fix these; once a day is enough"
    );
    Ok(())
}

#[tokio::test]
async fn transient_blocks_keep_the_previous_completion() -> TestResult {
    for fail in [Fail::Other, Fail::Transient, Fail::NotFound] {
        let bucket = Bucket::new();
        bucket
            .put_lease(&lease(
                "idle",
                "pc-b",
                T0 - 3 * DAY_MS,
                Some((T0 - 2 * DAY_MS, "pc-b")),
            ))
            .await?;
        bucket
            .put_manifest("d", &manifest(vec![file("f", b"f")], vec![], T0 - DAY_MS))
            .await?;
        put_blobs(&bucket, &["f"]).await?;
        // A listed manifest that cannot be read is never taken as an empty one.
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
        let after = bucket.lease().await?.ok_or("lease")?;
        assert_eq!(field(&after, "state"), &json!("idle"), "{fail:?}");
        assert_eq!(
            field(&after, "last_completed_at_ms"),
            &json!(T0 - 2 * DAY_MS),
            "{fail:?}: the previous completion is kept"
        );
        assert_eq!(
            field(&after, "last_completed_by"),
            &json!("pc-b"),
            "{fail:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_manifest_gone_during_a_prune_retry_blocks_deletion() -> TestResult {
    // User memo: a re-read after a 412 that finds no manifest is a transient block too.
    let bucket = Bucket::new();
    bucket
        .put_manifest(
            "a",
            &manifest(vec![], vec![trashed_days_ago("x", 40)], T0 - DAY_MS),
        )
        .await?;
    put_blobs(&bucket, &["x"]).await?;
    let a_key = manifest_object_key("a");
    let memory = std::sync::Arc::clone(&bucket.memory);
    let key = a_key.clone();
    bucket.store.on(
        Event::ConditionalPut(a_key),
        Box::new(move || {
            async move {
                use meari_core::storage::ObjectStore as _;
                memory
                    .delete_batch(&[key])
                    .await
                    .expect("the manifest disappears");
            }
            .boxed()
        }),
    )?;

    let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(
        report.outcome,
        GcOutcome::DeletionBlocked(vec![GcBlock::UnreadableManifest {
            vault_id: "a".to_owned(),
            transient: true
        }])
    );
    assert!(report.pruned.is_empty(), "vault a is gone, not pruned");
    let after = bucket.lease().await?.ok_or("lease")?;
    assert_eq!(
        field(&after, "last_completed_at_ms"),
        &Value::Null,
        "no completion"
    );
    Ok(())
}

#[tokio::test]
async fn the_vault_index_is_not_a_manifest() -> TestResult {
    let bucket = Bucket::new();
    bucket
        .put_raw("vaults/index.json", br#"{"vaults":[]}"#)
        .await?;
    let report = bucket.run("pc-a", GcTrigger::Scheduled).await?;
    assert_eq!(report.outcome, GcOutcome::Completed);
    assert_eq!(report.manifests, 0);
    Ok(())
}
