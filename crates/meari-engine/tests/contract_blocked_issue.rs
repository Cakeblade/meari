//! Contract tests for the blocked paths a round reports (docs/modules/daemon/interface.md §6
//! `round_record`, §2 rule 7; docs/plans/M5.md "M5-f 설계" 3): which skips become blocked paths,
//! their fixed wording, when a round leaves blocked paths unmeasured, and the issue a remote name
//! this device cannot use opens and closes, in a plain round and in the vault loop.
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

use std::io::Cursor;
use std::sync::Arc;

use meari_core::index::{
    BlockedPath, BlockedReason, IssueInbox as _, IssueKind, IssueResolution, RoundRecord,
    StateIndex as _,
};
use meari_core::model::{
    EntryKey, ManifestEntry, TaggedHash, VaultManifest, hash_algo, manifest_object_key,
};
use meari_core::names::NameProblem;
use meari_core::storage::{ETag, ObjectStore, WriteCondition};
use meari_engine::daemon::outcome::round_record;
use meari_engine::round::{SkipReason, SkippedEntry};
use meari_engine::sync::{EngineError, SyncOutcome, SyncReport, TrashUsage};

use daemon_support::{LoopOptions, VaultLoop, eventually, memory, secs};
use round_support::{Device, TestResult, VAULT, encode};

const CASE: &str = "another entry in this folder differs only in letter case; rename one of them";
const NOT_UTF8: &str = "this name is not valid UTF-8 and cannot be synced; rename it";
const BAD: &str = "bad\u{0}name.txt";

fn invalid(problem: &str) -> String {
    format!(
        "this name cannot be used on this device ({problem}); rename it on the device that created it"
    )
}

fn skip(parent: &str, name: &str, reason: SkipReason) -> SkippedEntry {
    SkippedEntry {
        key: EntryKey::new(parent, name),
        reason,
    }
}

fn report(skipped: Vec<SkippedEntry>, unrepresentable: Vec<String>) -> SyncReport {
    SyncReport {
        outcome: SyncOutcome::Completed,
        uploaded: 0,
        downloaded: 0,
        local_deleted: 0,
        remote_trashed: 0,
        conflicts: 0,
        base_updated: 0,
        skipped,
        unrepresentable,
        conflict_copies: Vec::new(),
        final_etag: Some(ETag("\"e1\"".to_owned())),
        trash: TrashUsage::default(),
    }
}

fn blocked_of(report: SyncReport) -> TestResult<Option<Vec<BlockedPath>>> {
    let result: Result<SyncReport, EngineError> = Ok(report);
    match round_record(&result, 7, None) {
        Some(RoundRecord::Completed { blocked, .. }) => Ok(blocked),
        other => Err(format!("not a completed round: {other:?}").into()),
    }
}

fn path(path: &str, reason: BlockedReason, detail: &str) -> BlockedPath {
    BlockedPath {
        path: path.to_owned(),
        reason,
        detail: detail.to_owned(),
    }
}

// ---- Which skips are blocked paths (pure) ----

#[test]
fn only_the_skips_a_user_must_fix_become_blocked_paths() -> TestResult {
    let skipped = vec![
        skip(
            "",
            "a:b.txt",
            SkipReason::InvalidName(NameProblem::ReservedCharacter(':')),
        ),
        skip("", "busy.txt", SkipReason::ChangedBeforeApply),
        skip("", "link", SkipReason::Symlink),
        skip("", "lost.txt", SkipReason::Cancelled),
        skip("", "odd.txt", SkipReason::Undecidable),
        skip("", "slow.txt", SkipReason::Io("disk is busy".to_owned())),
        skip("docs", "Notes.txt", SkipReason::CaseCollision),
        skip(
            "video",
            "big.iso",
            SkipReason::FileTooLarge {
                size: 90_000_000_000,
                limit: 83_886_080_000,
            },
        ),
    ];
    let blocked = blocked_of(report(skipped, vec!["bad\u{FFFD}.txt".to_owned()]))?;
    assert_eq!(
        blocked,
        Some(vec![
            path(
                "a:b.txt",
                BlockedReason::InvalidName,
                &invalid("contains ':'")
            ),
            path("bad\u{FFFD}.txt", BlockedReason::InvalidName, NOT_UTF8),
            path("docs/Notes.txt", BlockedReason::CaseCollision, CASE),
            path(
                "video/big.iso",
                BlockedReason::FileTooLarge,
                "this file is larger than the sync limit (90000000000 bytes, limit 83886080000 bytes)",
            ),
        ]),
        "in path order"
    );
    Ok(())
}

#[test]
fn every_name_problem_has_its_own_words() -> TestResult {
    let table = [
        (NameProblem::Empty, "is empty"),
        (NameProblem::DotOrDotDot, "is . or .."),
        (NameProblem::Separator, "contains a path separator"),
        (NameProblem::Nul, "contains a NUL character"),
        (NameProblem::ReservedCharacter('?'), "contains '?'"),
        (
            NameProblem::ControlCharacter,
            "contains a control character",
        ),
        (NameProblem::ReservedDeviceName, "is a reserved device name"),
        (NameProblem::TrailingDotOrSpace, "ends with a dot or space"),
    ];
    for (problem, words) in table {
        let blocked = blocked_of(report(
            vec![skip("", "x", SkipReason::InvalidName(problem))],
            Vec::new(),
        ))?;
        assert_eq!(
            blocked,
            Some(vec![path("x", BlockedReason::InvalidName, &invalid(words))]),
            "{problem:?}"
        );
    }
    Ok(())
}

#[test]
fn a_path_in_both_lists_counts_once() -> TestResult {
    let blocked = blocked_of(report(
        vec![skip("", "x.txt", SkipReason::CaseCollision)],
        vec!["x.txt".to_owned()],
    ))?;
    assert_eq!(
        blocked,
        Some(vec![path("x.txt", BlockedReason::CaseCollision, CASE)]),
        "the skip comes first"
    );
    Ok(())
}

#[test]
fn a_round_with_nothing_blocked_reports_an_empty_list() -> TestResult {
    assert_eq!(
        blocked_of(report(Vec::new(), Vec::new()))?,
        Some(Vec::new())
    );
    Ok(())
}

#[test]
fn deferred_or_unreadable_keys_leave_blocked_paths_unmeasured() -> TestResult {
    for reason in [SkipReason::Deferred, SkipReason::Unreadable] {
        let blocked = blocked_of(report(
            vec![
                skip(
                    "",
                    "a:b.txt",
                    SkipReason::InvalidName(NameProblem::ReservedCharacter(':')),
                ),
                skip("logs", "app.log", reason.clone()),
            ],
            Vec::new(),
        ))?;
        assert_eq!(
            blocked, None,
            "{reason:?}: the round did not see everything"
        );
    }
    Ok(())
}

// ---- A remote name this device cannot use (rounds) ----

/// Writes the test vault's remote manifest with one file named `name` (as another device would;
/// its content does not matter, the name keeps it from being downloaded).
async fn remote_with(store: &dyn ObjectStore, names: &[&str]) -> TestResult {
    let manifest = VaultManifest {
        updated_at_ms: 1_000,
        writer_device: "pc-b".to_owned(),
        entries: names
            .iter()
            .map(|name| ManifestEntry {
                parent_dir: String::new(),
                name: (*name).to_owned(),
                is_dir: false,
                blob_hash: Some(TaggedHash::new(hash_algo::BLAKE3, vec![7; 32])),
                size: 1,
                mtime_ns: 0,
            })
            .collect(),
        trash: Vec::new(),
    };
    let bytes = encode(&manifest)?;
    store
        .put_stream(
            &manifest_object_key(VAULT),
            Box::pin(Cursor::new(bytes.clone())),
            u64::try_from(bytes.len())?,
            WriteCondition::Unconditional,
        )
        .await?;
    Ok(())
}

async fn sync_and_record(device: &Device) -> TestResult {
    let result = device.sync().await;
    let record = round_record(&result, 1, None).ok_or("nothing to record")?;
    device.index.record_round(VAULT, &record)?;
    Ok(())
}

fn open_blocked(device: &Device) -> TestResult<Vec<meari_core::index::InboxIssue>> {
    Ok(device
        .index
        .list_issues(false)?
        .into_iter()
        .filter(|issue| issue.kind == IssueKind::Blocked)
        .collect())
}

#[tokio::test]
async fn a_remote_name_this_device_cannot_use_is_an_issue_until_it_is_renamed() -> TestResult {
    let store = memory();
    let device = Device::new("pc-a", Arc::clone(&store))?;
    remote_with(store.as_ref(), &[BAD]).await?;

    sync_and_record(&device).await?;
    let open = open_blocked(&device)?;
    let issue = open.first().ok_or("no blocked issue")?;
    assert_eq!(open.len(), 1);
    assert_eq!(issue.target_path, BAD);
    assert_eq!(issue.detail_msg, invalid("contains a NUL character"));

    // The other device renames it away: the next round closes the issue.
    remote_with(store.as_ref(), &[]).await?;
    sync_and_record(&device).await?;
    assert!(open_blocked(&device)?.is_empty(), "closed");
    let closed = device
        .index
        .get_issue(issue.issue_id)?
        .ok_or("issue gone")?;
    assert_eq!(closed.resolution, Some(IssueResolution::Completed));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn the_vault_loop_records_blocked_paths_too() -> TestResult {
    let store = memory();
    remote_with(store.as_ref(), &[BAD]).await?;
    let device = Device::new("pc-a", Arc::clone(&store))?;
    let running = VaultLoop::start(device, Arc::clone(&store), LoopOptions::default())?;
    eventually("a blocked issue", secs(10), async || {
        Ok(!running.open_issues(IssueKind::Blocked)?.is_empty())
    })
    .await?;

    remote_with(store.as_ref(), &[]).await?;
    eventually(
        "the issue closes after the next poll",
        secs(120),
        async || Ok(running.open_issues(IssueKind::Blocked)?.is_empty()),
    )
    .await?;
    running.stop().await?;
    Ok(())
}
