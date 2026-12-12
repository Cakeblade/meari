//! Contract tests for the trash a round measures and the daemon's trash limits
//! (docs/modules/daemon/interface.md §5 "보고", §6 `round_record`; docs/plans/M5.md "M5-e 설계" 3).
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

use std::sync::Arc;

use meari_core::index::{IssueInbox as _, IssueKind, RoundRecord, TrashCheck};
use meari_core::policy::SafetyThresholds;
use meari_core::storage::ETag;
use meari_engine::daemon::outcome::{TrashLimits, round_record};
use meari_engine::daemon::runtime::RuntimeConfig;
use meari_engine::sync::{EngineError, SyncOptions, SyncOutcome, SyncReport, TrashUsage};

use daemon_support::{LoopOptions, VaultLoop, eventually, memory, secs, test_config};
use round_support::{Device, TestResult, VAULT, options, unlimited};

fn usage(entries: u64, bytes: u64) -> TrashUsage {
    TrashUsage { entries, bytes }
}

fn completed_with(trash: TrashUsage) -> SyncReport {
    SyncReport {
        outcome: SyncOutcome::Completed,
        uploaded: 0,
        downloaded: 0,
        local_deleted: 0,
        remote_trashed: 0,
        conflicts: 0,
        base_updated: 0,
        skipped: Vec::new(),
        unrepresentable: Vec::new(),
        conflict_copies: Vec::new(),
        final_etag: Some(ETag("\"e1\"".to_owned())),
        trash,
    }
}

fn trash_of(record: Option<RoundRecord>) -> TestResult<Option<TrashCheck>> {
    match record {
        Some(RoundRecord::Completed { trash, .. }) => Ok(trash),
        other => Err(format!("not a completed round: {other:?}").into()),
    }
}

// ---- The trash a round reports (§5) ----

#[tokio::test]
async fn a_round_reports_the_trash_of_the_manifest_it_committed() -> TestResult {
    let remote = memory();
    let device = Device::new("pc-a", Arc::clone(&remote))?;
    device.write("a.txt", b"12345")?;
    device.write("b.txt", b"1234567")?;
    device.write("c.txt", b"c")?;
    let first = device.sync().await?;
    assert_eq!(first.trash, usage(0, 0), "a first commit has no trash");

    device.remove("a.txt")?;
    device.remove("b.txt")?;
    let deleted = device.sync().await?;
    assert_eq!(deleted.remote_trashed, 2);
    assert_eq!(
        deleted.trash,
        usage(2, 12),
        "the two deleted files, 5 + 7 bytes"
    );
    Ok(())
}

#[tokio::test]
async fn a_round_that_only_reads_reports_the_trash_it_read() -> TestResult {
    let remote = memory();
    let writer = Device::new("pc-a", Arc::clone(&remote))?;
    writer.write("a.txt", b"12345")?;
    writer.write("b.txt", b"1234567")?;
    writer.sync().await?;
    writer.remove("a.txt")?;
    writer.sync().await?;

    let unchanged = writer.sync().await?;
    assert_eq!(unchanged.trash, usage(1, 5), "no commit, the manifest read");

    let reader = Device::new("pc-b", Arc::clone(&remote))?;
    let downloaded = reader.sync().await?;
    assert_eq!(downloaded.downloaded, 1);
    assert_eq!(downloaded.trash, usage(1, 5));
    Ok(())
}

#[tokio::test]
async fn a_held_round_reports_the_trash_it_read() -> TestResult {
    let remote = memory();
    let device = Device::new("pc-a", Arc::clone(&remote))?;
    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        device.write(name, b"1234")?;
    }
    device.sync().await?;
    device.remove("a.txt")?;
    device.sync().await?;

    for name in ["b.txt", "c.txt", "d.txt"] {
        device.remove(name)?;
    }
    let held = device
        .sync_with(&SyncOptions {
            safety_limits: SafetyThresholds {
                max_batch_delete_count: 2,
                ..unlimited()
            },
            ..options("pc-a")
        })
        .await?;
    assert!(
        matches!(held.outcome, SyncOutcome::NeedsApproval { .. }),
        "{:?}",
        held.outcome
    );
    assert_eq!(
        held.trash,
        usage(1, 4),
        "the trash before the held deletions"
    );
    Ok(())
}

#[tokio::test]
async fn a_vault_without_a_manifest_reports_an_empty_trash() -> TestResult {
    let device = Device::new("pc-a", memory())?;
    let report = device.sync().await?;
    assert_eq!(report.trash, usage(0, 0));
    Ok(())
}

// ---- Limits and the round record (§6) ----

#[test]
fn the_default_limits_are_a_thousand_entries_or_one_gib() {
    assert_eq!(
        TrashLimits::default(),
        TrashLimits {
            max_entries: 1_000,
            max_bytes: 1_073_741_824,
        }
    );
}

#[test]
fn a_trash_is_over_the_limit_only_past_either_maximum() -> TestResult {
    let limits = TrashLimits {
        max_entries: 2,
        max_bytes: 100,
    };
    let cases = [
        (usage(2, 100), false),
        (usage(0, 0), false),
        (usage(3, 0), true),
        (usage(0, 101), true),
        (usage(u64::MAX, u64::MAX), true),
    ];
    for (trash, over_limit) in cases {
        let check = trash_of(round_record(&Ok(completed_with(trash)), 7, Some(&limits)))?;
        assert_eq!(
            check,
            Some(TrashCheck {
                over_limit,
                detail: format!(
                    "trash holds {} entries, {} bytes; the limit is 2 entries or 100 bytes",
                    trash.entries, trash.bytes
                ),
            }),
            "{trash:?}"
        );
    }
    Ok(())
}

#[test]
fn rounds_recorded_without_limits_do_not_measure_the_trash() -> TestResult {
    let check = trash_of(round_record(&Ok(completed_with(usage(5_000, 0))), 7, None))?;
    assert_eq!(check, None, "CLI sync passes no limits");
    Ok(())
}

#[test]
fn limits_change_nothing_but_completed_rounds() {
    let limits = TrashLimits::default();
    let failed: Result<SyncReport, EngineError> = Err(EngineError::Cancelled);
    assert_eq!(round_record(&failed, 7, Some(&limits)), None);
    let mut report = completed_with(usage(5_000, 0));
    report.outcome = SyncOutcome::NeedsApproval {
        reasons: Vec::new(),
        token: "aaaaaaaaaaaa".to_owned(),
    };
    let held: Result<SyncReport, EngineError> = Ok(report);
    assert_eq!(
        round_record(&held, 7, Some(&limits)),
        round_record(&held, 7, None),
        "a hold records the same with or without limits"
    );
}

// ---- The vault loop records the trash against its limits ----

#[tokio::test(start_paused = true)]
async fn a_daemon_round_opens_a_trash_issue_past_the_limit() -> TestResult {
    let remote = memory();
    // Another device leaves two files in the trash.
    let other = Device::new("pc-b", Arc::clone(&remote))?;
    other.write("a.txt", b"12345")?;
    other.write("b.txt", b"1234567")?;
    other.write("c.txt", b"c")?;
    other.sync().await?;
    other.remove("a.txt")?;
    other.remove("b.txt")?;
    other.sync().await?;

    let device = Device::new("pc-a", Arc::clone(&remote))?;
    let mut config = test_config();
    config.trash_limits = TrashLimits {
        max_entries: 1,
        max_bytes: u64::MAX,
    };
    let running = VaultLoop::start(
        device,
        remote,
        LoopOptions {
            config,
            ..LoopOptions::default()
        },
    )?;
    eventually("a trash issue", secs(10), async || {
        Ok(!running.open_issues(IssueKind::TrashThreshold)?.is_empty())
    })
    .await?;
    let issues = running.open_issues(IssueKind::TrashThreshold)?;
    let issue = issues.first().ok_or("trash issue")?;
    assert_eq!(issue.vault_id, VAULT);
    assert_eq!(issue.target_path, "");
    assert_eq!(
        issue.detail_msg,
        format!(
            "trash holds 2 entries, 12 bytes; the limit is 1 entries or {} bytes",
            u64::MAX
        )
    );
    assert_eq!(running.device.index.list_issues(false)?.len(), 1);
    running.stop().await?;
    Ok(())
}

#[test]
fn the_runtime_measures_against_the_default_limits() {
    let config = RuntimeConfig::default();
    assert_eq!(config.trash_limits, TrashLimits::default());
}
