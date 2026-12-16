//! Error classification and the reading and recording of a finished round
//! (`docs/modules/daemon/interface.md` §6). Shared by the daemon and the CLI `sync` command.

use std::collections::BTreeMap;

use meari_core::builtin::ExclusionRule;
use meari_core::index::{
    BlockedPath, BlockedReason, ConflictCopyRecord, IndexError, RoundRecord, TrashCheck,
};
use meari_core::model::EntryKey;
use meari_core::names::NameProblem;
use meari_core::policy::HoldReason;
use meari_core::storage::{CodecError, ETag, StorageError};

use crate::round::{ApprovalReason, RoundError, SkipReason};
use crate::sync::{EngineError, SyncOutcome, SyncReport, TrashUsage};

/// Detail recorded with every conflict copy issue.
pub const CONFLICT_COPY_DETAIL: &str =
    "this device's version was kept as a conflict copy; the original now holds the other version";

/// Trash usage above either limit opens an issue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrashLimits {
    /// Maximum number of trash entries before raising an issue.
    pub max_entries: u64,
    /// Maximum total trash size in bytes before raising an issue.
    pub max_bytes: u64,
}

impl Default for TrashLimits {
    fn default() -> Self {
        Self {
            max_entries: 1_000,
            max_bytes: 1_073_741_824,
        }
    }
}

/// How the daemon treats an engine error (interface §6 "오류 분류").
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ErrorClass {
    /// Network, 5xx/429, contention, I/O, index backend: retry with a growing delay.
    Transient,
    /// A vault-level setting or data problem: record it and check again every 10 minutes.
    VaultConfig,
    /// The vault is no longer registered: stop its loop.
    VaultRemoved,
    /// A file kept changing during upload: defer it and run again at once.
    FileChanging(EntryKey),
    /// The round was cancelled (shutdown).
    Cancelled,
}

/// What a finished (or skipped) round means for the scheduler.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoundOutcome {
    /// The round ran to the end.
    Completed {
        /// Manifest tag observed by the round.
        etag: Option<ETag>,
        /// Keys were skipped for reasons that may clear soon (locks, changes, I/O).
        retry_soon: bool,
    },
    /// The round stopped for approval before making changes.
    NeedsApproval {
        /// Manifest tag observed during planning.
        etag: Option<ETag>,
        /// Token that approves the plan.
        token: String,
    },
    /// The round ended with a classified engine error.
    Failed(ErrorClass),
    /// The vault lock was held by another process, so the round did not run.
    LockBusy,
}

/// Classifies an engine error. Written as a `match` without `_` so a new variant forces a
/// decision.
pub fn classify(error: &EngineError) -> ErrorClass {
    match error {
        EngineError::Storage(
            StorageError::NotFound
            | StorageError::PreconditionFailed
            | StorageError::TransientNetwork(..)
            | StorageError::Other(..),
        )
        | EngineError::Index(IndexError::Backend(..))
        | EngineError::Io(..)
        | EngineError::CommitContention { .. } => ErrorClass::Transient,
        EngineError::Storage(StorageError::Unauthorized(..))
        | EngineError::Codec(
            CodecError::TruncatedHeader
            | CodecError::InvalidMagic
            | CodecError::UnsupportedSchemaVersion(..)
            | CodecError::UnsupportedSerializer(..)
            | CodecError::UnsupportedCompressor(..)
            | CodecError::Serialization(..)
            | CodecError::Compression(..)
            | CodecError::DuplicateEntry { .. }
            | CodecError::ManifestTooLarge { .. },
        )
        | EngineError::Index(
            IndexError::OverlappingVaultPath(..)
            | IndexError::InvalidVaultPath(..)
            | IndexError::VaultAlreadyExists(..)
            | IndexError::IssueNotFound(..)
            | IndexError::IssueClosed { .. }
            | IndexError::IssueActionNotAllowed { .. }
            | IndexError::InvalidExclusionRule(..)
            | IndexError::ExclusionLimitExceeded { .. },
        )
        | EngineError::RootMissing(..)
        | EngineError::RemoteMismatch { .. }
        | EngineError::InvalidDeviceName { .. }
        | EngineError::Round(RoundError::MissingHash(..)) => ErrorClass::VaultConfig,
        EngineError::VaultNotFound(..) | EngineError::Index(IndexError::VaultNotFound(..)) => {
            ErrorClass::VaultRemoved
        }
        EngineError::FileChangedDuringUpload { key } => ErrorClass::FileChanging(key.clone()),
        EngineError::Cancelled => ErrorClass::Cancelled,
    }
}

/// Reads a round result for the scheduler.
pub fn round_outcome(result: &Result<SyncReport, EngineError>) -> RoundOutcome {
    let report = match result {
        Ok(report) => report,
        Err(error) => return RoundOutcome::Failed(classify(error)),
    };
    let etag = report.final_etag.clone();
    match &report.outcome {
        SyncOutcome::Completed => RoundOutcome::Completed {
            etag,
            retry_soon: report
                .skipped
                .iter()
                .any(|skip| may_clear_soon(&skip.reason)),
        },
        SyncOutcome::NeedsApproval { token, .. } => RoundOutcome::NeedsApproval {
            etag,
            token: token.clone(),
        },
    }
}

fn may_clear_soon(reason: &SkipReason) -> bool {
    match reason {
        SkipReason::ChangedBeforeApply
        | SkipReason::Io(..)
        | SkipReason::Undecidable
        | SkipReason::Unreadable
        | SkipReason::Cancelled => true,
        SkipReason::Symlink
        | SkipReason::InvalidName(..)
        | SkipReason::CaseCollision
        | SkipReason::FileTooLarge { .. }
        | SkipReason::Deferred
        | SkipReason::ConflictCopyExcluded => false,
    }
}

/// The index bookkeeping of a round result. Cancelled and removed vault rounds have no record.
pub fn round_record(
    result: &Result<SyncReport, EngineError>,
    at_ms: i64,
    trash_limits: Option<&TrashLimits>,
) -> Option<RoundRecord> {
    let report = match result {
        Ok(report) => report,
        Err(
            EngineError::Cancelled
            | EngineError::VaultNotFound(..)
            | EngineError::Index(IndexError::VaultNotFound(..)),
        ) => return None,
        Err(error) => {
            return Some(RoundRecord::Failed {
                message: error.to_string(),
            });
        }
    };
    Some(match &report.outcome {
        SyncOutcome::Completed => RoundRecord::Completed {
            at_ms,
            conflict_copies: report
                .conflict_copies
                .iter()
                .map(|key| ConflictCopyRecord {
                    copy_path: key.to_rel_path(),
                    detail: CONFLICT_COPY_DETAIL.to_owned(),
                })
                .collect(),
            trash: trash_limits.map(|limits| check_trash(report.trash, limits)),
            blocked: blocked_paths(report),
        },
        SyncOutcome::NeedsApproval { reasons, token } => RoundRecord::NeedsApproval {
            at_ms,
            token: token.clone(),
            target_path: approval_target(reasons),
            detail: reasons
                .iter()
                .map(describe_approval_reason)
                .collect::<Vec<_>>()
                .join("; "),
            excludable: is_excludable_hold(reasons),
        },
    })
}

fn check_trash(usage: TrashUsage, limits: &TrashLimits) -> TrashCheck {
    let TrashUsage { entries, bytes } = usage;
    let TrashLimits {
        max_entries,
        max_bytes,
    } = *limits;
    TrashCheck {
        over_limit: entries > max_entries || bytes > max_bytes,
        detail: format!(
            "trash holds {entries} entries, {bytes} bytes; the limit is {max_entries} entries or {max_bytes} bytes"
        ),
    }
}

fn blocked_paths(report: &SyncReport) -> Option<Vec<BlockedPath>> {
    if report
        .skipped
        .iter()
        .any(|skip| matches!(skip.reason, SkipReason::Deferred | SkipReason::Unreadable))
    {
        return None;
    }

    let mut paths = BTreeMap::new();
    for skip in &report.skipped {
        if let Some(blocked) = describe_blocked_skip(&skip.reason) {
            paths.entry(skip.key.to_rel_path()).or_insert(blocked);
        }
    }
    for path in &report.unrepresentable {
        paths.entry(path.clone()).or_insert_with(|| {
            (
                BlockedReason::InvalidName,
                "this name is not valid UTF-8 and cannot be synced; rename it".to_owned(),
            )
        });
    }

    Some(
        paths
            .into_iter()
            .map(|(path, (reason, detail))| BlockedPath {
                path,
                reason,
                detail,
            })
            .collect(),
    )
}

fn describe_blocked_skip(reason: &SkipReason) -> Option<(BlockedReason, String)> {
    match reason {
        SkipReason::InvalidName(problem) => Some((
            BlockedReason::InvalidName,
            format!(
                "this name cannot be used on this device ({}); rename it on the device that created it",
                describe_name_problem(*problem)
            ),
        )),
        SkipReason::CaseCollision => Some((
            BlockedReason::CaseCollision,
            "another entry in this folder differs only in letter case; rename one of them"
                .to_owned(),
        )),
        SkipReason::FileTooLarge { size, limit } => Some((
            BlockedReason::FileTooLarge,
            format!("this file is larger than the sync limit ({size} bytes, limit {limit} bytes)"),
        )),
        SkipReason::Undecidable
        | SkipReason::Unreadable
        | SkipReason::Symlink
        | SkipReason::ChangedBeforeApply
        | SkipReason::Io(..)
        | SkipReason::Cancelled
        | SkipReason::Deferred
        | SkipReason::ConflictCopyExcluded => None,
    }
}

fn describe_name_problem(problem: NameProblem) -> String {
    match problem {
        NameProblem::Empty => "is empty".to_owned(),
        NameProblem::DotOrDotDot => "is . or ..".to_owned(),
        NameProblem::Separator => "contains a path separator".to_owned(),
        NameProblem::Nul => "contains a NUL character".to_owned(),
        NameProblem::ReservedCharacter(character) => format!("contains '{character}'"),
        NameProblem::ControlCharacter => "contains a control character".to_owned(),
        NameProblem::ReservedDeviceName => "is a reserved device name".to_owned(),
        NameProblem::TrailingDotOrSpace => "ends with a dot or space".to_owned(),
    }
}

fn is_excludable_hold(reasons: &[ApprovalReason]) -> bool {
    matches!(
        reasons,
        [ApprovalReason::Hold {
            reason: HoldReason::MassCreate | HoldReason::MassUploadBytes,
            summary_path,
            ..
        }] if ExclusionRule::from_exact_path(summary_path).is_ok()
    )
}

fn approval_target(reasons: &[ApprovalReason]) -> String {
    reasons
        .iter()
        .find_map(|reason| match reason {
            ApprovalReason::Hold { summary_path, .. } => Some(summary_path.clone()),
            ApprovalReason::EmptyLocal { .. } | ApprovalReason::EmptyRemote { .. } => None,
        })
        .unwrap_or_default()
}

/// One approval reason in the words the CLI report and the issue inbox use.
pub fn describe_approval_reason(reason: &ApprovalReason) -> String {
    match reason {
        ApprovalReason::EmptyLocal { base_count } => {
            format!("local folder is empty but {base_count} entries were synced before")
        }
        ApprovalReason::EmptyRemote { base_count } => {
            format!("remote manifest is empty but {base_count} entries were synced before")
        }
        ApprovalReason::Hold {
            reason,
            affected_count,
            affected_bytes,
            summary_path,
        } => {
            let label = match reason {
                HoldReason::MassCreate => "mass create",
                HoldReason::MassUploadBytes => "mass upload",
                HoldReason::MassDelete => "mass delete",
            };
            let place = if summary_path.is_empty() {
                "the vault root"
            } else {
                summary_path.as_str()
            };
            format!("{label}: {affected_count} entries, {affected_bytes} bytes under {place}")
        }
    }
}
