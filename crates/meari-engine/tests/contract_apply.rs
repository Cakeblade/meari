//! Contract tests for the local apply primitives
//! (docs/modules/daemon/interface.md §5 step 7, docs/engineering-rules.md §5.3,
//! docs/plans/M2.md M2-c, K7, K9).

use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::UNIX_EPOCH;

use meari_core::model::{EntryKey, TaggedHash, hash_algo};
use meari_core::storage::ByteStream;
use meari_engine::hasher::Blake3Hasher;
use meari_engine::local::apply::{
    ApplyError, Download, Expected, Outcome, Placement, WriteOutcome, create_dir, delete_file,
    remove_dir_if_empty, rename_to_copy, write_file,
};
use tokio::io::{AsyncRead, ReadBuf};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// 2023-11-14T22:13:20Z, a whole second so every filesystem can store it exactly.
const REMOTE_MTIME_NS: i64 = 1_700_000_000_000_000_000;

fn blake(bytes: &[u8]) -> TaggedHash {
    TaggedHash::new(hash_algo::BLAKE3, blake3::hash(bytes).as_bytes().to_vec())
}

fn body(bytes: &[u8]) -> ByteStream {
    Box::pin(std::io::Cursor::new(bytes.to_vec()))
}

/// Hands out `prefix` and then fails, like a download cut off mid-transfer.
struct FailingBody {
    prefix: Vec<u8>,
}

impl AsyncRead for FailingBody {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.prefix.is_empty() {
            return Poll::Ready(Err(std::io::Error::other("connection reset")));
        }
        let count = buf.remaining().min(self.prefix.len());
        let head: Vec<u8> = self.prefix.drain(..count).collect();
        buf.put_slice(&head);
        Poll::Ready(Ok(()))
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

/// What the scan saw: size and modification time in nanoseconds since the Unix epoch.
fn seen(root: &Path, rel: &str) -> TestResult<Expected> {
    let metadata = std::fs::metadata(root.join(rel))?;
    let mtime = metadata.modified()?.duration_since(UNIX_EPOCH)?.as_nanos();
    Ok(Expected {
        size: metadata.len(),
        mtime_ns: i64::try_from(mtime)?,
    })
}

/// Names in a directory, sorted, to show that no temporary file was left behind.
fn listing(dir: &Path) -> TestResult<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

fn download<'a>(
    key: &'a EntryKey,
    bytes: &[u8],
    expected_hash: &'a TaggedHash,
    placement: Placement,
) -> Download<'a> {
    Download {
        key,
        body: body(bytes),
        expected_hash,
        remote_mtime_ns: REMOTE_MTIME_NS,
        placement,
    }
}

#[tokio::test]
async fn download_to_a_new_path_lands_verified_with_the_remote_time() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    std::fs::create_dir(root.join("docs")).expect("mkdir");
    let key = EntryKey::new("docs", "plan.md");
    let hash = blake(b"v1");

    let outcome = write_file(
        root,
        download(&key, b"v1", &hash, Placement::New),
        &Blake3Hasher::default(),
    )
    .await
    .expect("write");

    assert_eq!(
        std::fs::read(root.join("docs/plan.md")).expect("read"),
        b"v1"
    );
    let landed = seen(root, "docs/plan.md").expect("stat");
    assert_eq!(
        landed.mtime_ns, REMOTE_MTIME_NS,
        "modification time travels"
    );
    assert_eq!(
        outcome,
        WriteOutcome::Written {
            size: landed.size,
            mtime_ns: landed.mtime_ns
        },
        "reports what is on disk now, for the next scan's hash reuse"
    );
    assert_eq!(listing(&root.join("docs")).expect("list"), ["plan.md"]);
}

#[tokio::test]
async fn download_never_clobbers_a_file_that_appeared() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(root, "notes.txt", b"local work").expect("write");
    let key = EntryKey::new("", "notes.txt");
    let hash = blake(b"remote");

    let outcome = write_file(
        root,
        download(&key, b"remote", &hash, Placement::New),
        &Blake3Hasher::default(),
    )
    .await
    .expect("write");

    assert_eq!(outcome, WriteOutcome::Changed);
    assert_eq!(
        std::fs::read(root.join("notes.txt")).expect("read"),
        b"local work"
    );
    assert_eq!(listing(root).expect("list"), ["notes.txt"]);
}

#[cfg(windows)]
#[tokio::test]
async fn download_never_clobbers_a_name_differing_only_in_case() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(root, "Report.txt", b"local").expect("write");
    let key = EntryKey::new("", "report.txt");
    let hash = blake(b"remote");

    let outcome = write_file(
        root,
        download(&key, b"remote", &hash, Placement::New),
        &Blake3Hasher::default(),
    )
    .await
    .expect("write");

    assert_eq!(outcome, WriteOutcome::Changed);
    assert_eq!(listing(root).expect("list"), ["Report.txt"]);
    assert_eq!(
        std::fs::read(root.join("Report.txt")).expect("read"),
        b"local"
    );
}

#[tokio::test]
async fn download_with_wrong_content_is_discarded() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let key = EntryKey::new("", "plan.md");
    let hash = blake(b"what the manifest promised");

    let result = write_file(
        root,
        download(&key, b"something else", &hash, Placement::New),
        &Blake3Hasher::default(),
    )
    .await;

    assert!(
        matches!(result, Err(ApplyError::HashMismatch)),
        "{result:?}"
    );
    assert_eq!(listing(root).expect("list"), Vec::<String>::new());
}

#[tokio::test]
async fn download_for_another_hash_algorithm_is_refused_up_front() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let key = EntryKey::new("", "plan.md");
    let foreign = TaggedHash::new(hash_algo::BLAKE3 + 1, vec![0; 32]);

    let result = write_file(
        root,
        download(&key, b"v1", &foreign, Placement::New),
        &Blake3Hasher::default(),
    )
    .await;

    assert!(
        matches!(result, Err(ApplyError::HashMismatch)),
        "{result:?}"
    );
    assert_eq!(listing(root).expect("list"), Vec::<String>::new());
}

#[cfg(windows)]
#[tokio::test]
async fn conflict_copy_is_not_left_behind_when_the_original_cannot_move() {
    use std::os::windows::fs::OpenOptionsExt as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(root, "plan.md", b"mine").expect("write");
    let expected = seen(root, "plan.md").expect("stat");
    let key = EntryKey::new("", "plan.md");
    // Held exclusively, as an editor might: the original cannot be moved or removed.
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(root.join("plan.md"))
        .expect("exclusive open");

    let result = rename_to_copy(root, &key, "plan (dev).md", expected).await;
    drop(lock);

    assert!(!matches!(result, Ok(Outcome::Done)), "{result:?}");
    assert_eq!(
        listing(root).expect("list"),
        ["plan.md"],
        "no copy name sharing the original's data"
    );
    assert_eq!(std::fs::read(root.join("plan.md")).expect("read"), b"mine");
}

#[tokio::test]
async fn interrupted_download_leaves_no_trace() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(root, "plan.md", b"old").expect("write");
    let key = EntryKey::new("", "plan.md");
    let hash = blake(b"new content");
    let expected = seen(root, "plan.md").expect("stat");

    let result = write_file(
        root,
        Download {
            key: &key,
            body: Box::pin(FailingBody {
                prefix: b"new".to_vec(),
            }),
            expected_hash: &hash,
            remote_mtime_ns: REMOTE_MTIME_NS,
            placement: Placement::Replace(expected),
        },
        &Blake3Hasher::default(),
    )
    .await;

    assert!(matches!(result, Err(ApplyError::Io(_))), "{result:?}");
    assert_eq!(std::fs::read(root.join("plan.md")).expect("read"), b"old");
    assert_eq!(listing(root).expect("list"), ["plan.md"]);
}

#[tokio::test]
async fn replacing_download_requires_the_file_as_scanned() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let key = EntryKey::new("", "plan.md");
    let hash = blake(b"remote v2");
    let hasher = Blake3Hasher::default();

    // Unchanged since the scan: replaced.
    write(root, "plan.md", b"v1").expect("write");
    let expected = seen(root, "plan.md").expect("stat");
    let outcome = write_file(
        root,
        download(&key, b"remote v2", &hash, Placement::Replace(expected)),
        &hasher,
    )
    .await
    .expect("write");
    assert!(
        matches!(outcome, WriteOutcome::Written { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        std::fs::read(root.join("plan.md")).expect("read"),
        b"remote v2"
    );

    // Edited after the scan: kept.
    write(root, "plan.md", b"v1").expect("write");
    let expected = seen(root, "plan.md").expect("stat");
    write(root, "plan.md", b"edited after the scan").expect("edit");
    let outcome = write_file(
        root,
        download(&key, b"remote v2", &hash, Placement::Replace(expected)),
        &hasher,
    )
    .await
    .expect("write");
    assert_eq!(outcome, WriteOutcome::Changed);
    assert_eq!(
        std::fs::read(root.join("plan.md")).expect("read"),
        b"edited after the scan"
    );

    // Deleted after the scan: not recreated this round.
    std::fs::remove_file(root.join("plan.md")).expect("delete");
    let outcome = write_file(
        root,
        download(&key, b"remote v2", &hash, Placement::Replace(expected)),
        &hasher,
    )
    .await
    .expect("write");
    assert_eq!(outcome, WriteOutcome::Changed);
    assert_eq!(listing(root).expect("list"), Vec::<String>::new());
}

#[tokio::test]
async fn download_into_a_missing_folder_is_skipped() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let key = EntryKey::new("gone", "plan.md");
    let hash = blake(b"v1");

    let outcome = write_file(
        root,
        download(&key, b"v1", &hash, Placement::New),
        &Blake3Hasher::default(),
    )
    .await
    .expect("write");

    assert_eq!(outcome, WriteOutcome::Changed);
    assert_eq!(listing(root).expect("list"), Vec::<String>::new());
}

#[tokio::test]
async fn delete_only_removes_the_file_as_scanned() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let key = EntryKey::new("", "old.txt");

    write(root, "old.txt", b"bye").expect("write");
    let expected = seen(root, "old.txt").expect("stat");
    assert_eq!(
        delete_file(root, &key, expected).await.expect("delete"),
        Outcome::Done
    );
    assert_eq!(listing(root).expect("list"), Vec::<String>::new());

    assert_eq!(
        delete_file(root, &key, expected).await.expect("delete"),
        Outcome::Done,
        "already gone is the goal"
    );

    write(root, "old.txt", b"bye").expect("write");
    let expected = seen(root, "old.txt").expect("stat");
    write(root, "old.txt", b"revived and edited").expect("edit");
    assert_eq!(
        delete_file(root, &key, expected).await.expect("delete"),
        Outcome::Changed
    );
    assert_eq!(
        std::fs::read(root.join("old.txt")).expect("read"),
        b"revived and edited"
    );
}

#[tokio::test]
async fn conflict_copy_rename_never_overwrites() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let key = EntryKey::new("docs", "plan.md");
    let copy = "plan (linux-laptop).md";

    write(root, "docs/plan.md", b"mine").expect("write");
    let expected = seen(root, "docs/plan.md").expect("stat");
    assert_eq!(
        rename_to_copy(root, &key, copy, expected)
            .await
            .expect("rename"),
        Outcome::Done
    );
    assert_eq!(
        listing(&root.join("docs")).expect("list"),
        ["plan (linux-laptop).md"]
    );
    assert_eq!(
        std::fs::read(root.join("docs").join(copy)).expect("read"),
        b"mine"
    );

    // The copy name is taken: both files stay as they are.
    write(root, "docs/plan.md", b"mine again").expect("write");
    let expected = seen(root, "docs/plan.md").expect("stat");
    assert_eq!(
        rename_to_copy(root, &key, copy, expected)
            .await
            .expect("rename"),
        Outcome::Changed
    );
    assert_eq!(
        std::fs::read(root.join("docs/plan.md")).expect("read"),
        b"mine again"
    );
    assert_eq!(
        std::fs::read(root.join("docs").join(copy)).expect("read"),
        b"mine"
    );

    // The source changed after the scan: not renamed.
    std::fs::remove_file(root.join("docs").join(copy)).expect("cleanup");
    write(root, "docs/plan.md", b"edited after the scan").expect("edit");
    assert_eq!(
        rename_to_copy(root, &key, copy, expected)
            .await
            .expect("rename"),
        Outcome::Changed
    );
    assert_eq!(listing(&root.join("docs")).expect("list"), ["plan.md"]);
}

#[tokio::test]
async fn folders_are_created_and_removed_only_when_empty() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let key = EntryKey::new("", "figures");

    assert_eq!(create_dir(root, &key).await.expect("mkdir"), Outcome::Done);
    assert!(root.join("figures").is_dir());
    assert_eq!(
        create_dir(root, &key).await.expect("mkdir again"),
        Outcome::Done,
        "already a folder"
    );

    write(root, "figures/chart.png", b"png").expect("write");
    assert_eq!(
        remove_dir_if_empty(root, &key).await.expect("rmdir"),
        Outcome::Changed,
        "not empty: kept"
    );
    assert!(root.join("figures/chart.png").is_file());

    std::fs::remove_file(root.join("figures/chart.png")).expect("cleanup");
    assert_eq!(
        remove_dir_if_empty(root, &key).await.expect("rmdir"),
        Outcome::Done
    );
    assert!(!root.join("figures").exists());
    assert_eq!(
        remove_dir_if_empty(root, &key).await.expect("rmdir"),
        Outcome::Done,
        "already gone"
    );

    write(root, "figures", b"a file where a folder was planned").expect("write");
    assert_eq!(
        create_dir(root, &key).await.expect("mkdir"),
        Outcome::Changed
    );
    assert_eq!(
        remove_dir_if_empty(root, &key).await.expect("rmdir"),
        Outcome::Changed
    );
    assert!(root.join("figures").is_file());
}

#[tokio::test]
async fn keys_cannot_escape_the_vault() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("vault");
    std::fs::create_dir(&root).expect("mkdir");
    write(temp.path(), "outside.txt", b"keep").expect("write");
    let expected = seen(temp.path(), "outside.txt").expect("stat");
    let hash = blake(b"x");
    let hasher = Blake3Hasher::default();

    for key in [
        EntryKey::new("", ".."),
        EntryKey::new("", "."),
        EntryKey::new("", ""),
        EntryKey::new("..", "outside.txt"),
        EntryKey::new("a/../..", "outside.txt"),
        EntryKey::new("/abs", "x"),
        EntryKey::new("", "a/b"),
        EntryKey::new("", r"a\b"),
        EntryKey::new(r"..\..", "outside.txt"),
    ] {
        let label = format!("{key:?}");
        assert!(
            matches!(
                write_file(&root, download(&key, b"x", &hash, Placement::New), &hasher).await,
                Err(ApplyError::InvalidKey(_))
            ),
            "write {label}"
        );
        assert!(
            matches!(
                delete_file(&root, &key, expected).await,
                Err(ApplyError::InvalidKey(_))
            ),
            "delete {label}"
        );
        assert!(
            matches!(
                rename_to_copy(&root, &key, "copy.txt", expected).await,
                Err(ApplyError::InvalidKey(_))
            ),
            "rename {label}"
        );
        assert!(
            matches!(
                create_dir(&root, &key).await,
                Err(ApplyError::InvalidKey(_))
            ),
            "mkdir {label}"
        );
        assert!(
            matches!(
                remove_dir_if_empty(&root, &key).await,
                Err(ApplyError::InvalidKey(_))
            ),
            "rmdir {label}"
        );
    }
    let valid = EntryKey::new("", "plan.md");
    for copy_name in ["..", "a/b", r"a\b", ""] {
        assert!(
            matches!(
                rename_to_copy(&root, &valid, copy_name, expected).await,
                Err(ApplyError::InvalidKey(_))
            ),
            "copy name {copy_name:?}"
        );
    }
    assert_eq!(
        std::fs::read(temp.path().join("outside.txt")).expect("read"),
        b"keep"
    );
}
