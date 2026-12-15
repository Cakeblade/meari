use std::fmt::{self, Display, Formatter};
use std::io::{self, Write};

use meari_core::names::NameProblem;
use meari_engine::daemon::outcome::describe_approval_reason;
use meari_engine::round::{SkipReason, SkippedEntry};
use meari_engine::sync::{SyncOutcome, SyncReport};

use crate::{EXIT_NEEDS_APPROVAL, EXIT_OK};

pub(super) fn write_sync(out: &mut dyn Write, id: &str, report: &SyncReport) -> io::Result<u8> {
    match &report.outcome {
        SyncOutcome::Completed => {
            writeln!(
                out,
                "synced {id}: {} uploaded, {} downloaded, {} deleted locally, {} moved to remote trash, {} conflicts",
                report.uploaded,
                report.downloaded,
                report.local_deleted,
                report.remote_trashed,
                report.conflicts
            )?;
            write_skipped(out, &report.skipped, &report.unrepresentable)?;
            Ok(EXIT_OK)
        }
        SyncOutcome::NeedsApproval { reasons, token } => {
            writeln!(out, "approval needed for {id}; nothing was changed")?;
            for reason in reasons {
                writeln!(out, "  {}", describe_approval_reason(reason))?;
            }
            write_skipped(out, &report.skipped, &report.unrepresentable)?;
            writeln!(out, "approval token: {token}")?;
            writeln!(out, "to proceed, run: meari sync {id} --accept {token}")?;
            Ok(EXIT_NEEDS_APPROVAL)
        }
    }
}

fn write_skipped(
    out: &mut dyn Write,
    skipped: &[SkippedEntry],
    unrepresentable: &[String],
) -> io::Result<()> {
    for entry in skipped {
        writeln!(
            out,
            "skipped {}: {}",
            entry.key.to_rel_path(),
            SkipMessage(&entry.reason)
        )?;
    }
    for path in unrepresentable {
        writeln!(out, "skipped {path}: name is not valid UTF-8")?;
    }
    Ok(())
}

struct SkipMessage<'a>(&'a SkipReason);

impl Display for SkipMessage<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.0 {
            SkipReason::Undecidable => f.write_str("could not determine a safe sync action"),
            SkipReason::Unreadable => f.write_str("could not read the entry"),
            SkipReason::Symlink => f.write_str("symbolic links and junctions are skipped"),
            SkipReason::ChangedBeforeApply => {
                f.write_str("entry changed before it could be updated")
            }
            SkipReason::InvalidName(problem) => {
                write!(f, "invalid name: {}", name_problem(*problem))
            }
            SkipReason::CaseCollision => {
                f.write_str("name differs from another entry only by case")
            }
            SkipReason::FileTooLarge { size, limit } => {
                write!(f, "file is too large: {size} bytes (limit {limit} bytes)")
            }
            SkipReason::Io(message) => write!(f, "I/O error: {message}"),
            SkipReason::Cancelled => {
                f.write_str("download stopped before it finished; next round retries")
            }
            SkipReason::Deferred => f.write_str("left for a later round while it keeps changing"),
            SkipReason::ConflictCopyExcluded => {
                f.write_str("conflict copy name matches an exclusion rule")
            }
        }
    }
}

pub(super) fn name_problem(problem: NameProblem) -> String {
    match problem {
        NameProblem::Empty => "name is empty".to_owned(),
        NameProblem::DotOrDotDot => "name is . or ..".to_owned(),
        NameProblem::Separator => "name contains a path separator".to_owned(),
        NameProblem::Nul => "name contains a NUL character".to_owned(),
        NameProblem::ReservedCharacter(character) => {
            format!("name contains the reserved character {character:?}")
        }
        NameProblem::ControlCharacter => "name contains a control character".to_owned(),
        NameProblem::ReservedDeviceName => "name is reserved by Windows".to_owned(),
        NameProblem::TrailingDotOrSpace => "name ends with a dot or space".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use meari_core::policy::HoldReason;
    use meari_engine::round::ApprovalReason;

    use super::*;

    #[test]
    fn each_skip_reason_describes_the_problem() {
        for (reason, text) in [
            (
                SkipReason::Undecidable,
                "could not determine a safe sync action",
            ),
            (SkipReason::Unreadable, "could not read the entry"),
            (
                SkipReason::Symlink,
                "symbolic links and junctions are skipped",
            ),
            (
                SkipReason::ChangedBeforeApply,
                "entry changed before it could be updated",
            ),
            (
                SkipReason::InvalidName(NameProblem::ReservedCharacter(':')),
                "invalid name: name contains the reserved character ':'",
            ),
            (
                SkipReason::CaseCollision,
                "name differs from another entry only by case",
            ),
            (
                SkipReason::FileTooLarge {
                    size: u64::MAX,
                    limit: 0,
                },
                "file is too large: 18446744073709551615 bytes (limit 0 bytes)",
            ),
            (
                SkipReason::Io("blob is missing".to_owned()),
                "I/O error: blob is missing",
            ),
            (
                SkipReason::ConflictCopyExcluded,
                "conflict copy name matches an exclusion rule",
            ),
        ] {
            assert_eq!(SkipMessage(&reason).to_string(), text);
        }
    }

    #[test]
    fn approval_reasons_include_counts_and_hold_details() {
        let local = ApprovalReason::EmptyLocal { base_count: 1 };
        let remote = ApprovalReason::EmptyRemote { base_count: 2 };
        assert_eq!(
            describe_approval_reason(&local),
            "local folder is empty but 1 entries were synced before"
        );
        assert_eq!(
            describe_approval_reason(&remote),
            "remote manifest is empty but 2 entries were synced before"
        );
        for (reason, label) in [
            (HoldReason::MassCreate, "mass create"),
            (HoldReason::MassUploadBytes, "mass upload"),
            (HoldReason::MassDelete, "mass delete"),
        ] {
            let hold = ApprovalReason::Hold {
                reason,
                affected_count: 250,
                affected_bytes: 1_048_576,
                summary_path: "docs/old".to_owned(),
            };
            assert_eq!(
                describe_approval_reason(&hold),
                format!("{label}: 250 entries, 1048576 bytes under docs/old")
            );
        }
        let at_root = ApprovalReason::Hold {
            reason: HoldReason::MassDelete,
            affected_count: 211,
            affected_bytes: 1_572,
            summary_path: String::new(),
        };
        assert_eq!(
            describe_approval_reason(&at_root),
            "mass delete: 211 entries, 1572 bytes under the vault root"
        );
    }
}
