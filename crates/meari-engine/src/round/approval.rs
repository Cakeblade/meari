use meari_core::policy::{HoldReason, SyncPlan};

/// Why a sync round paused and requires explicit user approval before applying changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalReason {
    /// A mass-change safety threshold was exceeded under `summary_path`.
    Hold {
        /// Which safety threshold was triggered.
        reason: HoldReason,
        /// Number of entries affected by the held operations.
        affected_count: usize,
        /// Total bytes affected by the held operations.
        affected_bytes: u64,
        /// Common relative path prefix summarizing the held operations.
        summary_path: String,
    },
    /// The local vault folder is empty while the base index holds synced entries.
    EmptyLocal {
        /// Number of entries previously recorded in the base index.
        base_count: usize,
    },
    /// The remote manifest is empty while the base index holds synced entries.
    EmptyRemote {
        /// Number of entries previously recorded in the base index.
        base_count: usize,
    },
}

/// Reports each side that is unexpectedly empty given an existing Base.
pub fn empty_side_reasons(
    base_count: usize,
    local_count: usize,
    remote_count: usize,
) -> Vec<ApprovalReason> {
    let mut reasons = Vec::new();
    if base_count > 0 {
        if local_count == 0 {
            reasons.push(ApprovalReason::EmptyLocal { base_count });
        }
        if remote_count == 0 {
            reasons.push(ApprovalReason::EmptyRemote { base_count });
        }
    }
    reasons
}

/// Computes a token bound to the approval reason tags and the plan's side effects.
pub fn approval_token(reasons: &[ApprovalReason], plan: &SyncPlan) -> String {
    let mut tags: Vec<_> = reasons.iter().map(reason_tag).collect();
    tags.sort_unstable();
    let lines = operation_lines(plan);

    let mut hasher = blake3::Hasher::new();
    for line in tags.into_iter().chain(lines.iter().map(String::as_str)) {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    hasher
        .finalize()
        .to_hex()
        .as_str()
        .chars()
        .take(12)
        .collect()
}

fn reason_tag(reason: &ApprovalReason) -> &'static str {
    match reason {
        ApprovalReason::Hold { reason, .. } => match reason {
            HoldReason::MassCreate => "hold-mass-create",
            HoldReason::MassUploadBytes => "hold-mass-upload-bytes",
            HoldReason::MassDelete => "hold-mass-delete",
        },
        ApprovalReason::EmptyLocal { .. } => "empty-local",
        ApprovalReason::EmptyRemote { .. } => "empty-remote",
    }
}

fn operation_lines(plan: &SyncPlan) -> Vec<String> {
    let mut lines = Vec::new();
    for op in &plan.uploads {
        lines.push(operation_line(
            "upload",
            &op.entry.parent_dir,
            &op.entry.name,
        ));
    }
    for op in &plan.downloads {
        lines.push(operation_line(
            "download",
            &op.entry.parent_dir,
            &op.entry.name,
        ));
    }
    for key in &plan.local_deletes {
        lines.push(operation_line("local-delete", &key.parent_dir, &key.name));
    }
    for op in &plan.remote_trash_moves {
        lines.push(operation_line(
            "remote-trash",
            &op.entry.parent_dir,
            &op.entry.name,
        ));
    }
    for op in &plan.conflicts {
        let original = &op.remote_entry;
        lines.push(operation_line(
            "conflict",
            &original.parent_dir,
            &original.name,
        ));
    }
    lines.sort_unstable();
    lines
}

fn operation_line(operation: &str, parent: &str, name: &str) -> String {
    // Portable filenames may contain newlines, which must stay inside their own record.
    let parent = escape_token_component(parent);
    let name = escape_token_component(name);
    format!("{operation} {parent}\0{name}")
}

fn escape_token_component(component: &str) -> String {
    component
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\0', "\\0")
}
