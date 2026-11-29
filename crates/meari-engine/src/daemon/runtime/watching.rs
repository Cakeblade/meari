use std::future::pending;
use std::path::Path;
use std::sync::Arc;

use meari_core::index::VaultRecord;
use meari_core::model::EntryKey;
use tokio::sync::mpsc::{self, UnboundedReceiver};

use super::record::index_task_error;
use super::{DaemonContext, now};
use crate::daemon::schedule::VaultScheduler;
use crate::daemon::watch::{WatchError, Watching};

#[derive(Default)]
pub(super) struct VaultWatch {
    active: Option<ActiveWatch>,
    restart: bool,
}

struct ActiveWatch {
    changes: UnboundedReceiver<Option<EntryKey>>,
    _watching: Watching,
}

impl VaultWatch {
    pub(super) fn needs_restart(&self) -> bool {
        self.restart
            || self
                .active
                .as_ref()
                .is_none_or(|watch| watch.changes.is_closed())
    }

    pub(super) fn mark_for_restart(&mut self) {
        self.restart = true;
    }

    pub(super) async fn restart(
        &mut self,
        context: &DaemonContext,
        vault: &VaultRecord,
        scheduler: &mut VaultScheduler,
    ) {
        self.active = None;
        self.restart = false;
        let (sender, changes) = mpsc::unbounded_channel();
        let events = Arc::clone(&context.events);
        let id = vault.vault_id.clone();
        let root = vault.local_path.clone();
        let result =
            tokio::task::spawn_blocking(move || events.watch(&id, Path::new(&root), sender))
                .await
                .map_err(|error| WatchError(format!("watch task did not finish: {error}")))
                .and_then(std::convert::identity);
        let error = match result {
            Ok(watching) => {
                self.active = Some(ActiveWatch {
                    changes,
                    _watching: watching,
                });
                None
            }
            Err(error) => Some(error.to_string()),
        };
        scheduler.set_watching(now(), self.active.is_some());
        record_watch_error(context, &vault.vault_id, error).await;
    }

    pub(super) async fn changed(&mut self, scheduler: &mut VaultScheduler) {
        let Some(watch) = &mut self.active else {
            return pending().await;
        };
        match watch.changes.recv().await {
            Some(Some(key)) => scheduler.local_change(now(), Some(key)),
            Some(None) => {
                scheduler.local_change(now(), None);
                self.mark_for_restart();
            }
            None => {
                self.active = None;
                scheduler.set_watching(now(), false);
            }
        }
    }
}

async fn record_watch_error(context: &DaemonContext, vault_id: &str, error: Option<String>) {
    let index = Arc::clone(&context.engine.index);
    let id = vault_id.to_owned();
    let result = tokio::task::spawn_blocking(move || index.set_watch_error(&id, error.as_deref()))
        .await
        .map_err(|error| index_task_error(&error))
        .and_then(std::convert::identity);
    if let Err(error) = result {
        tracing::warn!(vault_id, %error, "could not write watch status");
    }
}
