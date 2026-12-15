//! Name-based cleanup of engine temporaries when disconnecting a vault.

use std::fs::{self, FileType};
use std::io;
use std::path::{Path, PathBuf};

use meari_core::daemon::{FilterContext, FilterDecision, PathFilter};
use meari_core::model::EntryKey;
use tokio_util::sync::CancellationToken;

use super::apply::remove_temporary_file;
use super::temporary::{is_engine_temporary_name, is_generated_temporary_name};

pub(crate) struct CleanupCancelled;

struct TemporaryCleanup<'a> {
    vault_id: &'a str,
    root: &'a Path,
    filter: &'a dyn PathFilter,
    cancel: &'a CancellationToken,
    removed: usize,
}

struct DirectoryEntry {
    path: PathBuf,
    name: String,
    kind: FileType,
}

struct PendingDirectory {
    parent_dir: String,
    entries: Vec<DirectoryEntry>,
}

/// Walks a vault by name while the caller holds its vault lock.
pub(crate) fn cleanup_vault_temporaries(
    vault_id: &str,
    root: &Path,
    filter: &dyn PathFilter,
    cancel: &CancellationToken,
) -> Result<(), CleanupCancelled> {
    let mut cleanup = TemporaryCleanup {
        vault_id,
        root,
        filter,
        cancel,
        removed: 0,
    };
    let result = cleanup.walk();
    if cleanup.removed > 0 {
        tracing::info!(
            vault_id,
            count = cleanup.removed,
            "removed leftover engine temporary files"
        );
    }
    result
}

impl TemporaryCleanup<'_> {
    fn walk(&mut self) -> Result<(), CleanupCancelled> {
        self.check_cancelled()?;
        match fs::symlink_metadata(self.root) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(..) => return Ok(()),
            Err(error) => {
                tracing::debug!(
                    vault_id = self.vault_id, path = %self.root.display(), %error,
                    "could not inspect vault root during temporary file cleanup"
                );
                return Ok(());
            }
        }
        let Some(entries) = self.read_entries(self.root) else {
            return Ok(());
        };
        let mut pending = vec![PendingDirectory {
            parent_dir: String::new(),
            entries,
        }];
        while let Some(directory) = pending.pop() {
            self.check_cancelled()?;
            for entry in directory.entries {
                if let Some(child) = self.visit_entry(&directory.parent_dir, &entry)? {
                    pending.push(child);
                }
            }
        }
        Ok(())
    }

    fn check_cancelled(&self) -> Result<(), CleanupCancelled> {
        if self.cancel.is_cancelled() {
            return Err(CleanupCancelled);
        }
        Ok(())
    }

    fn read_entries(&self, path: &Path) -> Option<Vec<DirectoryEntry>> {
        read_directory(path)
            .inspect_err(|error| {
                tracing::debug!(
                    vault_id = self.vault_id, path = %path.display(), %error,
                    "could not read directory during temporary file cleanup"
                );
            })
            .ok()
    }

    fn visit_entry(
        &mut self,
        parent_dir: &str,
        entry: &DirectoryEntry,
    ) -> Result<Option<PendingDirectory>, CleanupCancelled> {
        // On Windows, junctions are also classified as symlinks.
        if entry.kind.is_symlink() {
            return Ok(None);
        }
        if is_engine_temporary_name(&entry.name) {
            if entry.kind.is_file() && is_generated_temporary_name(&entry.name) {
                self.remove_file(&EntryKey::new(parent_dir, &entry.name));
            }
        } else if entry.kind.is_dir() {
            self.check_cancelled()?;
            return Ok(self.child_directory(parent_dir, entry));
        }
        Ok(None)
    }

    fn remove_file(&mut self, key: &EntryKey) {
        match remove_temporary_file(self.root, key) {
            Ok(true) => self.removed += 1,
            Ok(false) => {}
            Err(error) => {
                tracing::debug!(
                    vault_id = self.vault_id, key = %key.to_rel_path(), %error,
                    "could not remove leftover engine temporary file"
                );
            }
        }
    }

    fn child_directory(
        &self,
        parent_dir: &str,
        entry: &DirectoryEntry,
    ) -> Option<PendingDirectory> {
        if let FilterDecision::Ignore(..) = self.filter.evaluate(&FilterContext {
            vault_id: self.vault_id,
            parent_dir,
            name: &entry.name,
            is_dir: true,
            marker_files: &[],
        }) {
            return None;
        }
        let entries = self.read_entries(&entry.path)?;
        let marker_files: Vec<&str> = entries
            .iter()
            .filter(|entry| entry.kind.is_file() && !is_engine_temporary_name(&entry.name))
            .map(|entry| entry.name.as_str())
            .collect();
        if let FilterDecision::Ignore(..) = self.filter.evaluate(&FilterContext {
            vault_id: self.vault_id,
            parent_dir,
            name: &entry.name,
            is_dir: true,
            marker_files: &marker_files,
        }) {
            return None;
        }
        Some(PendingDirectory {
            parent_dir: EntryKey::new(parent_dir, &entry.name).to_rel_path(),
            entries,
        })
    }
}

fn read_directory(path: &Path) -> io::Result<Vec<DirectoryEntry>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        entries.push(DirectoryEntry {
            path: entry.path(),
            name,
            kind,
        });
    }
    Ok(entries)
}
