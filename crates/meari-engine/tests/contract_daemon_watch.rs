//! Contract tests for daemon file watching (docs/modules/daemon/interface.md §6 "런타임 API",
//! "감시"; docs/plans/M3.md M3-d d-01). `event_changes` is checked with hand-made events; the
//! `notify` source gets smoke tests on real temporary folders.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use meari_core::builtin::DefaultPathFilter;
use meari_core::daemon::{FilterContext, FilterDecision, PathFilter};
use meari_core::model::EntryKey;
use meari_engine::daemon::watch::{EventSource, NotifySource, event_changes};
use notify::event::{
    AccessKind, AccessMode, CreateKind, DataChange, Flag, ModifyKind, RemoveKind, RenameMode,
};
use notify::{Event, EventKind};
use tokio::sync::mpsc::{self, UnboundedReceiver};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const VAULT: &str = "papers";

fn key(parent: &str, name: &str) -> EntryKey {
    EntryKey::new(parent, name)
}

/// The expected changes: one known key per `(parent_dir, name)`.
fn kept(keys: &[(&str, &str)]) -> Vec<Option<EntryKey>> {
    keys.iter()
        .map(|(parent, name)| Some(key(parent, name)))
        .collect()
}

/// `root` joined with a `/`-separated relative path.
fn at(root: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

fn event(kind: EventKind, root: &Path, rels: &[&str]) -> Event {
    rels.iter()
        .fold(Event::new(kind), |event, rel| event.add_path(at(root, rel)))
}

fn changes_with(filter: &dyn PathFilter, root: &Path, event: Event) -> Vec<Option<EntryKey>> {
    event_changes(VAULT, root, filter, &Ok(event))
}

fn changes(root: &Path, event: Event) -> Vec<Option<EntryKey>> {
    changes_with(&DefaultPathFilter, root, event)
}

fn make_file(root: &Path, rel: &str) -> TestResult {
    let path = at(root, rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, b"x")?;
    Ok(())
}

/// Lets every path through.
struct AllowAll;

impl PathFilter for AllowAll {
    fn evaluate(&self, _ctx: &FilterContext<'_>) -> FilterDecision {
        FilterDecision::Allow
    }
}

/// Lets every path through and remembers what it was asked.
#[derive(Default)]
struct Recorder(Mutex<Vec<String>>);

impl Recorder {
    /// The calls since the last `take`, sorted.
    fn take(&self) -> Vec<String> {
        let mut calls = self
            .0
            .lock()
            .map(|mut calls| std::mem::take(&mut *calls))
            .unwrap_or_default();
        calls.sort();
        calls
    }
}

impl PathFilter for Recorder {
    fn evaluate(&self, ctx: &FilterContext<'_>) -> FilterDecision {
        if let Ok(mut calls) = self.0.lock() {
            calls.push(format!(
                "{} {:?} {:?} dir={} markers={}",
                ctx.vault_id,
                ctx.parent_dir,
                ctx.name,
                ctx.is_dir,
                ctx.marker_files.len()
            ));
        }
        FilterDecision::Allow
    }
}

// ---------------------------------------------------------------------------------------------
// event_changes

#[test]
fn changes_become_vault_keys() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    make_file(root, "notes/a.txt")?;
    let kinds = [
        EventKind::Create(CreateKind::File),
        EventKind::Modify(ModifyKind::Data(DataChange::Content)),
        EventKind::Modify(ModifyKind::Any),
        EventKind::Remove(RemoveKind::File),
        EventKind::Access(AccessKind::Close(AccessMode::Write)),
        EventKind::Any,
        EventKind::Other,
    ];
    for kind in kinds {
        assert_eq!(
            changes(root, event(kind, root, &["notes/a.txt"])),
            kept(&[("notes", "a.txt")]),
            "{kind:?}"
        );
    }

    let rename = EventKind::Modify(ModifyKind::Name(RenameMode::Both));
    assert_eq!(
        changes(root, event(rename, root, &["a.txt", "notes/b.txt"])),
        kept(&[("", "a.txt"), ("notes", "b.txt")]),
        "both sides of a rename, in order"
    );
    let removed = EventKind::Remove(RemoveKind::Any);
    assert_eq!(
        changes(root, event(removed, root, &["gone/x.md"])),
        kept(&[("gone", "x.md")]),
        "a path that no longer exists is still a change"
    );
    Ok(())
}

#[test]
fn reading_a_file_is_not_a_change() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    make_file(root, "a.txt")?;
    let reads = [
        AccessKind::Any,
        AccessKind::Read,
        AccessKind::Open(AccessMode::Read),
        AccessKind::Open(AccessMode::Write),
        AccessKind::Open(AccessMode::Execute),
        AccessKind::Close(AccessMode::Read),
        AccessKind::Close(AccessMode::Any),
        AccessKind::Other,
    ];
    for access in reads {
        assert_eq!(
            changes(root, event(EventKind::Access(access), root, &["a.txt"])),
            kept(&[]),
            "{access:?}"
        );
    }
    assert_eq!(
        changes(root, Event::new(EventKind::Access(AccessKind::Read))),
        kept(&[]),
        "an access event without paths is still only a read"
    );
    Ok(())
}

#[test]
fn filtered_names_and_folders_are_dropped() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    make_file(root, "node_modules/pkg/index.js")?;
    make_file(root, ".git/HEAD")?;
    let create = EventKind::Create(CreateKind::Any);
    for rel in [
        "node_modules/pkg/index.js",
        "node_modules",
        ".git/HEAD",
        "docs/__pycache__/m.pyc",
        "~$report.docx",
        "notes/a.swp",
        "download.crdownload",
        "Thumbs.db",
        "docs/desktop.ini",
        ".DS_Store",
        ".meari-1a2b3c.tmp",
        "docs/.meari-x.tmp",
    ] {
        assert_eq!(
            changes(root, event(create, root, &[rel])),
            kept(&[]),
            "{rel}"
        );
    }
    assert_eq!(
        changes(root, event(create, root, &["a.txt", "node_modules/x.js"])),
        kept(&[("", "a.txt")]),
        "each path of an event is judged on its own"
    );
    let removed = EventKind::Remove(RemoveKind::Any);
    assert_eq!(
        changes(root, event(removed, root, &["__pycache__"])),
        kept(&[("", "__pycache__")]),
        "a missing last component is judged as a file"
    );
    Ok(())
}

#[test]
fn temporary_files_of_a_round_are_dropped_whatever_the_filter() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let create = EventKind::Create(CreateKind::File);
    for rel in [".meari-1a2b3c.tmp", "docs/.meari-x.tmp"] {
        assert_eq!(
            changes_with(&AllowAll, root, event(create, root, &[rel])),
            kept(&[]),
            "{rel}"
        );
    }
    for (rel, expected) in [
        ("x.tmp", ("", "x.tmp")),
        (".meari-notes.txt", ("", ".meari-notes.txt")),
        ("node_modules/a.js", ("node_modules", "a.js")),
    ] {
        assert_eq!(
            changes_with(&AllowAll, root, event(create, root, &[rel])),
            kept(&[expected]),
            "{rel}"
        );
    }
    Ok(())
}

#[test]
fn unknown_and_outside_changes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("vault");
    std::fs::create_dir(&root)?;
    let root = root.as_path();
    let error = notify::Error::generic("queue overflow");
    assert_eq!(
        event_changes(VAULT, root, &DefaultPathFilter, &Err(error)),
        vec![None],
        "a watch error"
    );
    let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
    assert_eq!(changes(root, rescan), vec![None], "dropped events");
    for kind in [
        EventKind::Any,
        EventKind::Other,
        EventKind::Modify(ModifyKind::Any),
    ] {
        assert_eq!(
            changes(root, Event::new(kind)),
            vec![None],
            "{kind:?} without paths"
        );
    }
    let root_removed =
        Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(root.to_path_buf());
    assert_eq!(
        changes(root, root_removed),
        vec![None],
        "the vault root itself"
    );

    let outside = dir.path().join("elsewhere.txt");
    let moved_out = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
        .add_path(root.join("a.txt"))
        .add_path(outside.clone());
    assert_eq!(
        changes(root, moved_out),
        kept(&[("", "a.txt")]),
        "the side outside the vault is dropped"
    );
    let only_outside = Event::new(EventKind::Create(CreateKind::File)).add_path(outside);
    assert_eq!(changes(root, only_outside), kept(&[]));
    Ok(())
}

#[test]
fn the_filter_sees_folders_files_and_the_vault() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    make_file(root, "docs/a.txt")?;
    std::fs::create_dir(at(root, "docs/sub"))?;
    let recorder = Recorder::default();
    let create = EventKind::Create(CreateKind::Any);
    let docs = r#"papers "" "docs" dir=true markers=0"#.to_owned();

    let kept_sub = changes_with(&recorder, root, event(create, root, &["docs/sub"]));
    assert_eq!(kept_sub, kept(&[("docs", "sub")]));
    assert_eq!(
        recorder.take(),
        vec![
            docs.clone(),
            r#"papers "docs" "sub" dir=true markers=0"#.to_owned()
        ]
    );
    changes_with(&recorder, root, event(create, root, &["docs/a.txt"]));
    assert_eq!(
        recorder.take(),
        vec![
            docs.clone(),
            r#"papers "docs" "a.txt" dir=false markers=0"#.to_owned()
        ]
    );
    changes_with(&recorder, root, event(create, root, &["docs/gone"]));
    assert_eq!(
        recorder.take(),
        vec![
            docs,
            r#"papers "docs" "gone" dir=false markers=0"#.to_owned()
        ],
        "a missing path is judged as a file"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn names_that_are_not_utf8_are_dropped() -> TestResult {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let bad = OsStr::from_bytes(b"bad\xff");
    let create = EventKind::Create(CreateKind::Any);
    for path in [root.join(bad), root.join(bad).join("a.txt")] {
        let raw = Event::new(create).add_path(path.clone());
        assert_eq!(changes(root, raw), kept(&[]), "{}", path.display());
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// NotifySource smoke tests (real file system events)

const EVENT_WAIT: Duration = Duration::from_secs(10);

fn source() -> Arc<dyn EventSource> {
    Arc::new(NotifySource::new(Arc::new(DefaultPathFilter)))
}

/// Receives changes until `wanted` arrives; returns what came before it.
async fn until(
    changes: &mut UnboundedReceiver<Option<EntryKey>>,
    wanted: &EntryKey,
) -> TestResult<Vec<Option<EntryKey>>> {
    let mut before = Vec::new();
    loop {
        let change = tokio::time::timeout(EVENT_WAIT, changes.recv())
            .await
            .map_err(|_| format!("no {wanted:?} within {EVENT_WAIT:?}; got {before:?}"))?
            .ok_or("the watch channel closed")?;
        if change.as_ref() == Some(wanted) {
            return Ok(before);
        }
        before.push(change);
    }
}

fn touches(change: Option<&EntryKey>, rel: &str) -> bool {
    change.is_some_and(|key| {
        let path = key.to_rel_path();
        path == rel || path.starts_with(&format!("{rel}/"))
    })
}

#[tokio::test]
async fn notify_reports_changes_and_drops_filtered_ones() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    // A folder created after the watch may miss events for files written into it at once (Linux
    // watches each new folder only after its own create event); the folder's event is enough to
    // start a full round. Folders that exist when the watch starts are watched from the start.
    std::fs::create_dir(root.join("notes"))?;
    let (sender, mut changes) = mpsc::unbounded_channel();
    let _watching = source().watch(VAULT, root, sender)?;

    make_file(root, "notes/a.txt")?;
    until(&mut changes, &key("notes", "a.txt")).await?;

    make_file(root, "node_modules/pkg/index.js")?;
    make_file(root, "b.swp")?;
    make_file(root, "b.txt")?;
    let before = until(&mut changes, &key("", "b.txt")).await?;
    assert!(
        !before.iter().any(|change| {
            touches(change.as_ref(), "node_modules") || touches(change.as_ref(), "b.swp")
        }),
        "{before:?}"
    );
    Ok(())
}

#[tokio::test]
async fn dropping_the_watch_closes_the_channel() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (sender, mut changes) = mpsc::unbounded_channel();
    let watching = source().watch(VAULT, dir.path(), sender)?;
    make_file(dir.path(), "a.txt")?;
    until(&mut changes, &key("", "a.txt")).await?;

    drop(watching);
    // The sender lives only inside the watch, so the channel closes once the watch has stopped.
    let drained = tokio::time::timeout(EVENT_WAIT, async {
        while changes.recv().await.is_some() {}
    })
    .await;
    assert!(
        drained.is_ok(),
        "the channel stayed open after the watch was dropped"
    );
    Ok(())
}

#[test]
fn watching_a_missing_folder_fails() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (sender, _changes) = mpsc::unbounded_channel();
    let missing = dir.path().join("missing");
    assert!(source().watch(VAULT, &missing, sender).is_err());
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn reading_a_file_reports_nothing() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    make_file(root, "a.txt")?;
    let (sender, mut changes) = mpsc::unbounded_channel();
    let _watching = source().watch(VAULT, root, sender)?;

    let bytes = std::fs::read(root.join("a.txt"))?;
    assert_eq!(bytes, b"x");
    make_file(root, "marker.txt")?;
    let before = until(&mut changes, &key("", "marker.txt")).await?;
    assert!(
        !before
            .iter()
            .any(|change| touches(change.as_ref(), "a.txt")),
        "{before:?}"
    );
    Ok(())
}
