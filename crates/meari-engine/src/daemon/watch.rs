//! File watching for the daemon (`docs/modules/daemon/interface.md` §6 "런타임 API", "감시").
//! A watcher only says "this path may have changed"; every round still scans the whole vault.

use std::fmt;
use std::path::{Component, Path};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use meari_core::daemon::{FilterContext, FilterDecision, PathFilter};
use meari_core::model::EntryKey;
use notify::event::{AccessKind, AccessMode};
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use thiserror::Error;
use tokio::sync::mpsc::UnboundedSender;

/// Where a watcher delivers kept changes; `None` is a change whose path is unknown (overflow,
/// watch errors, the vault root itself).
pub type ChangeSender = UnboundedSender<Option<EntryKey>>;

/// Starts file watching on vault roots. The real implementation is [`NotifySource`]; tests
/// implement it with channels they feed by hand.
pub trait EventSource: Send + Sync {
    /// Watches `root` recursively and sends each kept change to `changes`. Watching stops when
    /// the returned value is dropped.
    fn watch(
        &self,
        vault_id: &str,
        root: &Path,
        changes: ChangeSender,
    ) -> Result<Watching, WatchError>;
}

/// Keeps a watch alive; dropping it stops the watch.
pub struct Watching {
    _guard: Box<dyn Send>,
}

impl Watching {
    /// Wraps whatever keeps the watch running (a watcher, a channel, a thread handle).
    pub fn new(guard: impl Send + 'static) -> Self {
        Self {
            _guard: Box::new(guard),
        }
    }
}

impl fmt::Debug for Watching {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Watching").finish_non_exhaustive()
    }
}

/// Why a watch could not be set up (recorded as the vault's `watch_error`).
#[derive(Debug, Error)]
#[error("{0}")]
pub struct WatchError(pub String);

/// [`EventSource`] backed by `notify` (inotify on Linux, `ReadDirectoryChangesW` on Windows).
pub struct NotifySource {
    filter: Arc<dyn PathFilter>,
}

impl NotifySource {
    /// A source that drops the paths `filter` excludes (interface §6 "감시").
    pub fn new(filter: Arc<dyn PathFilter>) -> Self {
        Self { filter }
    }
}

impl fmt::Debug for NotifySource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NotifySource")
            .finish_non_exhaustive()
    }
}

impl EventSource for NotifySource {
    fn watch(
        &self,
        vault_id: &str,
        root: &Path,
        changes: ChangeSender,
    ) -> Result<Watching, WatchError> {
        let watch_root = std::path::absolute(root).map_err(|error| {
            WatchError(format!(
                "could not resolve watch root {}: {error}",
                root.display()
            ))
        })?;
        let setup_error =
            |error| WatchError(format!("could not watch {}: {error}", root.display()));
        let (raw_events, events) = mpsc::channel();
        // Keeping the notify callback short reduces the risk of overflowing its Windows buffer.
        let mut watcher =
            RecommendedWatcher::new(raw_events, Config::default().with_follow_symlinks(false))
                .map_err(setup_error)?;
        watcher
            .watch(&watch_root, RecursiveMode::Recursive)
            .map_err(setup_error)?;

        let vault_id = vault_id.to_owned();
        let filter = Arc::clone(&self.filter);
        let worker = thread::Builder::new()
            .name("meari-watch".to_owned())
            .spawn(move || {
                forward_changes(&vault_id, &watch_root, filter.as_ref(), &events, &changes);
            })
            .map_err(|error| {
                WatchError(format!(
                    "could not start watch thread for {}: {error}",
                    root.display()
                ))
            })?;
        drop(worker);
        Ok(Watching::new(watcher))
    }
}

fn forward_changes(
    vault_id: &str,
    root: &Path,
    filter: &dyn PathFilter,
    events: &mpsc::Receiver<notify::Result<Event>>,
    changes: &ChangeSender,
) {
    while !changes.is_closed() {
        // Wake periodically to notice a closed change receiver even if the vault is idle.
        let event = match events.recv_timeout(Duration::from_secs(1)) {
            Ok(event) => event,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if let Err(error) = &event {
            tracing::warn!(vault_id, %error, "file watch reported an error");
        }
        for change in event_changes(vault_id, root, filter, &event) {
            if changes.send(change).is_err() {
                return;
            }
        }
    }
}

/// What one raw `notify` result means for the vault at `root`: one entry per kept path, in
/// path order; `None` for a change whose path is unknown (interface §6 "감시").
pub fn event_changes(
    vault_id: &str,
    root: &Path,
    filter: &dyn PathFilter,
    event: &notify::Result<notify::Event>,
) -> Vec<Option<EntryKey>> {
    let Ok(event) = event else {
        return vec![None];
    };
    if event.need_rescan() {
        return vec![None];
    }

    match event.kind {
        EventKind::Access(
            AccessKind::Any
            | AccessKind::Read
            | AccessKind::Open(..)
            | AccessKind::Close(
                AccessMode::Any | AccessMode::Execute | AccessMode::Read | AccessMode::Other,
            )
            | AccessKind::Other,
        ) => Vec::new(),
        EventKind::Access(AccessKind::Close(AccessMode::Write))
        | EventKind::Any
        | EventKind::Create(..)
        | EventKind::Modify(..)
        | EventKind::Remove(..)
        | EventKind::Other => path_changes(vault_id, root, filter, event),
    }
}

fn path_changes(
    vault_id: &str,
    root: &Path,
    filter: &dyn PathFilter,
    event: &Event,
) -> Vec<Option<EntryKey>> {
    if event.paths.is_empty() {
        return vec![None];
    }

    event
        .paths
        .iter()
        .filter_map(|path| {
            if path == root {
                Some(None)
            } else {
                path_change(vault_id, root, filter, path).map(Some)
            }
        })
        .collect()
}

fn path_change(
    vault_id: &str,
    root: &Path,
    filter: &dyn PathFilter,
    path: &Path,
) -> Option<EntryKey> {
    let relative = path.strip_prefix(root).ok()?;
    let components: Vec<&str> = relative
        .components()
        .map(|component| match component {
            Component::Normal(name) => name.to_str(),
            Component::Prefix(..)
            | Component::RootDir
            | Component::CurDir
            | Component::ParentDir => None,
        })
        .collect::<Option<_>>()?;
    let (&name, ancestors) = components.split_last()?;
    if name.starts_with(".meari-") && name.rsplit_once('.').is_some_and(|(_, ext)| ext == "tmp") {
        return None;
    }

    let mut parent_dir = String::new();
    for (index, &component) in components.iter().enumerate() {
        let is_ancestor = index < ancestors.len();
        let is_dir =
            is_ancestor || std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir());
        if filter.evaluate(&FilterContext {
            vault_id,
            parent_dir: &parent_dir,
            name: component,
            is_dir,
            marker_files: &[],
        }) != FilterDecision::Allow
        {
            return None;
        }
        if is_ancestor {
            if !parent_dir.is_empty() {
                parent_dir.push('/');
            }
            parent_dir.push_str(component);
        }
    }
    Some(EntryKey::new(parent_dir, name))
}
