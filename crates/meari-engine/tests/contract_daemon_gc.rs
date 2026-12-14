//! Contract tests for the daemon's GC loop (docs/modules/daemon/interface.md §6 "GC 루프", §8
//! "일정"; docs/plans/M5.md "M5-e 설계" 5): when runs happen, the approval mailbox that empties a
//! trash and wakes a forced run, sleep, and shutdown. Loop tests run `run_gc_loop` on paused time
//! over a bucket whose remote clock follows that time; mailbox tests run a whole daemon.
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

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt as _;
use meari_core::index::{
    IssueInbox as _, IssueKind, IssueResolution, RemoteIdentity, RoundRecord, StateIndex as _,
    TrashCheck,
};
use meari_core::model::manifest_object_key;
use meari_core::storage::{ETag, ObjectStore};
use meari_engine::daemon::gc_schedule::{GcSchedule, next_gc_delay};
use meari_engine::daemon::outcome::TrashLimits;
use meari_engine::daemon::runtime::{DaemonContext, RuntimeConfig, run_gc_loop};
use meari_engine::gc::{GcBlock, GcError, GcOutcome, GcReport, GcSkip, GcStop};
use meari_index::sqlite::SqliteStateIndex;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use daemon_support::{
    DaemonRun, LoopOptions, StoreProbe, daemon_context, eventually, quiet_polls, secs,
};
use gc_support::{
    Bucket, DAY_MS, Event, Fail, FakeClock, HOUR_MS, MINUTE_MS, T0, file, lease, manifest, trashed,
};
use round_support::{Device, TestResult, VAULT, remote_identity};

/// A hook that runs `$body` once. Built inside a test function, where `expect` is allowed.
macro_rules! hook {
    ($($body:tt)*) => {
        Box::new(move || async move { $($body)* }.boxed()) as gc_support::Hook
    };
}

const OTHER: &str = "notes";

fn mins(value: u64) -> Duration {
    secs(value * 60)
}

fn hours(value: u64) -> Duration {
    secs(value * 3_600)
}

// ---- When the next run happens (pure, §8 "일정") ----

fn report(outcome: GcOutcome, remote_now_ms: Option<i64>) -> GcReport {
    GcReport {
        outcome,
        remote_now_ms,
        manifests: 0,
        pruned: Vec::new(),
        prune_failed: Vec::new(),
        blobs_listed: 0,
        deletable: 0,
        deletable_bytes: 0,
        deleted: 0,
        deleted_bytes: 0,
    }
}

#[test]
fn the_daemon_runs_no_gc_unless_told_to() {
    assert_eq!(
        RuntimeConfig::default().gc,
        None,
        "tests and embedders turn GC on explicitly; meari daemon does"
    );
}

#[test]
fn the_default_schedule() {
    assert_eq!(
        GcSchedule::default(),
        GcSchedule {
            retention: hours(30 * 24),
            grace: hours(7 * 24),
            interval: hours(24),
            first_delay: mins(5),
            retry_delay: hours(1),
            lease_wait: hours(1),
            approval_retry: mins(1),
        }
    );
}

#[test]
fn finished_runs_wait_an_interval_and_unfinished_ones_retry_sooner() {
    let schedule = GcSchedule::default();
    let now = Some(T0);
    let transient = GcBlock::UnreadableManifest {
        vault_id: "a".to_owned(),
        transient: true,
    };
    let permanent = GcBlock::UnreadableManifest {
        vault_id: "b".to_owned(),
        transient: false,
    };
    let table = [
        (Ok(report(GcOutcome::Completed, now)), hours(24)),
        (
            Ok(report(
                GcOutcome::DeletionBlocked(vec![
                    GcBlock::UnknownKey("vaults/x".to_owned()),
                    permanent.clone(),
                ]),
                now,
            )),
            hours(24),
        ),
        (
            Ok(report(
                GcOutcome::DeletionBlocked(vec![permanent, transient.clone()]),
                now,
            )),
            hours(1),
        ),
        (
            Ok(report(GcOutcome::DeletionBlocked(vec![transient]), now)),
            hours(1),
        ),
        (
            Ok(report(
                GcOutcome::Skipped(GcSkip::LeaseHeld {
                    holder: "pc-b".to_owned(),
                }),
                now,
            )),
            hours(1),
        ),
        (
            Ok(report(GcOutcome::Skipped(GcSkip::LeaseContended), now)),
            hours(1),
        ),
        (
            Ok(report(GcOutcome::Skipped(GcSkip::UnknownLease), now)),
            hours(24),
        ),
        (
            Ok(report(GcOutcome::Stopped(GcStop::LeaseLost), now)),
            hours(1),
        ),
        (
            Ok(report(GcOutcome::Stopped(GcStop::LeaseExpiring), now)),
            hours(1),
        ),
        (
            Ok(report(GcOutcome::Stopped(GcStop::ClockJump), now)),
            hours(1),
        ),
        (
            Ok(report(GcOutcome::Stopped(GcStop::BatchTooSlow), now)),
            hours(1),
        ),
        (
            Ok(report(GcOutcome::Stopped(GcStop::Cancelled), now)),
            hours(1),
        ),
        (Err(GcError::ProbeUndated), hours(1)),
    ];
    for (result, expected) in table {
        assert_eq!(next_gc_delay(&result, &schedule), expected, "{result:?}");
    }
}

#[test]
fn a_cooldown_skip_waits_for_the_cooldown_to_end_within_bounds() {
    let schedule = GcSchedule::default();
    let skipped = |last: i64, now: Option<i64>| {
        Ok(report(
            GcOutcome::Skipped(GcSkip::Cooldown {
                last_completed_at_ms: last,
            }),
            now,
        ))
    };
    let table = [
        // Completed 23 hours ago: one hour left.
        (skipped(T0 - 23 * HOUR_MS, Some(T0)), hours(1)),
        // 30 seconds left: no sooner than a minute.
        (skipped(T0 - DAY_MS + 30_000, Some(T0)), mins(1)),
        // Already over (the lease said otherwise): a minute.
        (skipped(T0 - 2 * DAY_MS, Some(T0)), mins(1)),
        // A completion time in the future: no longer than the interval.
        (skipped(T0 + 5 * DAY_MS, Some(T0)), hours(24)),
        (skipped(i64::MAX, Some(i64::MIN)), hours(24)),
        (skipped(i64::MIN, Some(i64::MAX)), mins(1)),
        // No remote time: the interval.
        (skipped(T0, None), hours(24)),
    ];
    for (result, expected) in table {
        assert_eq!(next_gc_delay(&result, &schedule), expected, "{result:?}");
    }

    // An interval under a minute bounds the wait from both sides.
    let short = GcSchedule {
        interval: secs(30),
        ..GcSchedule::default()
    };
    assert_eq!(next_gc_delay(&skipped(T0, Some(T0)), &short), secs(30));
    assert_eq!(
        next_gc_delay(&skipped(T0 - 2 * DAY_MS, Some(T0)), &short),
        secs(30)
    );
}

// ---- The loop (run_gc_loop) ----

/// A bucket on paused time, an index, and a daemon context of "pc-a" over the bucket.
struct Setup {
    bucket: Bucket,
    probe: Arc<StoreProbe>,
    context: Arc<DaemonContext>,
    _state: tempfile::TempDir,
}

impl Setup {
    fn new() -> TestResult<Self> {
        let index = Arc::new(SqliteStateIndex::open_in_memory()?);
        let bucket = Bucket::paused();
        let store: Arc<dyn ObjectStore> = Arc::<gc_support::HookStore>::clone(&bucket.store);
        let probe = Arc::new(StoreProbe::new(store));
        let state = tempfile::tempdir()?;
        let context = daemon_context(&index, &probe, state.path(), LoopOptions::default());
        Ok(Self {
            bucket,
            probe,
            context,
            _state: state,
        })
    }

    fn start(&self, schedule: GcSchedule, clock: Arc<FakeClock>) -> GcLoop {
        let shutdown = CancellationToken::new();
        let (resumed, resumed_receiver) = watch::channel(0);
        let task = tokio::spawn(run_gc_loop(
            Arc::clone(&self.context),
            schedule,
            clock,
            shutdown.clone(),
            resumed_receiver,
        ));
        GcLoop {
            shutdown,
            resumed,
            task,
        }
    }

    async fn completed_at(&self) -> TestResult<Option<(i64, String)>> {
        let Some(lease) = self.bucket.lease().await? else {
            return Ok(None);
        };
        let at = lease
            .get("last_completed_at_ms")
            .and_then(serde_json::Value::as_i64);
        let by = lease
            .get("last_completed_by")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        Ok(at.zip(by))
    }
}

struct GcLoop {
    shutdown: CancellationToken,
    resumed: watch::Sender<u64>,
    task: JoinHandle<()>,
}

impl GcLoop {
    fn resume(&self) {
        self.resumed.send_modify(|count| *count += 1);
    }

    async fn stop(self) -> TestResult {
        self.shutdown.cancel();
        tokio::time::timeout(secs(5), self.task)
            .await
            .map_err(|_| "the GC loop did not stop within 5 s of shutdown")??;
        Ok(())
    }
}

/// Sleeps until `at` after `start` (paused time).
async fn at(start: tokio::time::Instant, offset: Duration) {
    tokio::time::sleep_until(start + offset).await;
}

#[tokio::test(start_paused = true)]
async fn the_first_run_waits_for_the_first_delay_and_then_an_interval() -> TestResult {
    let setup = Setup::new()?;
    let start = tokio::time::Instant::now();
    let gc = setup.start(GcSchedule::default(), FakeClock::new(T0));

    at(start, secs(5 * 60 - 1)).await;
    assert_eq!(
        setup.bucket.store.probe_puts(),
        0,
        "not before five minutes"
    );
    at(start, mins(5) + secs(1)).await;
    assert_eq!(setup.bucket.store.probe_puts(), 1);
    let (completed, by) = setup.completed_at().await?.ok_or("no completion")?;
    assert!(
        (T0 + 5 * MINUTE_MS..T0 + 5 * MINUTE_MS + 1_000).contains(&completed),
        "{completed}"
    );
    assert_eq!(by, "pc-a");

    at(start, secs(5 * 60 + 24 * 3_600 - 1)).await;
    assert_eq!(setup.bucket.store.probe_puts(), 1, "a day between runs");
    at(start, mins(5) + hours(24) + secs(1)).await;
    assert_eq!(setup.bucket.store.probe_puts(), 2);
    gc.stop().await
}

#[tokio::test(start_paused = true)]
async fn a_cooldown_skip_tries_again_when_the_cooldown_ends() -> TestResult {
    let setup = Setup::new()?;
    setup
        .bucket
        .put_lease(&lease(
            "idle",
            "pc-b",
            T0 - 23 * HOUR_MS,
            Some((T0 - 23 * HOUR_MS, "pc-b")),
        ))
        .await?;
    let start = tokio::time::Instant::now();
    let gc = setup.start(GcSchedule::default(), FakeClock::new(T0));

    at(start, mins(6)).await;
    assert_eq!(
        setup.bucket.store.probe_puts(),
        1,
        "the first try was skipped"
    );
    at(start, mins(59)).await;
    assert_eq!(setup.bucket.store.probe_puts(), 1);
    at(start, mins(60) + secs(1)).await;
    assert_eq!(
        setup.bucket.store.probe_puts(),
        2,
        "an hour after the last completion plus a day"
    );
    let (_, by) = setup.completed_at().await?.ok_or("no completion")?;
    assert_eq!(by, "pc-a");
    gc.stop().await
}

#[tokio::test(start_paused = true)]
async fn a_held_lease_is_tried_again_after_the_lease_wait() -> TestResult {
    let setup = Setup::new()?;
    setup
        .bucket
        .put_lease(&lease("running", "pc-b", T0, None))
        .await?;
    let start = tokio::time::Instant::now();
    let gc = setup.start(GcSchedule::default(), FakeClock::new(T0));

    at(start, mins(64)).await;
    assert_eq!(setup.bucket.store.probe_puts(), 1);
    at(start, mins(65) + secs(1)).await;
    assert_eq!(setup.bucket.store.probe_puts(), 2);
    let (_, by) = setup
        .completed_at()
        .await?
        .ok_or("the expired lease was taken over")?;
    assert_eq!(by, "pc-a");
    gc.stop().await
}

#[tokio::test(start_paused = true)]
async fn a_failed_run_is_tried_again_after_the_retry_delay() -> TestResult {
    let setup = Setup::new()?;
    setup.probe.set_down(true);
    let start = tokio::time::Instant::now();
    let gc = setup.start(GcSchedule::default(), FakeClock::new(T0));

    at(start, mins(10)).await;
    setup.probe.set_down(false);
    at(start, mins(64)).await;
    assert_eq!(
        setup.bucket.lease().await?,
        None,
        "no run since the failure"
    );
    at(start, mins(65) + secs(1)).await;
    let (_, by) = setup.completed_at().await?.ok_or("no completion")?;
    assert_eq!(by, "pc-a");
    gc.stop().await
}

#[tokio::test(start_paused = true)]
async fn the_interval_is_also_the_cooldown() -> TestResult {
    let setup = Setup::new()?;
    // Completed two hours ago: inside the default day, past a one-hour interval.
    setup
        .bucket
        .put_lease(&lease(
            "idle",
            "pc-b",
            T0 - 2 * HOUR_MS,
            Some((T0 - 2 * HOUR_MS, "pc-b")),
        ))
        .await?;
    let schedule = GcSchedule {
        interval: hours(1),
        ..GcSchedule::default()
    };
    let start = tokio::time::Instant::now();
    let gc = setup.start(schedule, FakeClock::new(T0));

    at(start, mins(5) + secs(1)).await;
    let (first, by) = setup.completed_at().await?.ok_or("no completion")?;
    assert_eq!(by, "pc-a", "a one-hour cooldown let it run");
    at(start, mins(65) + secs(1)).await;
    let (second, _) = setup.completed_at().await?.ok_or("no completion")?;
    assert!(second >= first + HOUR_MS, "{first} then {second}");
    gc.stop().await
}

#[tokio::test(start_paused = true)]
async fn runs_use_the_scheduled_retention_and_grace() -> TestResult {
    let setup = Setup::new()?;
    // Written three days ago: a blob a trash entry from two days ago points at, and an orphan
    // from two hours ago.
    setup.bucket.set_remote(T0 - 3 * DAY_MS);
    let trashed_key = setup.bucket.put_blob(b"gone").await?;
    setup.bucket.set_remote(T0 - 2 * HOUR_MS);
    let orphan_key = setup.bucket.put_blob(b"orphan").await?;
    setup.bucket.set_remote(T0);
    setup
        .bucket
        .put_manifest(
            "a",
            &manifest(
                vec![],
                vec![trashed("gone.txt", b"gone", T0 - 2 * DAY_MS)],
                T0 - DAY_MS,
            ),
        )
        .await?;
    let schedule = GcSchedule {
        retention: hours(24),
        grace: hours(1),
        ..GcSchedule::default()
    };
    let start = tokio::time::Instant::now();
    let gc = setup.start(schedule, FakeClock::new(T0));

    at(start, mins(5) + secs(1)).await;
    let (_, pruned) = setup.bucket.manifest("a").await?.ok_or("manifest a")?;
    assert!(
        pruned.trash.is_empty(),
        "a one-day retention: {:?}",
        pruned.trash
    );
    let left = setup.bucket.blob_keys().await?;
    assert!(!left.contains(&trashed_key), "{left:?}");
    assert!(!left.contains(&orphan_key), "a one-hour grace: {left:?}");
    gc.stop().await
}

#[tokio::test(start_paused = true)]
async fn waking_from_sleep_measures_the_wait_by_the_wall_clock() -> TestResult {
    let setup = Setup::new()?;
    let clock = FakeClock::new(T0);
    let start = tokio::time::Instant::now();
    let gc = setup.start(GcSchedule::default(), Arc::clone(&clock));

    // A minute passes, then the machine sleeps for a minute: the monotonic time stops.
    at(start, mins(1)).await;
    clock.advance(60_000);
    clock.jump_wall(60_000);
    gc.resume();
    at(start, secs(4 * 60 - 1)).await;
    assert_eq!(
        setup.bucket.store.probe_puts(),
        0,
        "three minutes were left by the wall clock"
    );
    at(start, mins(4) + secs(1)).await;
    assert_eq!(setup.bucket.store.probe_puts(), 1);

    // A long sleep past the next target: the next try comes at once.
    clock.jump_wall(25 * HOUR_MS);
    gc.resume();
    tokio::time::sleep(secs(1)).await;
    assert_eq!(setup.bucket.store.probe_puts(), 2);
    gc.stop().await
}

#[tokio::test(start_paused = true)]
async fn shutdown_ends_a_wait_at_once_and_a_run_with_the_lease_released() -> TestResult {
    let setup = Setup::new()?;
    let gc = setup.start(GcSchedule::default(), FakeClock::new(T0));
    tokio::time::sleep(mins(1)).await;
    let stopped = tokio::time::Instant::now();
    gc.stop().await?;
    assert!(stopped.elapsed() < secs(1), "{:?}", stopped.elapsed());

    let setup = Setup::new()?;
    let start = tokio::time::Instant::now();
    let gc = setup.start(GcSchedule::default(), FakeClock::new(T0));
    let shutdown = gc.shutdown.clone();
    setup
        .bucket
        .store
        .on(Event::ListVaults(1), hook! { shutdown.cancel(); })?;
    at(start, mins(5) + secs(1)).await;
    tokio::time::timeout(secs(5), gc.task)
        .await
        .map_err(|_| "the loop did not return")??;
    let lease = setup.bucket.lease().await?.ok_or("lease")?;
    assert_eq!(lease.get("state").and_then(|v| v.as_str()), Some("idle"));
    assert_eq!(
        lease.get("last_completed_at_ms"),
        Some(&serde_json::Value::Null),
        "a stopped run records no completion"
    );
    Ok(())
}

// ---- The approval mailbox, in a whole daemon ----

/// A daemon of "pc-a" over a paused bucket, with GC on and every trash entry over the limit
/// (`max_entries: 0`). The test vault's folder belongs to `device`.
struct Daemon {
    bucket: Bucket,
    device: Device,
    probe: Arc<StoreProbe>,
    run: DaemonRun,
    _state: tempfile::TempDir,
}

impl Daemon {
    fn config(first_delay: Duration) -> RuntimeConfig {
        let mut config = quiet_polls();
        config.trash_limits = TrashLimits {
            max_entries: 0,
            max_bytes: u64::MAX,
        };
        config.gc = Some(GcSchedule {
            first_delay,
            ..GcSchedule::default()
        });
        config
    }

    fn start(bucket: Bucket, device: Device, config: RuntimeConfig) -> TestResult<Self> {
        let store: Arc<dyn ObjectStore> = Arc::<gc_support::HookStore>::clone(&bucket.store);
        let probe = Arc::new(StoreProbe::new(store));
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
        Ok(Self {
            bucket,
            device,
            probe,
            run,
            _state: state,
        })
    }

    fn open_trash_issue(&self, vault_id: &str) -> TestResult<Option<i64>> {
        Ok(self
            .device
            .index
            .list_issues(false)?
            .into_iter()
            .find(|issue| issue.vault_id == vault_id && issue.kind == IssueKind::TrashThreshold)
            .map(|issue| issue.issue_id))
    }

    async fn trash_len(&self, vault_id: &str) -> TestResult<usize> {
        Ok(self
            .bucket
            .manifest(vault_id)
            .await?
            .map_or(0, |(_, manifest)| manifest.trash.len()))
    }
}

/// A bucket on paused time whose test vault holds `keep.txt` and two trash entries, with a lease
/// that completed at `T0` (scheduled runs wait a day), and device "pc-a" not yet synced.
async fn seeded() -> TestResult<(Bucket, Device)> {
    let bucket = Bucket::paused();
    for name in ["keep.txt", "t1.txt", "t2.txt"] {
        bucket.put_blob(name.as_bytes()).await?;
    }
    bucket
        .put_manifest(
            VAULT,
            &manifest(
                vec![file("keep.txt", b"keep.txt")],
                vec![
                    trashed("t1.txt", b"t1.txt", T0 - DAY_MS),
                    trashed("t2.txt", b"t2.txt", T0 - DAY_MS),
                ],
                T0 - HOUR_MS,
            ),
        )
        .await?;
    bucket
        .put_lease(&lease("idle", "pc-b", T0, Some((T0, "pc-b"))))
        .await?;
    let store: Arc<dyn ObjectStore> = Arc::<gc_support::HookStore>::clone(&bucket.store);
    let device = Device::new("pc-a", store)?;
    Ok((bucket, device))
}

#[tokio::test(start_paused = true)]
async fn an_approved_trash_is_emptied_then_polled_and_collected() -> TestResult {
    let (bucket, device) = seeded().await?;
    let daemon = Daemon::start(bucket, device, Daemon::config(mins(5)))?;
    eventually(
        "the startup round opens a trash issue",
        secs(10),
        async || Ok(daemon.open_trash_issue(VAULT)?.is_some()),
    )
    .await?;
    let issue_id = daemon.open_trash_issue(VAULT)?.ok_or("trash issue")?;
    let heads = daemon.probe.manifest_heads();

    daemon.device.index.request_approval(issue_id)?;
    eventually("the trash is emptied", secs(10), async || {
        Ok(daemon.trash_len(VAULT).await? == 0)
    })
    .await?;
    let issue = daemon.device.index.get_issue(issue_id)?.ok_or("issue")?;
    assert_eq!(issue.resolution, Some(IssueResolution::Completed));
    assert!(!issue.approval_requested, "{issue:?}");
    let (_, emptied) = daemon.bucket.manifest(VAULT).await?.ok_or("manifest")?;
    assert_eq!(emptied.writer_device, "pc-a");
    assert_eq!(emptied.entries.len(), 1, "keep.txt stays");

    eventually("the vault loop polls the manifest", secs(10), async || {
        Ok(daemon.probe.manifest_heads() > heads)
    })
    .await?;
    eventually("a forced run past the cooldown", secs(10), async || {
        let lease = daemon.bucket.lease().await?.ok_or("lease")?;
        Ok(lease
            .get("last_completed_at_ms")
            .and_then(serde_json::Value::as_i64)
            .is_some_and(|at| at > T0))
    })
    .await?;
    let (result, _) = daemon.run.stop().await?;
    result?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn approvals_of_a_vault_on_another_remote_are_left_alone() -> TestResult {
    let (bucket, device) = seeded().await?;
    let elsewhere = tempfile::tempdir()?;
    device.index.register_vault(
        OTHER,
        elsewhere.path().to_str().ok_or("non-UTF-8 temp path")?,
        &RemoteIdentity::new("https://other.r2.example.com", "other-bucket"),
    )?;
    // The same vault name exists in this bucket too, with a trash of its own.
    let other_etag = bucket
        .put_manifest(
            OTHER,
            &manifest(
                vec![],
                vec![trashed("x.txt", b"x", T0 - DAY_MS)],
                T0 - HOUR_MS,
            ),
        )
        .await?;
    let daemon = Daemon::start(bucket, device, Daemon::config(mins(5)))?;
    eventually(
        "the startup round opens a trash issue",
        secs(10),
        async || Ok(daemon.open_trash_issue(VAULT)?.is_some()),
    )
    .await?;
    daemon.device.index.record_round(
        OTHER,
        &RoundRecord::Completed {
            at_ms: T0,
            conflict_copies: Vec::new(),
            trash: Some(TrashCheck {
                over_limit: true,
                detail: "full".to_owned(),
            }),
            blocked: None,
        },
    )?;
    let other_issue = daemon.open_trash_issue(OTHER)?.ok_or("other trash issue")?;
    daemon.device.index.request_approval(other_issue)?;
    let ours = daemon.open_trash_issue(VAULT)?.ok_or("trash issue")?;
    daemon.device.index.request_approval(ours)?;

    eventually("our trash is emptied", secs(10), async || {
        Ok(daemon.trash_len(VAULT).await? == 0)
    })
    .await?;
    tokio::time::sleep(secs(30)).await;
    let (etag, _): (ETag, _) = daemon.bucket.manifest(OTHER).await?.ok_or("manifest")?;
    assert_eq!(
        etag, other_etag,
        "the other bucket's vault was not emptied here"
    );
    let issue = daemon.device.index.get_issue(other_issue)?.ok_or("issue")?;
    assert_eq!(issue.resolution, None);
    assert!(issue.approval_requested, "the request stays: {issue:?}");
    let (result, _) = daemon.run.stop().await?;
    result?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn one_failing_vault_does_not_hold_up_the_others() -> TestResult {
    let (bucket, device) = seeded().await?;
    let second = tempfile::tempdir()?;
    device.index.register_vault(
        OTHER,
        second.path().to_str().ok_or("non-UTF-8 temp path")?,
        &remote_identity(),
    )?;
    bucket
        .put_manifest(
            OTHER,
            &manifest(
                vec![],
                vec![trashed("x.txt", b"x", T0 - DAY_MS)],
                T0 - HOUR_MS,
            ),
        )
        .await?;
    let ours_key = manifest_object_key(VAULT);
    bucket.store.fail_get(&ours_key, Fail::Transient)?;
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
    let daemon = Daemon::start(bucket, device, Daemon::config(mins(30)))?;
    let start = tokio::time::Instant::now();
    tokio::time::sleep(secs(1)).await;
    let ours = daemon.open_trash_issue(VAULT)?.ok_or("our issue")?;
    let theirs = daemon.open_trash_issue(OTHER)?.ok_or("other issue")?;
    daemon.device.index.request_approval(ours)?;
    daemon.device.index.request_approval(theirs)?;

    eventually("the other vault is emptied", secs(10), async || {
        Ok(daemon.trash_len(OTHER).await? == 0)
    })
    .await?;
    // Only a GC run writes the lease (emptying a trash does not).
    eventually("a forced run follows", secs(10), async || {
        let lease = daemon.bucket.lease().await?.ok_or("lease")?;
        Ok(lease.get("holder").and_then(|v| v.as_str()) == Some("pc-a"))
    })
    .await?;
    daemon.bucket.store.stop_failing_get(&ours_key)?;
    at(start, secs(50)).await;
    assert_eq!(
        daemon.trash_len(VAULT).await?,
        2,
        "a failed emptying waits a minute before the next approval read"
    );
    assert!(
        daemon
            .device
            .index
            .get_issue(ours)?
            .is_some_and(|issue| issue.approval_requested),
        "the request stays after a failure"
    );
    eventually(
        "our trash is emptied after the retry",
        secs(30),
        async || Ok(daemon.trash_len(VAULT).await? == 0),
    )
    .await?;
    let (result, _) = daemon.run.stop().await?;
    result?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_approval_made_during_a_run_is_carried_out_after_it() -> TestResult {
    let (bucket, device) = seeded().await?;
    let daemon = Daemon::start(bucket, device, Daemon::config(mins(1)))?;
    eventually(
        "the startup round opens a trash issue",
        secs(10),
        async || Ok(daemon.open_trash_issue(VAULT)?.is_some()),
    )
    .await?;
    let issue_id = daemon.open_trash_issue(VAULT)?.ok_or("trash issue")?;
    // Let the scheduled run past the cooldown, so it lists the manifests; the approval arrives
    // while it does.
    daemon
        .bucket
        .put_lease(&lease(
            "idle",
            "pc-b",
            T0 - 2 * DAY_MS,
            Some((T0 - 2 * DAY_MS, "pc-b")),
        ))
        .await?;
    let index = Arc::clone(&daemon.device.index);
    daemon.bucket.store.on(
        Event::ListVaults(1),
        hook! { index.request_approval(issue_id).expect("approve during the run"); },
    )?;
    let seen = Arc::new(Mutex::new(None::<String>));
    let record = Arc::clone(&seen);
    let memory = Arc::clone(&daemon.bucket.memory);
    daemon.bucket.store.on(
        Event::ConditionalPut(manifest_object_key(VAULT)),
        hook! {
            let (_, mut stream) = memory.get_stream("gc/lease").await.expect("lease");
            let mut bytes = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut bytes).await.expect("read");
            let lease: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
            *record.lock().expect("lock") =
                lease.get("state").and_then(|v| v.as_str()).map(str::to_owned);
        },
    )?;

    eventually("the trash is emptied", mins(2), async || {
        Ok(daemon.trash_len(VAULT).await? == 0)
    })
    .await?;
    let state = seen.lock().map_err(|_| "poisoned")?.clone();
    assert_eq!(
        state.as_deref(),
        Some("idle"),
        "the trash was emptied after the run let go of the lease"
    );
    let (result, _) = daemon.run.stop().await?;
    result?;
    Ok(())
}

// ---- The supervisor runs the loop ----

#[tokio::test(start_paused = true)]
async fn the_daemon_runs_gc_only_when_configured() -> TestResult {
    let (bucket, device) = seeded().await?;
    let mut config = quiet_polls();
    config.gc = None;
    let daemon = Daemon::start(bucket, device, config)?;
    tokio::time::sleep(hours(2)).await;
    assert_eq!(
        daemon.bucket.store.probe_puts(),
        0,
        "no GC without a schedule"
    );
    let (result, _) = daemon.run.stop().await?;
    result?;

    let (bucket, device) = seeded().await?;
    let daemon = Daemon::start(bucket, device, Daemon::config(mins(5)))?;
    tokio::time::sleep(mins(5) + secs(1)).await;
    assert_eq!(daemon.bucket.store.probe_puts(), 1);
    let (result, _) = daemon.run.stop().await?;
    result?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn stopping_the_daemon_stops_a_run_and_releases_the_lease() -> TestResult {
    let (bucket, device) = seeded().await?;
    bucket
        .put_lease(&lease(
            "idle",
            "pc-b",
            T0 - 2 * DAY_MS,
            Some((T0 - 2 * DAY_MS, "pc-b")),
        ))
        .await?;
    bucket.store.on(
        Event::ListVaults(1),
        hook! { std::future::pending::<()>().await; },
    )?;
    let daemon = Daemon::start(bucket, device, Daemon::config(mins(1)))?;
    tokio::time::sleep(mins(1) + secs(10)).await;
    let (result, took) = daemon.run.stop().await?;
    result?;
    assert!(took < secs(5), "the run stops promptly: {took:?}");
    let lease = daemon.bucket.lease().await?.ok_or("lease")?;
    assert_eq!(lease.get("state").and_then(|v| v.as_str()), Some("idle"));
    Ok(())
}
