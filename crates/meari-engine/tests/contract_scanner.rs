//! Contract tests for the local vault scanner
//! (docs/modules/daemon/interface.md §5 steps 2–3, docs/plans/M2.md M2-c, K5, K10).

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use meari_core::builtin::DefaultPathFilter;
use meari_core::daemon::{ContentHasher, HashOutput, IgnoreReason};
use meari_core::model::{EntryKey, EntryRecord, NodeSnapshot, SyncStatus, TaggedHash, hash_algo};
use meari_engine::hasher::Blake3Hasher;
use meari_engine::local::scan::{
    ExcludeReason, ExcludedEntry, ScanError, ScanInput, ScanResult, scan_vault,
};
use tokio::io::AsyncRead;

const VAULT: &str = "papers";

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Counts how many files were actually read and hashed.
#[derive(Default)]
struct CountingHasher {
    inner: Blake3Hasher,
    calls: AtomicUsize,
}

impl CountingHasher {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ContentHasher for CountingHasher {
    fn algo_id(&self) -> u8 {
        self.inner.algo_id()
    }

    async fn hash_stream(
        &self,
        reader: &mut (dyn AsyncRead + Unpin + Send),
    ) -> std::io::Result<HashOutput> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.hash_stream(reader).await
    }
}

/// Appends to `path` before hashing, like an editor saving while the scan reads the file.
struct MutatingHasher {
    inner: Blake3Hasher,
    path: std::path::PathBuf,
}

#[async_trait]
impl ContentHasher for MutatingHasher {
    fn algo_id(&self) -> u8 {
        self.inner.algo_id()
    }

    async fn hash_stream(
        &self,
        reader: &mut (dyn AsyncRead + Unpin + Send),
    ) -> std::io::Result<HashOutput> {
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&self.path)?
            .write_all(b" and more")?;
        self.inner.hash_stream(reader).await
    }
}

/// Reports one byte more than it read, like a listed size that went stale before reading.
#[derive(Default)]
struct MiscountingHasher {
    inner: Blake3Hasher,
}

#[async_trait]
impl ContentHasher for MiscountingHasher {
    fn algo_id(&self) -> u8 {
        self.inner.algo_id()
    }

    async fn hash_stream(
        &self,
        reader: &mut (dyn AsyncRead + Unpin + Send),
    ) -> std::io::Result<HashOutput> {
        let mut output = self.inner.hash_stream(reader).await?;
        output.total_bytes += 1;
        Ok(output)
    }
}

fn write(root: &Path, rel: &str, bytes: &[u8]) -> TestResult {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)?;
    Ok(())
}

fn blake(bytes: &[u8]) -> TaggedHash {
    TaggedHash::new(hash_algo::BLAKE3, blake3::hash(bytes).as_bytes().to_vec())
}

/// Modification time as the scanner reports it: nanoseconds since the Unix epoch.
fn mtime_ns(path: &Path) -> TestResult<i64> {
    let modified = std::fs::metadata(path)?.modified()?;
    Ok(i64::try_from(
        modified.duration_since(UNIX_EPOCH)?.as_nanos(),
    )?)
}

fn file(root: &Path, parent: &str, name: &str, bytes: &[u8]) -> TestResult<NodeSnapshot> {
    let rel = if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    };
    Ok(NodeSnapshot {
        parent_dir: parent.to_owned(),
        name: name.to_owned(),
        is_dir: false,
        content_hash: Some(blake(bytes)),
        size: u64::try_from(bytes.len())?,
        mtime_ns: mtime_ns(&root.join(rel))?,
    })
}

/// Directories carry no hash, size, or time: only their existence is synchronized.
fn dir(parent: &str, name: &str) -> NodeSnapshot {
    NodeSnapshot {
        parent_dir: parent.to_owned(),
        name: name.to_owned(),
        is_dir: true,
        content_hash: None,
        size: 0,
        mtime_ns: 0,
    }
}

fn excluded(parent: &str, name: &str, reason: ExcludeReason) -> ExcludedEntry {
    ExcludedEntry {
        key: EntryKey::new(parent, name),
        reason,
    }
}

fn record(snapshot: &NodeSnapshot, local_hash: Option<TaggedHash>) -> EntryRecord {
    EntryRecord {
        parent_dir: snapshot.parent_dir.clone(),
        name: snapshot.name.clone(),
        is_dir: snapshot.is_dir,
        base_hash: local_hash.clone(),
        local_hash,
        size: snapshot.size,
        mtime_ns: snapshot.mtime_ns,
        status: SyncStatus::Synced,
    }
}

async fn scan(
    root: &Path,
    previous: &[EntryRecord],
    hasher: &dyn ContentHasher,
) -> Result<ScanResult, ScanError> {
    scan_vault(ScanInput {
        vault_id: VAULT,
        root,
        previous,
        filter: &DefaultPathFilter,
        hasher,
    })
    .await
}

#[tokio::test]
async fn tree_is_listed_in_key_order_with_hashes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(root, "notes.txt", b"hello").expect("write");
    write(root, "A.txt", b"upper").expect("write");
    write(root, "docs/plan.md", b"v1").expect("write");
    write(root, "docs/sub/deep.txt", b"deep").expect("write");
    write(root, "docs/empty.txt", b"").expect("write");
    std::fs::create_dir(root.join("empty")).expect("mkdir");

    let hasher = CountingHasher::default();
    let result = scan(root, &[], &hasher).await.expect("scan");

    // Binary (parent_dir, name) order: uppercase first, a folder before its children's parent.
    assert_eq!(
        result.entries,
        vec![
            file(root, "", "A.txt", b"upper").expect("A.txt"),
            dir("", "docs"),
            dir("", "empty"),
            file(root, "", "notes.txt", b"hello").expect("notes"),
            file(root, "docs", "empty.txt", b"").expect("empty file"),
            file(root, "docs", "plan.md", b"v1").expect("plan"),
            dir("docs", "sub"),
            file(root, "docs/sub", "deep.txt", b"deep").expect("deep"),
        ]
    );
    assert_eq!(result.excluded, Vec::<ExcludedEntry>::new());
    assert_eq!(result.unrepresentable, Vec::<String>::new());
    assert_eq!(hasher.calls(), 5, "every file is hashed once");
}

#[tokio::test]
async fn filtered_items_are_excluded_without_descending() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(root, "keep.txt", b"keep").expect("write");
    write(root, "node_modules/pkg/index.js", b"js").expect("write");
    write(root, "venv/pyvenv.cfg", b"home = /usr").expect("write");
    write(root, "venv/lib/site.py", b"py").expect("write");
    write(root, "docs/.meari-download.tmp", b"partial").expect("write");
    write(root, "~$report.docx", b"lock").expect("write");
    write(root, "Thumbs.db", b"cache").expect("write");

    let hasher = CountingHasher::default();
    let result = scan(root, &[], &hasher).await.expect("scan");

    assert_eq!(
        result.entries,
        vec![
            dir("", "docs"),
            file(root, "", "keep.txt", b"keep").expect("keep"),
        ]
    );
    // Only the filtered item itself is reported; nothing below an excluded folder is listed.
    assert_eq!(
        result.excluded,
        vec![
            excluded(
                "",
                "Thumbs.db",
                ExcludeReason::Filtered(IgnoreReason::OsMetadata)
            ),
            excluded(
                "",
                "node_modules",
                ExcludeReason::Filtered(IgnoreReason::DevArtifactMarker)
            ),
            excluded(
                "",
                "venv",
                ExcludeReason::Filtered(IgnoreReason::DevArtifactMarker)
            ),
            excluded(
                "",
                "~$report.docx",
                ExcludeReason::Filtered(IgnoreReason::TempOrLockFile)
            ),
            // Engine temporary names are set aside before the path filter (M3-g).
            excluded(
                "docs",
                ".meari-download.tmp",
                ExcludeReason::EngineTemporary
            ),
        ]
    );
    assert_eq!(hasher.calls(), 1, "filtered files are never read");
}

#[tokio::test]
async fn unchanged_files_reuse_the_recorded_hash() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(root, "a.txt", b"hello").expect("write");
    let actual = file(root, "", "a.txt", b"hello").expect("snapshot");
    // A recorded hash that differs from the content proves the file was not read again.
    let recorded = blake(b"recorded earlier");

    let hasher = CountingHasher::default();
    let previous = [record(&actual, Some(recorded.clone()))];
    let result = scan(root, &previous, &hasher).await.expect("scan");
    assert_eq!(
        result
            .entries
            .first()
            .and_then(|entry| entry.content_hash.clone()),
        Some(recorded),
        "same size and time: hash reused"
    );
    assert_eq!(hasher.calls(), 0);

    for stale in [
        NodeSnapshot {
            mtime_ns: actual.mtime_ns - 1,
            ..actual.clone()
        },
        NodeSnapshot {
            size: actual.size + 1,
            ..actual.clone()
        },
    ] {
        let hasher = CountingHasher::default();
        let previous = [record(&stale, Some(blake(b"recorded earlier")))];
        let result = scan(root, &previous, &hasher).await.expect("scan");
        assert_eq!(
            result.entries,
            vec![actual.clone()],
            "changed: hashed again"
        );
        assert_eq!(hasher.calls(), 1);
    }

    let hasher = CountingHasher::default();
    let previous = [record(&actual, None)];
    let result = scan(root, &previous, &hasher).await.expect("scan");
    assert_eq!(result.entries, vec![actual], "no recorded hash: hashed");
    assert_eq!(hasher.calls(), 1);
}

#[tokio::test]
async fn missing_or_non_directory_root_is_an_error() {
    let temp = tempfile::tempdir().expect("tempdir");
    let hasher = CountingHasher::default();

    let missing = temp.path().join("not-mounted");
    assert!(matches!(
        scan(&missing, &[], &hasher).await,
        Err(ScanError::RootMissing(_))
    ));

    write(temp.path(), "plain-file", b"x").expect("write");
    assert!(matches!(
        scan(&temp.path().join("plain-file"), &[], &hasher).await,
        Err(ScanError::RootMissing(_))
    ));
}

#[tokio::test]
async fn file_changing_while_hashed_is_listed_without_a_hash() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(root, "busy.txt", b"draft").expect("write");
    let hasher = MutatingHasher {
        inner: Blake3Hasher::default(),
        path: root.join("busy.txt"),
    };

    let result = scan(root, &[], &hasher).await.expect("scan");
    let busy = result.entries.first().expect("busy.txt is still listed");
    assert_eq!(busy.key(), EntryKey::new("", "busy.txt"));
    assert_eq!(
        busy.content_hash, None,
        "no hash: R4 leaves the key alone this round"
    );
}

#[tokio::test]
async fn hash_of_a_different_length_than_listed_is_not_trusted() {
    // A size and a hash of different content must never travel together: uploading such a
    // snapshot would declare one length and send another.
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(root, "a.txt", b"hello").expect("write");

    let result = scan(root, &[], &MiscountingHasher::default())
        .await
        .expect("scan");
    let entry = result.entries.first().expect("a.txt is still listed");
    assert_eq!(entry.key(), EntryKey::new("", "a.txt"));
    assert_eq!(entry.content_hash, None);
}

#[cfg(windows)]
#[tokio::test]
async fn locked_file_is_listed_without_a_hash() {
    use std::os::windows::fs::OpenOptionsExt as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(root, "locked.docx", b"in use").expect("write");
    write(root, "free.txt", b"free").expect("write");
    // Share mode 0: no other handle may open the file while this one is alive.
    let _lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(root.join("locked.docx"))
        .expect("exclusive open");

    let hasher = CountingHasher::default();
    let result = scan(root, &[], &hasher).await.expect("scan");
    let keys: Vec<EntryKey> = result.entries.iter().map(NodeSnapshot::key).collect();
    assert_eq!(
        keys,
        vec![
            EntryKey::new("", "free.txt"),
            EntryKey::new("", "locked.docx")
        ],
        "an unreadable file is not treated as deleted"
    );
    let locked = result.entries.get(1).expect("locked entry");
    assert_eq!(locked.content_hash, None);
    assert!(!locked.is_dir);
}

#[cfg(unix)]
#[tokio::test]
async fn unreadable_file_and_directory_are_not_treated_as_deleted() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(root, "secret.txt", b"x").expect("write");
    write(root, "closed/inside.txt", b"y").expect("write");
    std::fs::set_permissions(
        root.join("secret.txt"),
        std::fs::Permissions::from_mode(0o000),
    )
    .expect("chmod file");
    std::fs::set_permissions(root.join("closed"), std::fs::Permissions::from_mode(0o000))
        .expect("chmod dir");
    if std::fs::read_dir(root.join("closed")).is_ok() {
        eprintln!("running with elevated permissions; skipping");
        return;
    }

    let hasher = CountingHasher::default();
    let result = scan(root, &[], &hasher).await.expect("scan");
    std::fs::set_permissions(root.join("closed"), std::fs::Permissions::from_mode(0o755))
        .expect("restore dir");

    let secret = result
        .entries
        .iter()
        .find(|entry| entry.name == "secret.txt")
        .expect("unreadable file is still listed");
    assert_eq!(secret.content_hash, None);
    assert_eq!(
        result.excluded,
        vec![excluded("", "closed", ExcludeReason::UnreadableDir)]
    );
}

#[tokio::test]
async fn symlinks_are_excluded_not_followed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let outside = tempfile::tempdir().expect("outside");
    let root = temp.path();
    write(outside.path(), "target.txt", b"outside").expect("write");
    write(root, "real.txt", b"real").expect("write");

    if let Err(error) = make_symlinks(outside.path(), root) {
        // Windows needs Developer Mode or elevation to create symbolic links.
        eprintln!("cannot create symlinks here ({error}); skipping");
        return;
    }

    let hasher = CountingHasher::default();
    let result = scan(root, &[], &hasher).await.expect("scan");
    assert_eq!(
        result.entries,
        vec![file(root, "", "real.txt", b"real").expect("real")]
    );
    assert_eq!(
        result.excluded,
        vec![
            excluded("", "dir-link", ExcludeReason::Symlink),
            excluded("", "file-link.txt", ExcludeReason::Symlink),
        ]
    );
    assert_eq!(hasher.calls(), 1, "link targets are never read");
}

#[cfg(windows)]
fn make_symlinks(outside: &Path, root: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(outside.join("target.txt"), root.join("file-link.txt"))?;
    std::os::windows::fs::symlink_dir(outside, root.join("dir-link"))
}

#[cfg(unix)]
fn make_symlinks(outside: &Path, root: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(outside.join("target.txt"), root.join("file-link.txt"))?;
    std::os::unix::fs::symlink(outside, root.join("dir-link"))
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn non_utf8_names_are_reported_not_listed() {
    use std::os::unix::ffi::OsStrExt as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(root, "fine.txt", b"ok").expect("write");
    let raw = std::ffi::OsStr::from_bytes(b"bad-\xff.txt");
    std::fs::write(root.join(raw), b"x").expect("write raw name");

    let hasher = CountingHasher::default();
    let result = scan(root, &[], &hasher).await.expect("scan");
    assert_eq!(
        result.entries,
        vec![file(root, "", "fine.txt", b"ok").expect("fine")]
    );
    assert_eq!(result.unrepresentable.len(), 1);
    assert!(
        result
            .unrepresentable
            .first()
            .is_some_and(|path| path.starts_with("bad-"))
    );
}
