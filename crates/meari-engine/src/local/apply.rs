//! Local filesystem changes guarded by the state observed during scanning.

use std::fs::Metadata;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use meari_core::daemon::ContentHasher;
use meari_core::model::{EntryKey, TaggedHash};
use meari_core::storage::ByteStream;
use tempfile::NamedTempFile;
use thiserror::Error;
use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;

use super::scan::{ExcludeReason, ExcludedEntry};
use super::system_time_ns;
use super::temporary::{PREFIX, RANDOM_LENGTH, SUFFIX, is_generated_temporary_name};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Expected {
    pub size: u64,
    pub mtime_ns: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    New,
    Replace(Expected),
}

#[derive(Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    Written { size: u64, mtime_ns: i64 },
    Changed,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Changed,
}

#[derive(Debug, Error)]
pub enum ApplyError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("downloaded content does not match the expected hash")]
    HashMismatch,
    #[error("invalid entry key component: {0:?}")]
    InvalidKey(String),
    #[error("download cancelled")]
    Cancelled,
}

pub struct Download<'a> {
    pub key: &'a EntryKey,
    pub body: ByteStream,
    pub expected_hash: &'a TaggedHash,
    pub remote_mtime_ns: i64,
    pub placement: Placement,
}

impl std::fmt::Debug for Download<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Download")
            .field("key", self.key)
            .field("expected_hash", self.expected_hash)
            .field("remote_mtime_ns", &self.remote_mtime_ns)
            .field("placement", &self.placement)
            .finish_non_exhaustive()
    }
}

pub async fn write_file(
    root: &Path,
    download: Download<'_>,
    hasher: &dyn ContentHasher,
) -> Result<WriteOutcome, ApplyError> {
    write_file_cancellable(root, download, hasher, &CancellationToken::new()).await
}

pub async fn write_file_cancellable(
    root: &Path,
    download: Download<'_>,
    hasher: &dyn ContentHasher,
    cancel: &CancellationToken,
) -> Result<WriteOutcome, ApplyError> {
    let path = key_to_path(root, download.key)?;
    if download.expected_hash.algo != hasher.algo_id() {
        // This hasher can never produce the expected digest; do not download for nothing.
        return Err(ApplyError::HashMismatch);
    }
    let root = root.to_owned();
    let temporary_path = path.clone();
    let temporary_root = root.clone();
    let temporary =
        tokio::task::spawn_blocking(move || prepare_temporary(&temporary_root, &temporary_path))
            .await
            .map_err(io::Error::other)??;
    let Some((temporary, mut file)) = temporary else {
        return Ok(WriteOutcome::Changed);
    };

    let verified = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ApplyError::Cancelled),
        result = stream_and_verify(&mut file, download.body, download.expected_hash, hasher) => result,
    };
    drop(file);
    if matches!(verified, Err(ApplyError::Cancelled)) {
        close_cancelled_temporary(temporary).await;
        return Err(ApplyError::Cancelled);
    }

    // Once verified, finish placement so the caller can record the file in the index.
    let placement = download.placement;
    let remote_mtime_ns = download.remote_mtime_ns;
    tokio::task::spawn_blocking(move || {
        // Keep cleanup on the blocking pool even when streaming or verification failed.
        let temporary = temporary;
        verified?;
        let written = finish_temporary(&temporary, remote_mtime_ns)?;
        place_temporary(&root, &path, temporary, placement, written)
    })
    .await
    .map_err(io::Error::other)?
}

fn prepare_temporary(
    root: &Path,
    path: &Path,
) -> Result<Option<(NamedTempFile, tokio::fs::File)>, ApplyError> {
    if !parents_are_directories(root, path)? {
        return Ok(None);
    }
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    let temporary = match tempfile::Builder::new()
        .prefix(PREFIX)
        .suffix(SUFFIX)
        .rand_bytes(RANDOM_LENGTH)
        .tempfile_in(parent)
    {
        Ok(temporary) => temporary,
        Err(error) if path_is_missing(&error) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let file = tokio::fs::File::from_std(temporary.as_file().try_clone()?);
    Ok(Some((temporary, file)))
}

async fn stream_and_verify(
    file: &mut tokio::fs::File,
    mut body: ByteStream,
    expected_hash: &TaggedHash,
    hasher: &dyn ContentHasher,
) -> Result<(), ApplyError> {
    tokio::io::copy(&mut body, file).await?;
    file.flush().await?;
    file.sync_all().await?;
    file.rewind().await?;
    let output = hasher.hash_stream(file).await?;
    if output.hash != *expected_hash {
        return Err(ApplyError::HashMismatch);
    }
    Ok(())
}

async fn close_cancelled_temporary(temporary: NamedTempFile) {
    let result = tokio::task::spawn_blocking(move || temporary.close())
        .await
        .map_err(io::Error::other)
        .and_then(std::convert::identity);
    if let Err(error) = result {
        tracing::warn!(%error, "could not remove the cancelled download's temporary file");
    }
}

fn finish_temporary(temporary: &NamedTempFile, remote_mtime_ns: i64) -> io::Result<Expected> {
    if let Some(time) = time_from_ns(remote_mtime_ns) {
        if let Err(error) = temporary.as_file().set_modified(time) {
            tracing::warn!(%error, "could not preserve the remote modification time");
        }
    } else {
        tracing::warn!(remote_mtime_ns, "remote modification time is out of range");
    }
    // Ask the open handle rather than the path, so the values belong to this very file.
    file_state(&temporary.as_file().metadata()?)
}

fn time_from_ns(nanos: i64) -> Option<SystemTime> {
    let duration = Duration::from_nanos(nanos.unsigned_abs());
    if nanos < 0 {
        UNIX_EPOCH.checked_sub(duration)
    } else {
        UNIX_EPOCH.checked_add(duration)
    }
}

fn place_temporary(
    root: &Path,
    path: &Path,
    temporary: NamedTempFile,
    placement: Placement,
    written: Expected,
) -> Result<WriteOutcome, ApplyError> {
    if !parents_are_directories(root, path)? {
        return Ok(WriteOutcome::Changed);
    }
    let result = match placement {
        Placement::New => temporary.persist_noclobber(path),
        Placement::Replace(expected) => {
            if !matches_expected(current_metadata(path)?.as_ref(), expected)? {
                return Ok(WriteOutcome::Changed);
            }
            temporary.persist(path)
        }
    };
    match result {
        Ok(_) => Ok(WriteOutcome::Written {
            size: written.size,
            mtime_ns: written.mtime_ns,
        }),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            Ok(WriteOutcome::Changed)
        }
        Err(error) if path_is_missing(&error.error) => Ok(WriteOutcome::Changed),
        Err(error) => {
            // Windows can report AccessDenied when a directory occupies the destination.
            let metadata = current_metadata(path)?;
            let changed = match placement {
                Placement::New => metadata.is_some(),
                Placement::Replace(expected) => !matches_expected(metadata.as_ref(), expected)?,
            };
            if changed {
                return Ok(WriteOutcome::Changed);
            }
            Err(error.error.into())
        }
    }
}

pub async fn delete_file(
    root: &Path,
    key: &EntryKey,
    expected: Expected,
) -> Result<Outcome, ApplyError> {
    let path = key_to_path(root, key)?;
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || delete_checked(&root, &path, expected))
        .await
        .map_err(io::Error::other)?
}

fn delete_checked(root: &Path, path: &Path, expected: Expected) -> Result<Outcome, ApplyError> {
    if !parents_are_directories(root, path)? {
        return missing_parent_outcome(root, path);
    }
    let metadata = current_metadata(path)?;
    if metadata.is_none() {
        return Ok(Outcome::Done);
    }
    if !matches_expected(metadata.as_ref(), expected)? {
        return Ok(Outcome::Changed);
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(Outcome::Done),
        Err(error) if path_is_missing(&error) => Ok(Outcome::Done),
        Err(error) => Err(error.into()),
    }
}

pub(crate) async fn cleanup_leftover_temporaries(
    vault_id: &str,
    root: &Path,
    excluded: &[ExcludedEntry],
) {
    // CLI and daemon hold the vault lock for the round, so files found by the scan are leftovers.
    let candidates: Vec<_> = excluded
        .iter()
        .filter(|entry| {
            entry.reason == ExcludeReason::EngineTemporary
                && is_generated_temporary_name(&entry.key.name)
        })
        .map(|entry| entry.key.clone())
        .collect();
    if candidates.is_empty() {
        return;
    }
    let root = root.to_owned();
    let id = vault_id.to_owned();
    match tokio::task::spawn_blocking(move || remove_temporary_files(&id, &root, &candidates)).await
    {
        Ok(0) => (),
        Ok(count) => tracing::info!(vault_id, count, "removed leftover engine temporary files"),
        Err(error) => tracing::debug!(vault_id, %error, "engine temporary file cleanup failed"),
    }
}

fn remove_temporary_files(vault_id: &str, root: &Path, candidates: &[EntryKey]) -> usize {
    let mut removed = 0;
    for key in candidates {
        match remove_temporary_file(root, key) {
            Ok(true) => removed += 1,
            Ok(false) => (),
            Err(error) => {
                tracing::debug!(vault_id, key = %key.to_rel_path(), %error, "could not remove leftover engine temporary file");
            }
        }
    }
    removed
}

pub(super) fn remove_temporary_file(root: &Path, key: &EntryKey) -> Result<bool, ApplyError> {
    let path = key_to_path(root, key)?;
    if !parents_are_directories(root, &path)? || !std::fs::symlink_metadata(&path)?.is_file() {
        return Ok(false);
    }
    std::fs::remove_file(path)?;
    Ok(true)
}

pub async fn rename_to_copy(
    root: &Path,
    key: &EntryKey,
    copy_name: &str,
    expected: Expected,
) -> Result<Outcome, ApplyError> {
    let path = key_to_path(root, key)?;
    let copy = key_to_path(root, &EntryKey::new(&key.parent_dir, copy_name))?;
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || rename_checked(&root, &path, &copy, expected))
        .await
        .map_err(io::Error::other)?
}

fn rename_checked(
    root: &Path,
    path: &Path,
    copy: &Path,
    expected: Expected,
) -> Result<Outcome, ApplyError> {
    if !parents_are_directories(root, path)? || current_metadata(copy)?.is_some() {
        return Ok(Outcome::Changed);
    }
    if !matches_expected(current_metadata(path)?.as_ref(), expected)? {
        return Ok(Outcome::Changed);
    }
    match std::fs::hard_link(path, copy) {
        Ok(()) => finish_linked_rename(root, path, copy, expected),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists || path_is_missing(&error) => {
            Ok(Outcome::Changed)
        }
        // Filesystems without hard links (FAT, exFAT) report this in different ways, so any
        // other failure falls back to a rename right after checking the copy name is free.
        Err(_) => rename_without_link(path, copy, expected),
    }
}

/// The copy shares the original's data until the original name is removed. If that removal
/// does not happen, the copy is dropped so the two names never stay linked.
fn finish_linked_rename(
    root: &Path,
    path: &Path,
    copy: &Path,
    expected: Expected,
) -> Result<Outcome, ApplyError> {
    let removed = delete_checked(root, path, expected);
    if !matches!(removed, Ok(Outcome::Done)) {
        // The copy was created by the hard link above, so it is ours to remove. A failure here
        // is logged; the removal result below is what the caller acts on.
        if let Err(error) = std::fs::remove_file(copy) {
            tracing::warn!(%error, "could not undo the conflict copy link");
        }
    }
    removed
}

fn rename_without_link(
    path: &Path,
    copy: &Path,
    expected: Expected,
) -> Result<Outcome, ApplyError> {
    if !matches_expected(current_metadata(path)?.as_ref(), expected)?
        || current_metadata(copy)?.is_some()
    {
        return Ok(Outcome::Changed);
    }
    match std::fs::rename(path, copy) {
        Ok(()) => Ok(Outcome::Done),
        Err(error) if path_is_missing(&error) || error.kind() == io::ErrorKind::AlreadyExists => {
            Ok(Outcome::Changed)
        }
        Err(error) => Err(error.into()),
    }
}

pub async fn create_dir(root: &Path, key: &EntryKey) -> Result<Outcome, ApplyError> {
    let path = key_to_path(root, key)?;
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || create_directory(&root, &path))
        .await
        .map_err(io::Error::other)?
}

fn create_directory(root: &Path, path: &Path) -> Result<Outcome, ApplyError> {
    if !parents_are_directories(root, path)? {
        return Ok(Outcome::Changed);
    }
    match std::fs::create_dir(path) {
        Ok(()) => Ok(Outcome::Done),
        Err(error) if path_is_missing(&error) => Ok(Outcome::Changed),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if current_metadata(path)?.is_some_and(|metadata| metadata.is_dir()) {
                Ok(Outcome::Done)
            } else {
                Ok(Outcome::Changed)
            }
        }
        Err(error) => Err(error.into()),
    }
}

pub async fn remove_dir_if_empty(root: &Path, key: &EntryKey) -> Result<Outcome, ApplyError> {
    let path = key_to_path(root, key)?;
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || remove_empty_directory(&root, &path))
        .await
        .map_err(io::Error::other)?
}

fn remove_empty_directory(root: &Path, path: &Path) -> Result<Outcome, ApplyError> {
    if !parents_are_directories(root, path)? {
        return missing_parent_outcome(root, path);
    }
    let Some(metadata) = current_metadata(path)? else {
        return Ok(Outcome::Done);
    };
    if !metadata.is_dir() {
        return Ok(Outcome::Changed);
    }
    match std::fs::remove_dir(path) {
        Ok(()) => Ok(Outcome::Done),
        Err(error) if path_is_missing(&error) => Ok(Outcome::Done),
        Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(Outcome::Changed),
        Err(error) => Err(error.into()),
    }
}

fn key_to_path(root: &Path, key: &EntryKey) -> Result<PathBuf, ApplyError> {
    let mut path = root.to_owned();
    if !key.parent_dir.is_empty() {
        for component in key.parent_dir.split('/') {
            validate_component(component)?;
            path.push(component);
        }
    }
    validate_component(&key.name)?;
    path.push(&key.name);
    Ok(path)
}

fn validate_component(component: &str) -> Result<(), ApplyError> {
    let mut parts = Path::new(component).components();
    if component.is_empty()
        || component == "."
        || component == ".."
        || component.contains(['/', '\\', '\0'])
        || !matches!(parts.next(), Some(Component::Normal(_)))
        || parts.next().is_some()
    {
        return Err(ApplyError::InvalidKey(component.to_owned()));
    }
    Ok(())
}

fn parents_are_directories(root: &Path, path: &Path) -> io::Result<bool> {
    let Some(relative) = path.strip_prefix(root).ok().and_then(Path::parent) else {
        return Ok(false);
    };
    let mut parent = root.to_owned();
    if !current_metadata(&parent)?.is_some_and(|metadata| metadata.is_dir()) {
        return Ok(false);
    }
    for component in relative.components() {
        parent.push(component);
        if !current_metadata(&parent)?.is_some_and(|metadata| metadata.is_dir()) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn missing_parent_outcome(root: &Path, path: &Path) -> Result<Outcome, ApplyError> {
    // Do not inspect a descendant through a parent that became a link or a file.
    let relative = path.strip_prefix(root).map_err(io::Error::other)?;
    let mut parent = root.to_owned();
    for component in relative.components() {
        match current_metadata(&parent)? {
            None => return Ok(Outcome::Done),
            Some(metadata) if !metadata.is_dir() => return Ok(Outcome::Changed),
            Some(_) => parent.push(component),
        }
    }
    Ok(Outcome::Changed)
}

fn current_metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if path_is_missing(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn path_is_missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn matches_expected(metadata: Option<&Metadata>, expected: Expected) -> io::Result<bool> {
    let Some(metadata) = metadata else {
        return Ok(false);
    };
    Ok(metadata.is_file() && file_state(metadata)? == expected)
}

fn file_state(metadata: &Metadata) -> io::Result<Expected> {
    Ok(Expected {
        size: metadata.len(),
        mtime_ns: system_time_ns(metadata.modified()?),
    })
}

#[cfg(test)]
mod tests;
