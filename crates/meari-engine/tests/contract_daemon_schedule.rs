//! Contract tests for the per-vault scheduler (docs/modules/daemon/interface.md §6 "트리거와
//! 라운드", "보류와 결재", defaults table; docs/plans/M3.md M3-c). Time is a plain input: every
//! test picks an `Instant` and moves it by hand.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use meari_core::model::EntryKey;
use meari_core::storage::ETag;
use meari_engine::daemon::outcome::{ErrorClass, RoundOutcome};
use meari_engine::daemon::schedule::{
    Action, PollResult, RoundRequest, SchedulerConfig, Trigger, VaultScheduler,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn secs(value: u64) -> Duration {
    Duration::from_secs(value)
}

fn millis(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn etag(value: &str) -> ETag {
    ETag(value.to_owned())
}

fn file(name: &str) -> EntryKey {
    EntryKey::new("", name)
}

fn completed(value: &str) -> RoundOutcome {
    RoundOutcome::Completed {
        etag: Some(etag(value)),
        retry_soon: false,
    }
}

fn held(token: &str) -> RoundOutcome {
    RoundOutcome::NeedsApproval {
        etag: Some(etag("e1")),
        token: token.to_owned(),
    }
}

fn transient() -> RoundOutcome {
    RoundOutcome::Failed(ErrorClass::Transient)
}

fn triggers(list: &[Trigger]) -> BTreeSet<Trigger> {
    list.iter().copied().collect()
}

fn run(action: Action) -> TestResult<RoundRequest> {
    match action {
        Action::Run(request) => Ok(request),
        other @ (Action::Poll | Action::Wait(_)) => {
            Err(format!("expected a round, got {other:?}").into())
        }
    }
}

/// Default timings with polls and safety scans pushed out of the way.
fn quiet() -> SchedulerConfig {
    SchedulerConfig {
        poll_interval: secs(3600),
        poll_backoff_max: secs(7200),
        safety_scan: secs(7200),
        ..SchedulerConfig::default()
    }
}

/// A scheduler whose startup round finished at `start` with `outcome`.
fn after_startup(
    config: SchedulerConfig,
    start: Instant,
    outcome: RoundOutcome,
) -> TestResult<VaultScheduler> {
    let mut scheduler = VaultScheduler::new(config, start);
    let first = run(scheduler.next_action(start))?;
    if first.triggers != triggers(&[Trigger::Startup]) {
        return Err(format!("unexpected startup round {first:?}").into());
    }
    scheduler.round_finished(start, outcome);
    Ok(scheduler)
}

/// Moves `now` forward, answering polls with `answer`, until a round is due (before `limit`).
fn next_round(
    scheduler: &mut VaultScheduler,
    now: &mut Instant,
    answer: &PollResult,
    limit: Instant,
) -> TestResult<RoundRequest> {
    loop {
        match scheduler.next_action(*now) {
            Action::Run(request) => return Ok(request),
            Action::Poll => scheduler.poll_finished(*now, answer.clone()),
            Action::Wait(until) => {
                if until <= *now {
                    return Err(format!("Wait must point to the future: {until:?}").into());
                }
                if until > limit {
                    return Err("no round before the limit".into());
                }
                *now = until;
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Startup, polling, and the seen ETag

#[test]
fn startup_runs_at_once_then_polling_takes_over() -> TestResult {
    let start = Instant::now();
    let mut scheduler = VaultScheduler::new(SchedulerConfig::default(), start);
    assert_eq!(
        run(scheduler.next_action(start))?,
        RoundRequest {
            accept_token: None,
            deferred: BTreeSet::new(),
            triggers: triggers(&[Trigger::Startup]),
        }
    );
    scheduler.round_finished(start, completed("e1"));
    assert_eq!(scheduler.next_action(start), Action::Wait(start + secs(15)));
    assert_eq!(scheduler.next_action(start + secs(15)), Action::Poll);
    scheduler.poll_finished(start + secs(15), PollResult::Found(etag("e1")));
    assert_eq!(
        scheduler.next_action(start + secs(15)),
        Action::Wait(start + secs(30)),
        "the same ETag is no news"
    );

    let at = start + secs(30);
    assert_eq!(scheduler.next_action(at), Action::Poll);
    scheduler.poll_finished(at, PollResult::Found(etag("e2")));
    assert_eq!(
        run(scheduler.next_action(at))?.triggers,
        triggers(&[Trigger::RemoteChange])
    );
    scheduler.round_finished(at, completed("e2"));
    assert_eq!(
        scheduler.next_action(at),
        Action::Wait(at + secs(15)),
        "the round counts as a poll"
    );
    Ok(())
}

#[test]
fn a_missing_manifest_is_news_only_after_one_was_seen() -> TestResult {
    let start = Instant::now();
    let no_manifest = RoundOutcome::Completed {
        etag: None,
        retry_soon: false,
    };
    let mut empty = after_startup(SchedulerConfig::default(), start, no_manifest)?;
    assert_eq!(empty.next_action(start + secs(15)), Action::Poll);
    empty.poll_finished(start + secs(15), PollResult::Missing);
    assert_eq!(
        empty.next_action(start + secs(15)),
        Action::Wait(start + secs(30))
    );

    let mut seen = after_startup(SchedulerConfig::default(), start, completed("e1"))?;
    assert_eq!(seen.next_action(start + secs(15)), Action::Poll);
    seen.poll_finished(start + secs(15), PollResult::Missing);
    assert_eq!(
        run(seen.next_action(start + secs(15)))?.triggers,
        triggers(&[Trigger::RemoteChange])
    );
    Ok(())
}

#[test]
fn polls_start_rounds_only_once_a_round_has_seen_the_remote() -> TestResult {
    let start = Instant::now();
    let cancelled = RoundOutcome::Failed(ErrorClass::Cancelled);
    let mut scheduler = after_startup(SchedulerConfig::default(), start, cancelled)?;
    assert_eq!(
        scheduler.next_action(start),
        Action::Wait(start + secs(15)),
        "no retry after a cancelled round"
    );
    assert_eq!(scheduler.next_action(start + secs(15)), Action::Poll);
    scheduler.poll_finished(start + secs(15), PollResult::Found(etag("e9")));
    assert_eq!(
        scheduler.next_action(start + secs(15)),
        Action::Wait(start + secs(30))
    );
    Ok(())
}

#[test]
fn a_round_goes_before_a_poll_due_at_the_same_time() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(SchedulerConfig::default(), start, completed("e1"))?;
    scheduler.local_change(start + secs(13), Some(file("a.txt")));
    let round = run(scheduler.next_action(start + secs(15)))?;
    assert_eq!(round.triggers, triggers(&[Trigger::LocalChange]));
    scheduler.round_finished(start + secs(15), completed("e1"));
    assert_eq!(
        scheduler.next_action(start + secs(15)),
        Action::Wait(start + secs(30))
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Local changes

#[test]
fn local_changes_wait_for_two_quiet_seconds() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(SchedulerConfig::default(), start, completed("e1"))?;
    scheduler.local_change(start + secs(1), Some(file("a.txt")));
    assert_eq!(
        scheduler.next_action(start + secs(1)),
        Action::Wait(start + secs(3))
    );
    scheduler.local_change(start + millis(2500), Some(file("a.txt")));
    assert_eq!(
        scheduler.next_action(start + millis(2500)),
        Action::Wait(start + millis(4500))
    );
    let round = run(scheduler.next_action(start + millis(4500)))?;
    assert_eq!(round.triggers, triggers(&[Trigger::LocalChange]));
    assert_eq!(round.accept_token, None);

    // A change whose path is unknown (event overflow) counts the same.
    scheduler.round_finished(start + secs(5), completed("e1"));
    scheduler.local_change(start + secs(6), None);
    assert_eq!(
        run(scheduler.next_action(start + secs(8)))?.triggers,
        triggers(&[Trigger::LocalChange])
    );
    Ok(())
}

#[test]
fn a_steady_stream_of_changes_runs_by_the_thirty_second_cap() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(SchedulerConfig::default(), start, completed("e1"))?;
    for second in 1..=40_u64 {
        let now = start + secs(second);
        scheduler.local_change(now, Some(file("a.txt")));
        loop {
            match scheduler.next_action(now) {
                Action::Run(round) => {
                    assert_eq!(second, 31, "first change at 1 s, cap 30 s");
                    assert!(round.triggers.contains(&Trigger::LocalChange));
                    return Ok(());
                }
                Action::Poll => scheduler.poll_finished(now, PollResult::Found(etag("e1"))),
                Action::Wait(_) => break,
            }
        }
    }
    Err("no round within the debounce cap".into())
}

#[test]
fn changes_during_a_round_bring_another_round() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(quiet(), start, completed("e1"))?;
    scheduler.local_change(start + secs(1), Some(file("a.txt")));
    run(scheduler.next_action(start + secs(3)))?;
    // The round is still running when this change arrives.
    scheduler.local_change(start + secs(4), Some(file("b.txt")));
    scheduler.round_finished(start + secs(10), completed("e2"));
    assert_eq!(
        run(scheduler.next_action(start + secs(10)))?.triggers,
        triggers(&[Trigger::LocalChange])
    );
    scheduler.round_finished(start + secs(11), completed("e2"));
    assert!(matches!(
        scheduler.next_action(start + secs(11)),
        Action::Wait(_)
    ));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Errors and retries

#[test]
fn transient_errors_back_off_and_carry_other_triggers() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(quiet(), start, transient())?;
    let mut now = start;
    for delay in [5_u64, 10, 20, 40, 80, 160, 300, 300] {
        // A change before the retry time joins the retry instead of starting a round early.
        scheduler.local_change(now, Some(file("a.txt")));
        assert_eq!(
            scheduler.next_action(now + secs(3)),
            Action::Wait(now + secs(delay)),
            "{delay} s"
        );
        now += secs(delay);
        let retry = run(scheduler.next_action(now))?;
        assert_eq!(
            retry.triggers,
            triggers(&[Trigger::LocalChange, Trigger::Retry])
        );
        scheduler.round_finished(now, transient());
    }

    now += secs(300);
    run(scheduler.next_action(now))?;
    scheduler.round_finished(now, completed("e1"));
    scheduler.local_change(now, Some(file("a.txt")));
    now += secs(2);
    run(scheduler.next_action(now))?;
    scheduler.round_finished(now, transient());
    assert_eq!(
        scheduler.next_action(now),
        Action::Wait(now + secs(5)),
        "success starts the delay over"
    );
    Ok(())
}

#[test]
fn a_busy_vault_lock_waits_five_seconds_and_keeps_the_error_backoff() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(quiet(), start, transient())?;
    let mut now = start + secs(5);
    run(scheduler.next_action(now))?;
    scheduler.round_finished(now, transient());
    now += secs(10);
    run(scheduler.next_action(now))?;
    for _ in 0..3 {
        scheduler.round_finished(now, RoundOutcome::LockBusy);
        assert_eq!(scheduler.next_action(now), Action::Wait(now + secs(5)));
        now += secs(5);
        run(scheduler.next_action(now))?;
    }
    scheduler.round_finished(now, transient());
    assert_eq!(
        scheduler.next_action(now),
        Action::Wait(now + secs(20)),
        "the error backoff carries on after the lock frees up"
    );
    Ok(())
}

#[test]
fn a_settled_round_brings_polling_back_to_its_usual_pace() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(SchedulerConfig::default(), start, completed("e1"))?;
    let mut now = start;
    for gap in [15_u64, 30, 60] {
        now += secs(gap);
        assert_eq!(scheduler.next_action(now), Action::Poll, "{gap} s");
        scheduler.poll_finished(now, PollResult::Failed);
    }
    // A failed round reads nothing new about the remote: polls stay slow.
    scheduler.local_change(now, Some(file("a.txt")));
    now += secs(2);
    run(scheduler.next_action(now))?;
    scheduler.round_finished(now, transient());
    assert_eq!(scheduler.next_action(now), Action::Wait(now + secs(5)));
    now += secs(5);
    run(scheduler.next_action(now))?;
    scheduler.round_finished(now, transient());
    assert_eq!(scheduler.next_action(now), Action::Wait(now + secs(10)));
    now += secs(10);
    run(scheduler.next_action(now))?;
    scheduler.round_finished(now, RoundOutcome::Failed(ErrorClass::VaultConfig));
    assert_eq!(
        scheduler.next_action(now),
        Action::Wait(now + secs(120)),
        "the poll interval stays at 120 s"
    );

    // A round that read the manifest shows the remote answers again.
    now += secs(120);
    assert_eq!(scheduler.next_action(now), Action::Poll);
    scheduler.poll_finished(now, PollResult::Failed);
    scheduler.approval_requested(now, "t1".to_owned());
    run(scheduler.next_action(now))?;
    scheduler.round_finished(now, held("t2"));
    assert_eq!(scheduler.next_action(now), Action::Wait(now + secs(15)));
    Ok(())
}

#[test]
fn configuration_errors_wait_ten_minutes_while_polls_carry_on() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(SchedulerConfig::default(), start, completed("e1"))?;
    scheduler.local_change(start, Some(file("a.txt")));
    let failed_at = start + secs(2);
    run(scheduler.next_action(failed_at))?;
    scheduler.round_finished(failed_at, RoundOutcome::Failed(ErrorClass::VaultConfig));

    // A poll notices a remote change, but the round waits for the ten-minute check.
    let mut now = failed_at;
    assert_eq!(scheduler.next_action(now), Action::Wait(now + secs(15)));
    now += secs(15);
    assert_eq!(scheduler.next_action(now), Action::Poll);
    scheduler.poll_finished(now, PollResult::Found(etag("e2")));
    // Failing polls slow down: 30, 60, 120, 240 s.
    for gap in [15_u64, 30, 60, 120, 240] {
        assert_eq!(
            scheduler.next_action(now),
            Action::Wait(now + secs(gap)),
            "{gap} s"
        );
        now += secs(gap);
        assert_eq!(scheduler.next_action(now), Action::Poll);
        scheduler.poll_finished(now, PollResult::Failed);
    }
    assert_eq!(
        scheduler.next_action(now),
        Action::Wait(failed_at + secs(600))
    );
    let retry = run(scheduler.next_action(failed_at + secs(600)))?;
    assert_eq!(
        retry.triggers,
        triggers(&[Trigger::RemoteChange, Trigger::Retry])
    );
    Ok(())
}

#[test]
fn skips_that_may_clear_bring_early_retries_until_a_clean_round() -> TestResult {
    let start = Instant::now();
    let soon = RoundOutcome::Completed {
        etag: Some(etag("e1")),
        retry_soon: true,
    };
    let mut scheduler = after_startup(quiet(), start, soon.clone())?;
    let mut now = start;
    for delay in [30_u64, 60, 120, 240, 300, 300] {
        assert_eq!(
            scheduler.next_action(now),
            Action::Wait(now + secs(delay)),
            "{delay} s"
        );
        now += secs(delay);
        assert_eq!(
            run(scheduler.next_action(now))?.triggers,
            triggers(&[Trigger::Retry])
        );
        scheduler.round_finished(now, soon.clone());
    }
    now += secs(300);
    run(scheduler.next_action(now))?;
    scheduler.round_finished(now, completed("e1"));
    assert_eq!(
        scheduler.next_action(now),
        Action::Wait(now + secs(3600)),
        "a clean round stops the early retries"
    );
    Ok(())
}

#[test]
fn resuming_from_sleep_retries_and_polls_at_once() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(SchedulerConfig::default(), start, transient())?;
    let mut now = start + secs(5);
    run(scheduler.next_action(now))?;
    scheduler.round_finished(now, transient());
    now += secs(10);
    run(scheduler.next_action(now))?;
    scheduler.round_finished(now, transient());

    scheduler.resumed(now + secs(1));
    let retry = run(scheduler.next_action(now + secs(1)))?;
    assert!(retry.triggers.contains(&Trigger::Retry));
    scheduler.round_finished(now + secs(1), transient());
    assert_eq!(
        scheduler.next_action(now + secs(1)),
        Action::Wait(now + secs(6)),
        "the delay starts over at 5 s"
    );

    let mut calm = after_startup(SchedulerConfig::default(), start, completed("e1"))?;
    calm.resumed(start + secs(3));
    assert_eq!(calm.next_action(start + secs(3)), Action::Poll);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Holds and approvals

#[test]
fn a_hold_spaces_judgment_rounds_thirty_seconds_apart() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(quiet(), start, held("t1"))?;
    assert!(scheduler.is_held());
    scheduler.local_change(start + secs(1), Some(file("a.txt")));
    assert_eq!(
        scheduler.next_action(start + secs(3)),
        Action::Wait(start + secs(30))
    );
    let replan = run(scheduler.next_action(start + secs(30)))?;
    assert_eq!(replan.accept_token, None);
    assert_eq!(replan.triggers, triggers(&[Trigger::LocalChange]));

    scheduler.round_finished(start + secs(31), held("t2"));
    assert!(scheduler.is_held());
    scheduler.local_change(start + secs(32), Some(file("b.txt")));
    assert_eq!(
        scheduler.next_action(start + secs(34)),
        Action::Wait(start + secs(61))
    );
    Ok(())
}

#[test]
fn continuous_local_changes_while_held_wait_for_quiet_before_replanning() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(quiet(), start, held("t1"))?;
    assert!(scheduler.is_held());

    // Local changes keep arriving every second past debounce_max (30 s) and hold_replan_min (30 s):
    // no mid-copy replan fires while events are still streaming.
    for second in 1_u64..=45 {
        let now = start + secs(second);
        scheduler.local_change(now, Some(file(&format!("f{second:02}.dat"))));
        let expected_wait = (now + secs(2)).max(start + secs(30));
        assert_eq!(
            scheduler.next_action(now),
            Action::Wait(expected_wait),
            "held vault must not replan at {second} s while changes continue"
        );
    }

    // Once events stop at 45 s, one consolidated replan runs after debounce_quiet (2 s).
    assert_eq!(
        scheduler.next_action(start + secs(46)),
        Action::Wait(start + secs(47))
    );
    let replan = run(scheduler.next_action(start + secs(47)))?;
    assert_eq!(replan.accept_token, None);
    assert_eq!(replan.triggers, triggers(&[Trigger::LocalChange]));
    Ok(())
}

#[test]
fn continuous_local_changes_while_held_still_respect_safety_scan_cap() -> TestResult {
    let start = Instant::now();
    let config = SchedulerConfig {
        safety_scan: secs(120),
        ..quiet()
    };
    let mut scheduler = after_startup(config, start, held("t1"))?;

    for second in 1_u64..120 {
        let now = start + secs(second);
        scheduler.local_change(now, Some(file(&format!("stream{second:03}.dat"))));
        let expected_wait = (now + secs(2)).max(start + secs(30)).min(start + secs(120));
        assert_eq!(
            scheduler.next_action(now),
            Action::Wait(expected_wait),
            "at {second} s"
        );
    }

    let cap = start + secs(120);
    scheduler.local_change(cap, Some(file("stream120.dat")));
    let round = run(scheduler.next_action(cap))?;
    assert_eq!(round.accept_token, None);
    assert_eq!(
        round.triggers,
        triggers(&[Trigger::LocalChange, Trigger::SafetyScan])
    );
    Ok(())
}

#[test]
fn user_actions_while_held_still_run_immediately_during_continuous_local_changes() -> TestResult {
    let start = Instant::now();
    let mut approved = after_startup(quiet(), start, held("t1"))?;
    for second in 1_u64..=10 {
        approved.local_change(start + secs(second), Some(file(&format!("a{second}.dat"))));
    }
    approved.approval_requested(start + secs(10), "t1".to_owned());
    let round = run(approved.next_action(start + secs(10)))?;
    assert_eq!(round.accept_token.as_deref(), Some("t1"));
    assert!(round.triggers.contains(&Trigger::Approval));

    let mut excluded = after_startup(quiet(), start, held("t1"))?;
    for second in 1_u64..=10 {
        excluded.local_change(start + secs(second), Some(file(&format!("b{second}.dat"))));
    }
    excluded.exclusions_changed(start + secs(10));
    let round = run(excluded.next_action(start + secs(10)))?;
    assert_eq!(round.accept_token, None);
    assert!(round.triggers.contains(&Trigger::ExclusionsChanged));

    let mut released = after_startup(quiet(), start, held("t1"))?;
    for second in 1_u64..=10 {
        released.local_change(start + secs(second), Some(file(&format!("c{second}.dat"))));
    }
    released.hold_released(start + secs(10));
    let round = run(released.next_action(start + secs(10)))?;
    assert_eq!(round.accept_token, None);
    assert!(round.triggers.contains(&Trigger::HoldReleased));
    Ok(())
}

#[test]
fn an_approval_runs_at_once_and_is_reused_until_the_hold_ends() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(quiet(), start, held("t1"))?;
    scheduler.approval_requested(start + secs(1), "t1".to_owned());
    let approved = run(scheduler.next_action(start + secs(1)))?;
    assert_eq!(approved.accept_token.as_deref(), Some("t1"));
    assert_eq!(approved.triggers, triggers(&[Trigger::Approval]));
    scheduler.round_finished(start + secs(2), transient());

    // The mailbox shows the same request again: not a new trigger, so the retry waits; the
    // hold spacing does not apply while an approval is pending.
    scheduler.approval_requested(start + secs(3), "t1".to_owned());
    assert_eq!(
        scheduler.next_action(start + secs(3)),
        Action::Wait(start + secs(7))
    );
    let retry = run(scheduler.next_action(start + secs(7)))?;
    assert_eq!(retry.accept_token.as_deref(), Some("t1"));
    assert!(retry.triggers.contains(&Trigger::Retry));

    scheduler.round_finished(start + secs(8), completed("e2"));
    assert!(!scheduler.is_held());
    scheduler.local_change(start + secs(8), Some(file("a.txt")));
    assert_eq!(
        run(scheduler.next_action(start + secs(10)))?.accept_token,
        None,
        "a completed round clears the approval"
    );
    Ok(())
}

#[test]
fn a_new_judgment_drops_a_stale_approval() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(quiet(), start, held("t1"))?;
    scheduler.approval_requested(start + secs(1), "t1".to_owned());
    run(scheduler.next_action(start + secs(1)))?;
    // The plan changed before the approval ran.
    scheduler.round_finished(start + secs(2), held("t2"));
    assert!(scheduler.is_held());
    scheduler.local_change(start + secs(3), Some(file("a.txt")));
    let replan = run(scheduler.next_action(start + secs(32)))?;
    assert_eq!(replan.accept_token, None);
    scheduler.round_finished(start + secs(33), held("t2"));

    scheduler.approval_requested(start + secs(40), "t2".to_owned());
    assert_eq!(
        run(scheduler.next_action(start + secs(40)))?
            .accept_token
            .as_deref(),
        Some("t2")
    );
    Ok(())
}

/// A hold whose replan round is running at `start + 30 s` when the mailbox shows `t1`.
fn approval_during_a_replan() -> TestResult<(VaultScheduler, Instant)> {
    let start = Instant::now();
    let mut scheduler = after_startup(quiet(), start, held("t1"))?;
    scheduler.local_change(start + secs(1), Some(file("a.txt")));
    let replan = run(scheduler.next_action(start + secs(30)))?;
    if replan.accept_token.is_some() {
        return Err(format!("unexpected approval in {replan:?}").into());
    }
    scheduler.approval_requested(start + secs(31), "t1".to_owned());
    Ok((scheduler, start))
}

#[test]
fn an_approval_that_arrives_during_a_round_runs_only_if_its_hold_remains() -> TestResult {
    // The plan changed: `t1` is stale and calls no round.
    let (mut changed, start) = approval_during_a_replan()?;
    changed.round_finished(start + secs(32), held("t2"));
    assert_eq!(
        changed.next_action(start + secs(32)),
        Action::Wait(start + secs(32 + 3600))
    );
    changed.approval_requested(start + secs(40), "t2".to_owned());
    assert_eq!(
        run(changed.next_action(start + secs(40)))?
            .accept_token
            .as_deref(),
        Some("t2")
    );

    // The hold went away on its own: nothing left to approve.
    let (mut cleared, start) = approval_during_a_replan()?;
    cleared.round_finished(start + secs(32), completed("e2"));
    assert_eq!(
        cleared.next_action(start + secs(32)),
        Action::Wait(start + secs(32 + 3600))
    );

    // Released by the CLI while the round ran (and failed): one round for the release, without
    // the token.
    let (mut released, start) = approval_during_a_replan()?;
    released.hold_released(start + secs(31));
    released.round_finished(start + secs(32), transient());
    let round = run(released.next_action(start + secs(32)))?;
    assert_eq!(round.triggers, triggers(&[Trigger::HoldReleased]));
    assert_eq!(round.accept_token, None);

    // Same judgment again: the approval runs at once.
    let (mut same, start) = approval_during_a_replan()?;
    same.round_finished(start + secs(32), held("t1"));
    let approved = run(same.next_action(start + secs(32)))?;
    assert_eq!(approved.accept_token.as_deref(), Some("t1"));
    assert_eq!(approved.triggers, triggers(&[Trigger::Approval]));
    Ok(())
}

#[test]
fn a_new_approval_jumps_an_error_backoff_once() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(quiet(), start, completed("e1"))?;
    scheduler.local_change(start, Some(file("a.txt")));
    run(scheduler.next_action(start + secs(2)))?;
    scheduler.round_finished(
        start + secs(2),
        RoundOutcome::Failed(ErrorClass::VaultConfig),
    );

    scheduler.approval_requested(start + secs(10), "t1".to_owned());
    let approved = run(scheduler.next_action(start + secs(10)))?;
    assert_eq!(approved.accept_token.as_deref(), Some("t1"));
    scheduler.round_finished(
        start + secs(11),
        RoundOutcome::Failed(ErrorClass::VaultConfig),
    );
    scheduler.approval_requested(start + secs(15), "t1".to_owned());
    assert_eq!(
        scheduler.next_action(start + secs(15)),
        Action::Wait(start + secs(611))
    );
    Ok(())
}

#[test]
fn a_hold_released_elsewhere_runs_a_round_at_once() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(quiet(), start, held("t1"))?;
    scheduler.approval_requested(start + secs(1), "t1".to_owned());
    run(scheduler.next_action(start + secs(1)))?;
    scheduler.round_finished(start + secs(2), transient());

    // `meari sync --accept` resolved the hold while the daemon was waiting to retry.
    scheduler.hold_released(start + secs(4));
    assert!(!scheduler.is_held());
    let round = run(scheduler.next_action(start + secs(4)))?;
    assert_eq!(round.triggers, triggers(&[Trigger::HoldReleased]));
    assert_eq!(
        round.accept_token, None,
        "the closed issue's token is dropped"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Deferred keys

#[test]
fn a_file_that_keeps_changing_is_deferred_with_growing_waits() -> TestResult {
    let start = Instant::now();
    let log = file("app.log");
    let changing = || RoundOutcome::Failed(ErrorClass::FileChanging(file("app.log")));
    let mut scheduler = after_startup(quiet(), start, changing())?;
    let rerun = run(scheduler.next_action(start))?;
    assert_eq!(rerun.deferred, BTreeSet::from([log.clone()]));
    assert_eq!(rerun.triggers, triggers(&[Trigger::Retry]));
    scheduler.round_finished(start, completed("e1"));
    assert_eq!(scheduler.next_action(start), Action::Wait(start + secs(30)));
    let expired = run(scheduler.next_action(start + secs(30)))?;
    assert_eq!(expired.triggers, triggers(&[Trigger::DeferralExpired]));
    assert_eq!(expired.deferred, BTreeSet::new());

    // Still changing: deferred again for twice as long.
    scheduler.round_finished(start + secs(30), changing());
    assert_eq!(
        run(scheduler.next_action(start + secs(30)))?.deferred,
        BTreeSet::from([log.clone()])
    );
    scheduler.round_finished(start + secs(30), completed("e1"));
    // A write to the file pushes the end to its last write + 30 s and starts no round.
    scheduler.local_change(start + secs(80), Some(log.clone()));
    assert_eq!(
        scheduler.next_action(start + secs(80)),
        Action::Wait(start + secs(110))
    );
    let quiet_again = run(scheduler.next_action(start + secs(110)))?;
    assert_eq!(quiet_again.triggers, triggers(&[Trigger::DeferralExpired]));
    scheduler.round_finished(start + secs(110), completed("e1"));

    // After a clean round with the key no longer deferred, its wait starts over at 30 s.
    scheduler.local_change(start + secs(111), Some(file("other.txt")));
    run(scheduler.next_action(start + secs(113)))?;
    scheduler.round_finished(start + secs(113), changing());
    run(scheduler.next_action(start + secs(113)))?;
    scheduler.round_finished(start + secs(113), completed("e1"));
    assert_eq!(
        scheduler.next_action(start + secs(113)),
        Action::Wait(start + secs(143))
    );
    Ok(())
}

#[test]
fn changes_under_a_deferred_folder_only_push_back_its_end() -> TestResult {
    let start = Instant::now();
    let build = file("build");
    let changing = RoundOutcome::Failed(ErrorClass::FileChanging(build.clone()));
    let mut scheduler = after_startup(quiet(), start, changing)?;
    run(scheduler.next_action(start))?;
    scheduler.round_finished(start, completed("e1"));

    scheduler.local_change(start + secs(20), Some(EntryKey::new("build/obj", "out.o")));
    assert_eq!(
        scheduler.next_action(start + secs(20)),
        Action::Wait(start + secs(50))
    );
    // A path outside it is an ordinary change; the folder stays deferred in that round.
    scheduler.local_change(start + secs(21), Some(file("notes.txt")));
    assert_eq!(
        scheduler.next_action(start + secs(21)),
        Action::Wait(start + secs(23))
    );
    let round = run(scheduler.next_action(start + secs(23)))?;
    assert_eq!(round.triggers, triggers(&[Trigger::LocalChange]));
    assert_eq!(round.deferred, BTreeSet::from([build]));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Safety scans

#[test]
fn safety_scans_run_when_nothing_else_happens() -> TestResult {
    let start = Instant::now();
    let unchanged = PollResult::Found(etag("e1"));
    let mut scheduler = after_startup(SchedulerConfig::default(), start, completed("e1"))?;
    let mut now = start;
    let scan = next_round(&mut scheduler, &mut now, &unchanged, start + secs(3600))?;
    assert_eq!(now, start + secs(900));
    assert_eq!(scan.triggers, triggers(&[Trigger::SafetyScan]));
    scheduler.round_finished(now, completed("e1"));

    // Without file watching the vault is scanned every minute instead.
    scheduler.set_watching(now, false);
    let scanned_at = now;
    let unwatched = next_round(
        &mut scheduler,
        &mut now,
        &unchanged,
        scanned_at + secs(3600),
    )?;
    assert_eq!(now, scanned_at + secs(60));
    assert_eq!(unwatched.triggers, triggers(&[Trigger::SafetyScan]));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Poll requests (M4, interface §6 "폴링 요청(`poll_now`)")

#[test]
fn a_poll_request_polls_at_once_and_the_poll_clears_it() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(SchedulerConfig::default(), start, completed("e1"))?;
    let now = start + secs(3);
    assert_eq!(scheduler.next_action(now), Action::Wait(start + secs(15)));

    scheduler.poll_now(now);
    assert_eq!(scheduler.next_action(now), Action::Poll);
    scheduler.poll_finished(now, PollResult::Found(etag("e1")));
    assert_eq!(
        scheduler.next_action(now),
        Action::Wait(now + secs(15)),
        "the poll cleared the request; the next poll counts from it"
    );

    // A changed manifest is a remote change like any other.
    scheduler.poll_now(now + secs(1));
    assert_eq!(scheduler.next_action(now + secs(1)), Action::Poll);
    scheduler.poll_finished(now + secs(1), PollResult::Found(etag("e2")));
    let round = run(scheduler.next_action(now + secs(1)))?;
    assert_eq!(round.triggers, triggers(&[Trigger::RemoteChange]));
    Ok(())
}

#[test]
fn a_poll_request_skips_the_wait_but_keeps_the_failed_poll_backoff() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(SchedulerConfig::default(), start, completed("e1"))?;
    let mut now = start;
    for gap in [15_u64, 30, 60] {
        now += secs(gap);
        assert_eq!(scheduler.next_action(now), Action::Poll, "{gap} s");
        scheduler.poll_finished(now, PollResult::Failed);
    }
    assert_eq!(scheduler.next_action(now), Action::Wait(now + secs(120)));

    now += secs(1);
    scheduler.poll_now(now);
    assert_eq!(scheduler.next_action(now), Action::Poll);
    scheduler.poll_finished(now, PollResult::Failed);
    assert_eq!(
        scheduler.next_action(now),
        Action::Wait(now + secs(240)),
        "unlike resuming, the backoff goes on doubling"
    );
    Ok(())
}

#[test]
fn a_poll_request_during_a_round_polls_right_after_it() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(quiet(), start, completed("e1"))?;
    scheduler.local_change(start, Some(file("a.txt")));
    let now = start + secs(2);
    run(scheduler.next_action(now))?;

    // The round may have read the manifest before the restore committed.
    scheduler.poll_now(now + secs(1));
    scheduler.round_finished(now + secs(2), completed("e1"));
    assert_eq!(scheduler.next_action(now + secs(2)), Action::Poll);
    scheduler.poll_finished(now + secs(2), PollResult::Found(etag("e1")));
    assert!(
        matches!(scheduler.next_action(now + secs(2)), Action::Wait(at) if at > now + secs(2)),
        "the poll cleared the request"
    );
    Ok(())
}

#[test]
fn a_round_started_after_a_poll_request_clears_it() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(quiet(), start, completed("e1"))?;
    scheduler.local_change(start, Some(file("a.txt")));
    let now = start + secs(2);
    scheduler.poll_now(now);

    // The round comes first and reads the new manifest itself.
    run(scheduler.next_action(now))?;
    scheduler.round_finished(now, completed("e2"));
    assert!(
        matches!(scheduler.next_action(now), Action::Wait(at) if at > now),
        "no extra poll after a round that started after the request"
    );
    Ok(())
}

#[test]
fn a_poll_request_while_held_keeps_the_replan_spacing() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(quiet(), start, held("t1"))?;
    let now = start + secs(1);
    scheduler.poll_now(now);
    assert_eq!(scheduler.next_action(now), Action::Poll);
    scheduler.poll_finished(now, PollResult::Found(etag("e9")));
    assert_eq!(
        scheduler.next_action(now),
        Action::Wait(start + secs(30)),
        "a held vault judges again thirty seconds after the last judgment"
    );
    let round = run(scheduler.next_action(start + secs(30)))?;
    assert!(round.triggers.contains(&Trigger::RemoteChange));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Exclusion rule changes (M7)

#[test]
fn exclusion_change_bypasses_hold_replan_spacing() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(quiet(), start, held("t1"))?;
    let now = start + secs(1);
    assert!(scheduler.is_held());

    scheduler.exclusions_changed(now);
    let round = run(scheduler.next_action(now))?;
    assert_eq!(round.accept_token, None);
    assert_eq!(round.triggers, triggers(&[Trigger::ExclusionsChanged]));
    Ok(())
}

#[test]
fn exclusion_change_bypasses_error_backoff_once_and_re_arms_on_failure() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(quiet(), start, transient())?;
    assert_eq!(scheduler.next_action(start), Action::Wait(start + secs(5)));

    let now = start + secs(1);
    scheduler.exclusions_changed(now);
    let round = run(scheduler.next_action(now))?;
    assert_eq!(round.triggers, triggers(&[Trigger::ExclusionsChanged]));

    // Failing again schedules a fresh error retry wait rather than looping immediately.
    scheduler.round_finished(now, transient());
    assert_eq!(scheduler.next_action(now), Action::Wait(now + secs(10)));
    Ok(())
}

#[test]
fn exclusion_change_during_a_round_runs_immediately_after_it() -> TestResult {
    let start = Instant::now();
    let mut scheduler = after_startup(quiet(), start, completed("e1"))?;
    scheduler.local_change(start, Some(file("a.txt")));
    let now = start + secs(2);
    run(scheduler.next_action(now))?;

    scheduler.exclusions_changed(now + secs(1));
    scheduler.round_finished(now + secs(2), completed("e2"));
    let round = run(scheduler.next_action(now + secs(2)))?;
    assert_eq!(round.triggers, triggers(&[Trigger::ExclusionsChanged]));
    Ok(())
}
