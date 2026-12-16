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
    "이 기기의 버전을 충돌 사본으로 보관했습니다. 원본 경로에는 다른 기기의 버전이 반영되었습니다.";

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
            "휴지통에 {entries}개 항목({bytes}바이트)이 있습니다. 한도는 {max_entries}개 또는 {max_bytes}바이트입니다."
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
                "이 이름은 올바른 UTF-8이 아니어서 동기화할 수 없습니다. 이름을 변경하세요."
                    .to_owned(),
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
                "이 기기에서 사용할 수 없는 이름입니다({}). 만든 기기에서 이름을 변경하세요.",
                describe_name_problem(*problem)
            ),
        )),
        SkipReason::CaseCollision => Some((
            BlockedReason::CaseCollision,
            "같은 폴더에 대소문자만 다른 항목이 있습니다. 둘 중 하나의 이름을 변경하세요."
                .to_owned(),
        )),
        SkipReason::FileTooLarge { size, limit } => Some((
            BlockedReason::FileTooLarge,
            format!("동기화 용량 한도를 초과한 파일입니다({size}바이트, 한도 {limit}바이트)."),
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
        NameProblem::Empty => "비어 있음".to_owned(),
        NameProblem::DotOrDotDot => "'.' 또는 '..'".to_owned(),
        NameProblem::Separator => "경로 구분자 포함".to_owned(),
        NameProblem::Nul => "NUL 문자 포함".to_owned(),
        NameProblem::ReservedCharacter(character) => {
            format!("허용되지 않는 문자 '{character}' 포함")
        }
        NameProblem::ControlCharacter => "제어 문자 포함".to_owned(),
        NameProblem::ReservedDeviceName => "예약된 장치 이름".to_owned(),
        NameProblem::TrailingDotOrSpace => "마침표 또는 공백으로 끝남".to_owned(),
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
            format!("로컬 폴더가 비어 있지만 이전에 동기화된 항목이 {base_count}개 있습니다")
        }
        ApprovalReason::EmptyRemote { base_count } => {
            format!("원격 장부가 비어 있지만 이전에 동기화된 항목이 {base_count}개 있습니다")
        }
        ApprovalReason::Hold {
            reason,
            affected_count,
            affected_bytes,
            summary_path,
        } => {
            let label = match reason {
                HoldReason::MassCreate => "대량 생성",
                HoldReason::MassUploadBytes => "대량 업로드",
                HoldReason::MassDelete => "대량 삭제",
            };
            let place = if summary_path.is_empty() {
                "볼트 루트"
            } else {
                summary_path.as_str()
            };
            format!("{label}: {place} 아래 {affected_count}개 항목, {affected_bytes}바이트")
        }
    }
}
