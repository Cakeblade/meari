use std::pin::Pin;
use std::task::{Context, Poll};

use async_trait::async_trait;
use meari_core::daemon::HashOutput;
use tokio::io::{AsyncRead, ReadBuf};

use super::*;
use crate::hasher::Blake3Hasher;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[test]
fn prepared_temporary_file_uses_the_generated_name_shape() -> TestResult {
    let vault = tempfile::tempdir()?;
    let root = vault.path();
    let (temporary, _file) = prepare_temporary(root, &root.join("download.txt"))?
        .ok_or("failed to prepare a temporary file")?;
    let name = temporary
        .path()
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .ok_or("missing UTF-8 temporary file name")?;
    assert!(is_generated_temporary_name(name), "{name}");
    Ok(())
}

#[test]
fn temporary_removal_removes_a_regular_file_and_leaves_a_directory() -> TestResult {
    let vault = tempfile::tempdir()?;
    let root = vault.path();
    let file = EntryKey::new("", ".meari-file01.tmp");
    let directory = EntryKey::new("", ".meari-dir001.tmp");
    let file_path = root.join(&file.name);
    let directory_path = root.join(&directory.name);
    std::fs::write(&file_path, b"partial")?;
    std::fs::create_dir(&directory_path)?;

    assert!(remove_temporary_file(root, &file)?);
    assert!(!remove_temporary_file(root, &directory)?);
    assert!(!file_path.exists());
    assert!(directory_path.is_dir());
    Ok(())
}

#[cfg(unix)]
#[test]
fn temporary_removal_leaves_symlinks_and_files_below_symlinks() -> TestResult {
    use std::os::unix::fs::symlink;

    let vault = tempfile::tempdir()?;
    let root = vault.path();
    let target_dir = root.join("target");
    std::fs::create_dir(&target_dir)?;
    let target = target_dir.join(".meari-file01.tmp");
    std::fs::write(&target, b"partial")?;
    let file_link = EntryKey::new("", ".meari-link01.tmp");
    let file_link_path = root.join(&file_link.name);
    symlink(&target, &file_link_path)?;
    symlink(&target_dir, root.join("linked-directory"))?;

    assert!(!remove_temporary_file(root, &file_link)?);
    assert!(!remove_temporary_file(
        root,
        &EntryKey::new("linked-directory", ".meari-file01.tmp"),
    )?);
    assert!(std::fs::symlink_metadata(file_link_path)?.is_symlink());
    assert_eq!(std::fs::read(target)?, b"partial");
    Ok(())
}

fn download<'a>(key: &'a EntryKey, hash: &'a TaggedHash, placement: Placement) -> Download<'a> {
    Download {
        key,
        body: Box::pin(io::Cursor::new(b"remote")),
        expected_hash: hash,
        remote_mtime_ns: 1_700_000_000_000_000_000,
        placement,
    }
}

fn remote_hash() -> TaggedHash {
    TaggedHash::new(
        meari_core::model::hash_algo::BLAKE3,
        blake3::hash(b"remote").as_bytes().to_vec(),
    )
}

struct StalledBody {
    prefix: &'static [u8],
    cancel: CancellationToken,
}

impl AsyncRead for StalledBody {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.prefix.is_empty() {
            self.cancel.cancel();
            return Poll::Pending;
        }
        Pin::new(&mut self.prefix).poll_read(context, output)
    }
}

#[tokio::test]
async fn cancellation_while_the_body_is_stalled_removes_the_temporary_file() -> TestResult {
    let temp = tempfile::tempdir()?;
    let key = EntryKey::new("", "file");
    let hash = remote_hash();
    let cancel = CancellationToken::new();
    let body = Box::pin(StalledBody {
        prefix: b"rem",
        cancel: cancel.clone(),
    });
    let download = Download {
        body,
        ..download(&key, &hash, Placement::New)
    };
    let hasher = Blake3Hasher::default();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        write_file_cancellable(temp.path(), download, &hasher, &cancel),
    )
    .await?;
    assert!(matches!(result, Err(ApplyError::Cancelled)));
    assert!(
        tokio::fs::read_dir(temp.path())
            .await?
            .next_entry()
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn an_already_cancelled_download_leaves_no_temporary_file() -> TestResult {
    let temp = tempfile::tempdir()?;
    let key = EntryKey::new("", "file");
    let cancel = CancellationToken::new();
    cancel.cancel();
    let result = write_file_cancellable(
        temp.path(),
        download(&key, &remote_hash(), Placement::New),
        &Blake3Hasher::default(),
        &cancel,
    )
    .await;
    assert!(matches!(result, Err(ApplyError::Cancelled)));
    assert!(
        tokio::fs::read_dir(temp.path())
            .await?
            .next_entry()
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn an_uncancelled_download_is_written() -> TestResult {
    let temp = tempfile::tempdir()?;
    let key = EntryKey::new("", "file");
    let outcome = write_file_cancellable(
        temp.path(),
        download(&key, &remote_hash(), Placement::New),
        &Blake3Hasher::default(),
        &CancellationToken::new(),
    )
    .await?;
    assert!(matches!(outcome, WriteOutcome::Written { size: 6, .. }));
    assert_eq!(tokio::fs::read(temp.path().join("file")).await?, b"remote");
    Ok(())
}

struct CancellingHasher<'a>(&'a CancellationToken);

#[async_trait]
impl ContentHasher for CancellingHasher<'_> {
    fn algo_id(&self) -> u8 {
        meari_core::model::hash_algo::BLAKE3
    }

    async fn hash_stream(
        &self,
        reader: &mut (dyn AsyncRead + Unpin + Send),
    ) -> io::Result<HashOutput> {
        let output = Blake3Hasher::default().hash_stream(reader).await?;
        self.0.cancel();
        Ok(output)
    }
}

#[tokio::test]
async fn cancellation_as_verification_finishes_still_places_the_file() -> TestResult {
    let temp = tempfile::tempdir()?;
    let key = EntryKey::new("", "file");
    let cancel = CancellationToken::new();
    let outcome = write_file_cancellable(
        temp.path(),
        download(&key, &remote_hash(), Placement::New),
        &CancellingHasher(&cancel),
        &cancel,
    )
    .await?;
    assert!(matches!(outcome, WriteOutcome::Written { size: 6, .. }));
    assert_eq!(tokio::fs::read(temp.path().join("file")).await?, b"remote");
    Ok(())
}

#[tokio::test]
async fn algorithm_mismatch_leaves_no_temporary_file() -> TestResult {
    let temp = tempfile::tempdir()?;
    let key = EntryKey::new("", "file");
    let mut hash = remote_hash();
    hash.algo = hash.algo.saturating_add(1);
    let result = write_file(
        temp.path(),
        download(&key, &hash, Placement::New),
        &Blake3Hasher::default(),
    )
    .await;
    assert!(matches!(result, Err(ApplyError::HashMismatch)));
    assert!(
        tokio::fs::read_dir(temp.path())
            .await?
            .next_entry()
            .await?
            .is_none()
    );
    Ok(())
}

struct FailingHasher;

#[async_trait]
impl ContentHasher for FailingHasher {
    fn algo_id(&self) -> u8 {
        meari_core::model::hash_algo::BLAKE3
    }

    async fn hash_stream(
        &self,
        _reader: &mut (dyn AsyncRead + Unpin + Send),
    ) -> io::Result<HashOutput> {
        Err(io::Error::other("simulated hash read failure"))
    }
}

#[tokio::test]
async fn verification_read_error_cleans_up_and_keeps_the_original() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("file");
    tokio::fs::write(&path, b"original").await?;
    let expected = file_state(&tokio::fs::symlink_metadata(&path).await?)?;
    let key = EntryKey::new("", "file");
    let result = write_file(
        temp.path(),
        download(&key, &remote_hash(), Placement::Replace(expected)),
        &FailingHasher,
    )
    .await;
    assert!(matches!(result, Err(ApplyError::Io(_))));
    assert_eq!(tokio::fs::read(&path).await?, b"original");
    let mut entries = tokio::fs::read_dir(temp.path()).await?;
    assert_eq!(
        entries.next_entry().await?.expect("original file").path(),
        path
    );
    assert!(entries.next_entry().await?.is_none());
    Ok(())
}

struct EditingHasher {
    path: PathBuf,
    delete: bool,
}

#[async_trait]
impl ContentHasher for EditingHasher {
    fn algo_id(&self) -> u8 {
        meari_core::model::hash_algo::BLAKE3
    }

    async fn hash_stream(
        &self,
        reader: &mut (dyn AsyncRead + Unpin + Send),
    ) -> io::Result<HashOutput> {
        if self.delete {
            tokio::fs::remove_file(&self.path).await?;
        } else {
            tokio::fs::write(&self.path, b"edited during verification").await?;
        }
        Blake3Hasher::default().hash_stream(reader).await
    }
}

#[tokio::test]
async fn placement_rechecks_after_streaming_and_verification() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("file");
    let key = EntryKey::new("", "file");
    let hash = remote_hash();
    for delete in [false, true] {
        tokio::fs::write(&path, b"original").await?;
        let expected = file_state(&tokio::fs::symlink_metadata(&path).await?)?;
        let outcome = write_file(
            temp.path(),
            download(&key, &hash, Placement::Replace(expected)),
            &EditingHasher {
                path: path.clone(),
                delete,
            },
        )
        .await?;
        assert_eq!(outcome, WriteOutcome::Changed);
        if delete {
            assert!(!tokio::fs::try_exists(&path).await?);
        } else {
            assert_eq!(tokio::fs::read(&path).await?, b"edited during verification");
            tokio::fs::remove_file(&path).await?;
        }
        assert!(
            tokio::fs::read_dir(temp.path())
                .await?
                .next_entry()
                .await?
                .is_none()
        );
    }
    Ok(())
}

#[tokio::test]
async fn timestamp_only_changes_protect_all_destructive_operations() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("file");
    tokio::fs::write(&path, b"original").await?;
    let mut expected = file_state(&tokio::fs::symlink_metadata(&path).await?)?;
    expected.mtime_ns = expected.mtime_ns.saturating_sub(1_000_000_000);
    let key = EntryKey::new("", "file");
    assert_eq!(
        delete_file(temp.path(), &key, expected).await?,
        Outcome::Changed
    );
    assert_eq!(
        rename_to_copy(temp.path(), &key, "copy", expected).await?,
        Outcome::Changed
    );
    assert_eq!(
        write_file(
            temp.path(),
            download(&key, &remote_hash(), Placement::Replace(expected)),
            &Blake3Hasher::default(),
        )
        .await?,
        WriteOutcome::Changed
    );
    assert_eq!(tokio::fs::read(&path).await?, b"original");
    assert!(!tokio::fs::try_exists(temp.path().join("copy")).await?);
    Ok(())
}

#[tokio::test]
async fn occupied_directory_and_missing_parents_are_skipped() -> TestResult {
    let temp = tempfile::tempdir()?;
    let key = EntryKey::new("", "folder");
    tokio::fs::create_dir(temp.path().join("folder")).await?;
    assert_eq!(
        write_file(
            temp.path(),
            download(&key, &remote_hash(), Placement::New),
            &Blake3Hasher::default(),
        )
        .await?,
        WriteOutcome::Changed
    );
    let missing = EntryKey::new("missing/nested", "child");
    let expected = Expected {
        size: 0,
        mtime_ns: 0,
    };
    assert_eq!(create_dir(temp.path(), &missing).await?, Outcome::Changed);
    assert_eq!(
        delete_file(temp.path(), &missing, expected).await?,
        Outcome::Done
    );
    assert_eq!(
        remove_dir_if_empty(temp.path(), &missing).await?,
        Outcome::Done
    );
    assert_eq!(
        rename_to_copy(temp.path(), &missing, "copy", expected).await?,
        Outcome::Changed
    );
    assert!(
        tokio::fs::symlink_metadata(temp.path().join("folder"))
            .await?
            .is_dir()
    );
    Ok(())
}

#[test]
fn invalid_components_include_empty_segments_and_nuls() {
    for key in [
        EntryKey::new("a//b", "file"),
        EntryKey::new("a/", "file"),
        EntryKey::new("a/./b", "file"),
        EntryKey::new("a\0b", "file"),
        EntryKey::new("", "file\0name"),
    ] {
        assert!(matches!(
            key_to_path(Path::new("vault"), &key),
            Err(ApplyError::InvalidKey(_))
        ));
    }
}

#[cfg(windows)]
#[test]
fn windows_drive_prefix_cannot_replace_the_root() {
    for key in [EntryKey::new("C:", "file"), EntryKey::new("", "C:other")] {
        assert!(matches!(
            key_to_path(Path::new(r"D:\vault"), &key),
            Err(ApplyError::InvalidKey(_))
        ));
    }
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn symlink_targets_and_parent_directories_are_not_followed() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("vault");
    let outside = temp.path().join("outside");
    tokio::fs::create_dir(&root).await?;
    tokio::fs::create_dir(&outside).await?;
    tokio::fs::write(outside.join("file"), b"original").await?;
    let expected = file_state(&tokio::fs::symlink_metadata(outside.join("file")).await?)?;
    let link_root = root.clone();
    let link_outside = outside.clone();
    let linked =
        tokio::task::spawn_blocking(move || make_symlinks(&link_root, &link_outside)).await?;
    if let Err(error) = linked {
        if matches!(
            error.kind(),
            io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
        ) || (cfg!(windows) && error.raw_os_error() == Some(1314))
        {
            eprintln!("symlink creation is unavailable: {error}");
            return Ok(());
        }
        return Err(error.into());
    }
    for key in [
        EntryKey::new("", "file-link"),
        EntryKey::new("dir-link", "file"),
    ] {
        assert_eq!(delete_file(&root, &key, expected).await?, Outcome::Changed);
        assert_eq!(
            rename_to_copy(&root, &key, "copy", expected).await?,
            Outcome::Changed
        );
        assert_eq!(create_dir(&root, &key).await?, Outcome::Changed);
        assert_eq!(remove_dir_if_empty(&root, &key).await?, Outcome::Changed);
        for placement in [Placement::New, Placement::Replace(expected)] {
            assert_eq!(
                write_file(
                    &root,
                    download(&key, &remote_hash(), placement),
                    &Blake3Hasher::default()
                )
                .await?,
                WriteOutcome::Changed
            );
        }
    }
    let directory_link = EntryKey::new("", "dir-link");
    assert_eq!(create_dir(&root, &directory_link).await?, Outcome::Changed);
    assert_eq!(
        remove_dir_if_empty(&root, &directory_link).await?,
        Outcome::Changed
    );
    assert_eq!(tokio::fs::read(outside.join("file")).await?, b"original");
    Ok(())
}

#[cfg(windows)]
fn make_symlinks(root: &Path, outside: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(outside.join("file"), root.join("file-link"))?;
    std::os::windows::fs::symlink_dir(outside, root.join("dir-link"))
}

#[cfg(unix)]
fn make_symlinks(root: &Path, outside: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(outside.join("file"), root.join("file-link"))?;
    std::os::unix::fs::symlink(outside, root.join("dir-link"))
}
