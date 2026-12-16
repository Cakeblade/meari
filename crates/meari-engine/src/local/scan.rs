//! Local vault scanning with hash reuse and explicit exclusions.

use meari_core::daemon::{ContentHasher, FilterContext, FilterDecision, IgnoreReason, PathFilter};
use meari_core::model::{EntryKey, EntryRecord, NodeSnapshot, TaggedHash, join_rel_path};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::Metadata;
use std::io;
use std::path::{Path, PathBuf};
use thiserror::Error;

use super::system_time_ns;
use super::temporary::is_engine_temporary_name;

/// Inputs required to scan a local vault directory tree.
pub struct ScanInput<'a> {
    /// Identifier of the vault being scanned.
    pub vault_id: &'a str,
    /// Local filesystem root path of the vault.
    pub root: &'a Path,
    /// Previously indexed entries used to reuse hashes when size and mtime match.
    pub previous: &'a [EntryRecord],
    /// Vault path filter used to exclude ignored or temporary entries.
    pub filter: &'a dyn PathFilter,
    /// Streaming content hasher used for new or modified files.
    pub hasher: &'a dyn ContentHasher,
}

impl std::fmt::Debug for ScanInput<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScanInput")
            .field("vault_id", &self.vault_id)
            .field("root", &self.root)
            .field("previous_entries", &self.previous.len())
            .finish_non_exhaustive()
    }
}

/// Result of scanning a local vault directory tree.
#[derive(Debug, Default)]
pub struct ScanResult {
    /// Active files and directories discovered in key order.
    pub entries: Vec<NodeSnapshot>,
    /// Entries or subtrees excluded during the scan.
    pub excluded: Vec<ExcludedEntry>,
    /// Relative paths with non-UTF-8 names that cannot be represented in manifests.
    pub unrepresentable: Vec<String>,
}

/// An entry or subtree skipped during local scanning along with its [`ExcludeReason`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExcludedEntry {
    /// Relative key of the excluded entry.
    pub key: EntryKey,
    /// Why the entry was excluded.
    pub reason: ExcludeReason,
}

/// Reason a local filesystem entry was excluded during scanning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExcludeReason {
    /// Matched a built-in or user-defined exclusion filter.
    Filtered(IgnoreReason),
    /// The entry is a symbolic link.
    Symlink,
    /// Reading the directory failed, so its contents are treated as unknown rather than deleted.
    UnreadableDir,
    /// The entry is a leftover Meari staging temporary file.
    EngineTemporary,
}

/// Errors returned when local vault scanning cannot proceed.
#[derive(Debug, Error)]
pub enum ScanError {
    /// The configured vault root does not exist or is not a directory.
    #[error("vault root is missing or is not a directory: {0}")]
    RootMissing(String),
    /// Reading the vault root or a subdirectory failed with an I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

struct DirectoryEntry {
    path: PathBuf,
    name: OsString,
    metadata: Metadata,
}

struct PendingDirectory {
    parent_dir: String,
    entries: Vec<DirectoryEntry>,
}

/// Scans a vault without treating unreadable files or excluded subtrees as deletions.
pub async fn scan_vault(input: ScanInput<'_>) -> Result<ScanResult, ScanError> {
    check_root(input.root).await?;
    let mut result = walk_vault(&input).await?;
    result.entries.sort_by_cached_key(NodeSnapshot::key);
    result
        .excluded
        .sort_by(|left, right| left.key.cmp(&right.key));
    result.unrepresentable.sort();
    Ok(result)
}

async fn check_root(root: &Path) -> Result<(), ScanError> {
    match tokio::fs::metadata(root).await {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(ScanError::RootMissing(root.to_string_lossy().into_owned())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(ScanError::RootMissing(root.to_string_lossy().into_owned()))
        }
        Err(error) => Err(error.into()),
    }
}

async fn walk_vault(input: &ScanInput<'_>) -> Result<ScanResult, ScanError> {
    let previous: HashMap<EntryKey, &EntryRecord> = input
        .previous
        .iter()
        .map(|entry| (EntryKey::new(&entry.parent_dir, &entry.name), entry))
        .collect();
    let mut pending = vec![PendingDirectory {
        parent_dir: String::new(),
        entries: read_directory(input.root).await?,
    }];
    let mut result = ScanResult::default();
    while let Some(directory) = pending.pop() {
        for entry in directory.entries {
            if let Some(child) =
                scan_entry(input, &previous, &directory.parent_dir, entry, &mut result).await?
            {
                pending.push(child);
            }
        }
    }
    Ok(result)
}

async fn read_directory(path: &Path) -> io::Result<Vec<DirectoryEntry>> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            // Directory-entry metadata does not follow links and uses cached data on Windows,
            // so files held with exclusive sharing can still be represented in the scan.
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                // Removed between listing and stat: it is really gone, so it is not listed.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            entries.push(DirectoryEntry {
                path: entry.path(),
                name: entry.file_name(),
                metadata,
            });
        }
        Ok(entries)
    })
    .await
    .map_err(io::Error::other)?
}

async fn scan_entry(
    input: &ScanInput<'_>,
    previous: &HashMap<EntryKey, &EntryRecord>,
    parent_dir: &str,
    entry: DirectoryEntry,
    result: &mut ScanResult,
) -> Result<Option<PendingDirectory>, ScanError> {
    let Some(name) = entry.name.to_str() else {
        result
            .unrepresentable
            .push(join_rel_path(parent_dir, &entry.name.to_string_lossy()));
        return Ok(None);
    };
    let key = EntryKey::new(parent_dir, name);
    // On Windows, the standard library also classifies junctions as symlinks.
    if entry.metadata.file_type().is_symlink() {
        result.excluded.push(ExcludedEntry {
            key,
            reason: ExcludeReason::Symlink,
        });
    } else if is_engine_temporary_name(name) {
        result.excluded.push(ExcludedEntry {
            key,
            reason: ExcludeReason::EngineTemporary,
        });
    } else if entry.metadata.is_dir() {
        return Ok(scan_directory(input, key, &entry.path, result).await);
    } else if entry.metadata.is_file() {
        match input.filter.evaluate(&FilterContext {
            vault_id: input.vault_id,
            parent_dir,
            name,
            is_dir: false,
            marker_files: &[],
        }) {
            FilterDecision::Allow => result.entries.push(
                file_snapshot(input.hasher, previous, key, &entry.path, &entry.metadata).await?,
            ),
            FilterDecision::Ignore(reason) => result.excluded.push(ExcludedEntry {
                key,
                reason: ExcludeReason::Filtered(reason),
            }),
        }
    }
    // FIFOs, sockets, and device nodes are skipped on purpose: opening one can block, and
    // they cannot be synchronized as file content.
    Ok(None)
}

async fn scan_directory(
    input: &ScanInput<'_>,
    key: EntryKey,
    path: &Path,
    result: &mut ScanResult,
) -> Option<PendingDirectory> {
    if let FilterDecision::Ignore(reason) = input.filter.evaluate(&FilterContext {
        vault_id: input.vault_id,
        parent_dir: &key.parent_dir,
        name: &key.name,
        is_dir: true,
        marker_files: &[],
    }) {
        result.excluded.push(ExcludedEntry {
            key,
            reason: ExcludeReason::Filtered(reason),
        });
        return None;
    }
    let Ok(entries) = read_directory(path).await else {
        result.excluded.push(ExcludedEntry {
            key,
            reason: ExcludeReason::UnreadableDir,
        });
        return None;
    };
    let marker_files: Vec<&str> = entries
        .iter()
        .filter(|entry| entry.metadata.is_file())
        .filter_map(|entry| entry.name.to_str())
        .filter(|name| !is_engine_temporary_name(name))
        .collect();
    if let FilterDecision::Ignore(reason) = input.filter.evaluate(&FilterContext {
        vault_id: input.vault_id,
        parent_dir: &key.parent_dir,
        name: &key.name,
        is_dir: true,
        marker_files: &marker_files,
    }) {
        result.excluded.push(ExcludedEntry {
            key,
            reason: ExcludeReason::Filtered(reason),
        });
        return None;
    }
    let parent_dir = key.to_rel_path();
    result.entries.push(NodeSnapshot {
        parent_dir: key.parent_dir,
        name: key.name,
        is_dir: true,
        content_hash: None,
        size: 0,
        mtime_ns: 0,
    });
    Some(PendingDirectory {
        parent_dir,
        entries,
    })
}

async fn file_snapshot(
    hasher: &dyn ContentHasher,
    previous: &HashMap<EntryKey, &EntryRecord>,
    key: EntryKey,
    path: &Path,
    metadata: &Metadata,
) -> Result<NodeSnapshot, ScanError> {
    let size = metadata.len();
    let mtime_ns = system_time_ns(metadata.modified()?);
    let content_hash = match reusable_hash(previous.get(&key).copied(), size, mtime_ns) {
        Some(hash) => Some(hash.clone()),
        None => hash_file(hasher, path, size, mtime_ns).await,
    };
    Ok(NodeSnapshot {
        parent_dir: key.parent_dir,
        name: key.name,
        is_dir: false,
        content_hash,
        size,
        mtime_ns,
    })
}

fn reusable_hash(previous: Option<&EntryRecord>, size: u64, mtime_ns: i64) -> Option<&TaggedHash> {
    let previous = previous?;
    if previous.is_dir || previous.size != size || previous.mtime_ns != mtime_ns {
        return None;
    }
    previous.local_hash.as_ref()
}

async fn hash_file(
    hasher: &dyn ContentHasher,
    path: &Path,
    size: u64,
    mtime_ns: i64,
) -> Option<TaggedHash> {
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let output = hasher.hash_stream(&mut file).await.ok()?;
    let metadata = tokio::fs::symlink_metadata(path).await.ok()?;
    // The bytes actually hashed must match the listed size; otherwise the snapshot would pair
    // a size with a hash of different content (e.g. a stale cached size on Windows).
    if output.total_bytes != size
        || !metadata.is_file()
        || metadata.len() != size
        || system_time_ns(metadata.modified().ok()?) != mtime_ns
    {
        return None;
    }
    Some(output.hash)
}

#[cfg(test)]
mod tests;
