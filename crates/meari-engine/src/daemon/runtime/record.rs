use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use meari_core::index::{IndexError, IssueKind, RoundRecord, StateIndex};
use tokio::task::JoinError;

use super::{DaemonContext, now};
use crate::daemon::schedule::VaultScheduler;
use crate::lock::LockGuard;

pub(super) struct RoundWrite {
    vault_id: String,
    record: RoundRecord,
    // The blocking writer keeps the lock even if the vault task is aborted mid-write.
    _lock: Option<LockGuard>,
}

impl RoundWrite {
    pub(super) fn new(vault_id: &str, record: RoundRecord, lock: Option<LockGuard>) -> Self {
        Self {
            vault_id: vault_id.to_owned(),
            record,
            _lock: lock,
        }
    }

    pub(super) async fn write(
        self: &Arc<Self>,
        index: &Arc<dyn StateIndex>,
    ) -> Result<(), IndexError> {
        let write = Arc::clone(self);
        let index = Arc::clone(index);
        tokio::task::spawn_blocking(move || index.record_round(&write.vault_id, &write.record))
            .await
            .map_err(|error| index_task_error(&error))?
    }
}

pub(super) async fn read_mailbox(
    context: &DaemonContext,
    vault_id: &str,
    scheduler: &mut VaultScheduler,
) {
    let inbox = Arc::clone(&context.inbox);
    let id = vault_id.to_owned();
    let held = scheduler.is_held();
    let result = tokio::task::spawn_blocking(move || {
        let approval = inbox.pending_approvals().map(|issues| {
            issues
                .into_iter()
                .filter(|issue| issue.vault_id == id)
                .find_map(|issue| issue.approval_token)
        });
        let open_hold = held.then(|| {
            inbox.list_issues(false).map(|issues| {
                issues
                    .iter()
                    .any(|issue| issue.vault_id == id && issue.kind == IssueKind::MassChangeHold)
            })
        });
        (approval, open_hold)
    })
    .await;

    let (approval, open_hold) = match result {
        Ok(read) => read,
        Err(error) => {
            tracing::warn!(vault_id, %error, "could not read mailbox");
            return;
        }
    };
    let now = now();
    match approval {
        Ok(Some(token)) => scheduler.approval_requested(now, token),
        Ok(None) => {}
        Err(error) => tracing::warn!(vault_id, %error, "could not read approval requests"),
    }
    match open_hold {
        Some(Ok(false)) => scheduler.hold_released(now),
        None | Some(Ok(true)) => {}
        Some(Err(error)) => tracing::warn!(vault_id, %error, "could not read open hold issues"),
    }
}

pub(super) fn wall_time_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        Err(error) => i64::try_from(error.duration().as_millis()).map_or(i64::MIN, |ms| -ms),
    }
}

pub(super) fn index_task_error(error: &JoinError) -> IndexError {
    IndexError::Backend(format!("index task did not finish: {error}"))
}
