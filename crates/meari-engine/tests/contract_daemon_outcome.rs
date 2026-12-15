//! Contract tests for the daemon's error classification and round results
//! (docs/modules/daemon/interface.md §6 "순수 판단 API", "오류 분류"; docs/plans/M3.md M3-c).

use std::io;

use meari_core::index::{ConflictCopyRecord, IndexError, RemoteIdentity, RoundRecord};
use meari_core::model::EntryKey;
use meari_core::names::NameProblem;
use meari_core::policy::HoldReason;
use meari_core::storage::{CodecError, ETag, StorageError};
use meari_engine::daemon::outcome::{
    CONFLICT_COPY_DETAIL, ErrorClass, RoundOutcome, classify, describe_approval_reason,
    round_outcome, round_record,
};
use meari_engine::round::{ApprovalReason, RoundError, SkipReason, SkippedEntry};
use meari_engine::sync::{EngineError, SyncOutcome, SyncReport, TrashUsage};

fn key(parent: &str, name: &str) -> EntryKey {
    EntryKey::new(parent, name)
}

fn etag() -> ETag {
    ETag("\"e1\"".to_owned())
}

fn report(outcome: SyncOutcome, skipped: Vec<SkippedEntry>) -> SyncReport {
    SyncReport {
        outcome,
        uploaded: 0,
        downloaded: 0,
        local_deleted: 0,
        remote_trashed: 0,
        conflicts: 0,
        base_updated: 0,
        skipped,
        unrepresentable: Vec::new(),
        conflict_copies: Vec::new(),
        final_etag: Some(etag()),
        trash: TrashUsage::default(),
    }
}

fn hold(reason: HoldReason, summary_path: &str) -> ApprovalReason {
    ApprovalReason::Hold {
        reason,
        affected_count: 250,
        affected_bytes: 1_048_576,
        summary_path: summary_path.to_owned(),
    }
}

#[test]
fn every_engine_error_has_a_class() {
    let file = key("docs", "a.txt");
    let remote = RemoteIdentity::new("https://account.r2.example.com", "meari-test");
    let table = [
        (
            EngineError::Storage(StorageError::NotFound),
            ErrorClass::Transient,
        ),
        (
            EngineError::Storage(StorageError::PreconditionFailed),
            ErrorClass::Transient,
        ),
        (
            EngineError::Storage(StorageError::TransientNetwork("reset".to_owned())),
            ErrorClass::Transient,
        ),
        (
            EngineError::Storage(StorageError::Other("503".to_owned())),
            ErrorClass::Transient,
        ),
        (
            EngineError::Storage(StorageError::Unauthorized("expired token".to_owned())),
            ErrorClass::VaultConfig,
        ),
        (
            EngineError::Codec(CodecError::ManifestTooLarge { limit: 1 }),
            ErrorClass::VaultConfig,
        ),
        (
            EngineError::Index(IndexError::Backend("database is locked".to_owned())),
            ErrorClass::Transient,
        ),
        // M6: the vault was disconnected; its loop ends instead of retrying.
        (
            EngineError::Index(IndexError::VaultNotFound("papers".to_owned())),
            ErrorClass::VaultRemoved,
        ),
        (
            EngineError::Index(IndexError::IssueNotFound(1)),
            ErrorClass::VaultConfig,
        ),
        (
            EngineError::Io(io::Error::other("disk")),
            ErrorClass::Transient,
        ),
        (
            EngineError::VaultNotFound("papers".to_owned()),
            ErrorClass::VaultRemoved,
        ),
        (
            EngineError::RootMissing(r"D:\Vault".to_owned()),
            ErrorClass::VaultConfig,
        ),
        (
            EngineError::RemoteMismatch {
                registered: remote.clone(),
                configured: RemoteIdentity::new("https://account.r2.example.com", "other"),
            },
            ErrorClass::VaultConfig,
        ),
        (
            EngineError::CommitContention { attempts: 3 },
            ErrorClass::Transient,
        ),
        (
            EngineError::FileChangedDuringUpload { key: file.clone() },
            ErrorClass::FileChanging(file.clone()),
        ),
        (
            EngineError::InvalidDeviceName {
                name: "a/b".to_owned(),
                problem: NameProblem::Separator,
            },
            ErrorClass::VaultConfig,
        ),
        (EngineError::Cancelled, ErrorClass::Cancelled),
        (
            EngineError::Round(RoundError::MissingHash(file)),
            ErrorClass::VaultConfig,
        ),
    ];
    for (error, class) in table {
        assert_eq!(classify(&error), class, "{error:?}");
    }
}

#[test]
fn skips_that_may_clear_soon_ask_for_an_early_retry() {
    let quiet = round_outcome(&Ok(report(SyncOutcome::Completed, Vec::new())));
    assert_eq!(
        quiet,
        RoundOutcome::Completed {
            etag: Some(etag()),
            retry_soon: false
        }
    );
    let table = [
        (SkipReason::ChangedBeforeApply, true),
        (SkipReason::Io("blob missing".to_owned()), true),
        (SkipReason::Undecidable, true),
        (SkipReason::Unreadable, true),
        (SkipReason::Cancelled, true),
        (SkipReason::Symlink, false),
        (
            SkipReason::InvalidName(NameProblem::ReservedCharacter(':')),
            false,
        ),
        (SkipReason::CaseCollision, false),
        (SkipReason::FileTooLarge { size: 2, limit: 1 }, false),
        (SkipReason::Deferred, false),
        (SkipReason::ConflictCopyExcluded, false),
    ];
    for (reason, retry_soon) in table {
        let skipped = vec![
            SkippedEntry {
                key: key("", "steady.lnk"),
                reason: SkipReason::Symlink,
            },
            SkippedEntry {
                key: key("", "a.txt"),
                reason: reason.clone(),
            },
        ];
        assert_eq!(
            round_outcome(&Ok(report(SyncOutcome::Completed, skipped))),
            RoundOutcome::Completed {
                etag: Some(etag()),
                retry_soon
            },
            "{reason:?}"
        );
    }
}

#[test]
fn approvals_and_errors_are_read_for_the_scheduler() {
    let waiting = report(
        SyncOutcome::NeedsApproval {
            reasons: vec![ApprovalReason::EmptyLocal { base_count: 3 }],
            token: "0123456789ab".to_owned(),
        },
        Vec::new(),
    );
    assert_eq!(
        round_outcome(&Ok(waiting)),
        RoundOutcome::NeedsApproval {
            etag: Some(etag()),
            token: "0123456789ab".to_owned()
        }
    );
    assert_eq!(
        round_outcome(&Err(EngineError::CommitContention { attempts: 3 })),
        RoundOutcome::Failed(ErrorClass::Transient)
    );
    let file = key("", "log.txt");
    assert_eq!(
        round_outcome(&Err(EngineError::FileChangedDuringUpload {
            key: file.clone()
        })),
        RoundOutcome::Failed(ErrorClass::FileChanging(file))
    );
    assert_eq!(
        round_outcome(&Err(EngineError::Cancelled)),
        RoundOutcome::Failed(ErrorClass::Cancelled)
    );
    assert_eq!(
        round_outcome(&Err(EngineError::VaultNotFound("papers".to_owned()))),
        RoundOutcome::Failed(ErrorClass::VaultRemoved)
    );
}

#[test]
fn round_results_become_index_records() {
    let mut done = report(SyncOutcome::Completed, Vec::new());
    done.conflict_copies = vec![key("", "b (pc-b).txt"), key("docs", "a (pc-b).txt")];
    assert_eq!(
        round_record(&Ok(done), 7, None),
        Some(RoundRecord::Completed {
            at_ms: 7,
            conflict_copies: vec![
                ConflictCopyRecord {
                    copy_path: "b (pc-b).txt".to_owned(),
                    detail: CONFLICT_COPY_DETAIL.to_owned(),
                },
                ConflictCopyRecord {
                    copy_path: "docs/a (pc-b).txt".to_owned(),
                    detail: CONFLICT_COPY_DETAIL.to_owned(),
                },
            ],
            trash: None,
            // M5-f: nothing blocked in this report, so an empty (measured) list.
            blocked: Some(Vec::new()),
        })
    );

    let held = report(
        SyncOutcome::NeedsApproval {
            reasons: vec![
                ApprovalReason::EmptyLocal { base_count: 3 },
                hold(HoldReason::MassDelete, "docs/old"),
            ],
            token: "0123456789ab".to_owned(),
        },
        Vec::new(),
    );
    assert_eq!(
        round_record(&Ok(held), 8, None),
        Some(RoundRecord::NeedsApproval {
            at_ms: 8,
            token: "0123456789ab".to_owned(),
            target_path: "docs/old".to_owned(),
            detail: "local folder is empty but 3 entries were synced before; \
                     mass delete: 250 entries, 1048576 bytes under docs/old"
                .to_owned(),
            excludable: false,
        })
    );
    let emptied = report(
        SyncOutcome::NeedsApproval {
            reasons: vec![ApprovalReason::EmptyRemote { base_count: 2 }],
            token: "ba9876543210".to_owned(),
        },
        Vec::new(),
    );
    assert!(
        matches!(
            round_record(&Ok(emptied), 9, None),
            Some(RoundRecord::NeedsApproval { target_path, .. }) if target_path.is_empty()
        ),
        "without a hold reason the target is the vault root"
    );

    assert_eq!(round_record(&Err(EngineError::Cancelled), 10, None), None);
    // M6: a removed vault has no row to record on.
    for error in [
        EngineError::VaultNotFound("papers".to_owned()),
        EngineError::Index(IndexError::VaultNotFound("papers".to_owned())),
    ] {
        assert_eq!(round_record(&Err(error), 10, None), None);
    }
    let error = EngineError::RootMissing(r"D:\Vault".to_owned());
    let message = error.to_string();
    assert_eq!(
        round_record(&Err(error), 11, None),
        Some(RoundRecord::Failed { message })
    );
}

#[test]
fn approval_reasons_read_like_the_cli_report() {
    let table = [
        (
            ApprovalReason::EmptyLocal { base_count: 1 },
            "local folder is empty but 1 entries were synced before",
        ),
        (
            ApprovalReason::EmptyRemote { base_count: 2 },
            "remote manifest is empty but 2 entries were synced before",
        ),
        (
            hold(HoldReason::MassCreate, "docs/old"),
            "mass create: 250 entries, 1048576 bytes under docs/old",
        ),
        (
            hold(HoldReason::MassUploadBytes, "docs/old"),
            "mass upload: 250 entries, 1048576 bytes under docs/old",
        ),
        (
            hold(HoldReason::MassDelete, ""),
            "mass delete: 250 entries, 1048576 bytes under the vault root",
        ),
    ];
    for (reason, text) in table {
        assert_eq!(describe_approval_reason(&reason), text, "{reason:?}");
    }
}

#[test]
fn conflict_copy_excluded_is_not_a_blocked_issue() {
    let done = report(
        SyncOutcome::Completed,
        vec![SkippedEntry {
            key: key("docs", "notes.txt"),
            reason: SkipReason::ConflictCopyExcluded,
        }],
    );
    assert_eq!(
        round_record(&Ok(done), 12, None),
        Some(RoundRecord::Completed {
            at_ms: 12,
            conflict_copies: Vec::new(),
            trash: None,
            blocked: Some(Vec::new()),
        })
    );
}

#[test]
fn excludable_flag_only_allows_single_valid_create_or_upload_hold() {
    let cases = [
        (
            vec![hold(HoldReason::MassCreate, "project/build_out")],
            true,
        ),
        (vec![hold(HoldReason::MassUploadBytes, "big.bin")], true),
        (vec![hold(HoldReason::MassCreate, "")], false),
        (vec![hold(HoldReason::MassUploadBytes, "")], false),
        (vec![hold(HoldReason::MassCreate, "project/*")], false),
        (vec![hold(HoldReason::MassCreate, "!dir")], false),
        (vec![hold(HoldReason::MassCreate, "a//b")], false),
        (vec![hold(HoldReason::MassDelete, "docs/old")], false),
        (vec![ApprovalReason::EmptyLocal { base_count: 3 }], false),
        (vec![ApprovalReason::EmptyRemote { base_count: 3 }], false),
        (
            vec![
                hold(HoldReason::MassCreate, "project/build_out"),
                ApprovalReason::EmptyLocal { base_count: 3 },
            ],
            false,
        ),
        (
            vec![
                hold(HoldReason::MassCreate, "a"),
                hold(HoldReason::MassUploadBytes, "b"),
            ],
            false,
        ),
    ];
    for (reasons, expected) in cases {
        let held = report(
            SyncOutcome::NeedsApproval {
                reasons: reasons.clone(),
                token: "0123456789ab".to_owned(),
            },
            Vec::new(),
        );
        let record = round_record(&Ok(held), 15, None);
        assert!(
            matches!(
                record,
                Some(RoundRecord::NeedsApproval { excludable, .. }) if excludable == expected
            ),
            "unexpected excludable flag for {reasons:?}: {record:?}"
        );
    }
}
