//! Common primitive data models, path helpers, and object key conventions.

use serde::{Deserialize, Serialize};

use crate::names::is_valid_vault_id;

/// Object key for the lightweight remote vault directory index.
pub const VAULT_INDEX_KEY: &str = "vaults/index.json";

/// Algorithm tag constants for [`TaggedHash`].
pub mod hash_algo {
    /// `BLAKE3` 256-bit content hash algorithm tag.
    pub const BLAKE3: u8 = 1;
    /// `SHA-256` content hash algorithm tag.
    pub const SHA256: u8 = 2;
}

/// Self-describing content digest (`algo` tag + raw variable-length digest bytes).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TaggedHash {
    /// Hash algorithm tag (see [`hash_algo`]).
    pub algo: u8,
    /// Raw digest bytes produced by the algorithm.
    pub digest: Vec<u8>,
}

impl TaggedHash {
    /// Constructs a [`TaggedHash`] from an algorithm tag and raw digest bytes.
    pub fn new(algo: u8, digest: Vec<u8>) -> Self {
        Self { algo, digest }
    }

    /// Encodes as `[algo_tag (1B)][digest bytes...]` for compact `SQLite` BLOB storage.
    pub fn to_tagged_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + self.digest.len());
        out.push(self.algo);
        out.extend_from_slice(&self.digest);
        out
    }

    /// Decodes from `[algo_tag (1B)][digest bytes...]`.
    pub fn from_tagged_bytes(bytes: &[u8]) -> Option<Self> {
        let (&algo, digest) = bytes.split_first()?;
        if digest.is_empty() {
            return None;
        }
        Some(Self {
            algo,
            digest: digest.to_vec(),
        })
    }

    /// Lowercase hexadecimal representation of the raw digest bytes.
    pub fn hex_digest(&self) -> String {
        let mut out = String::with_capacity(self.digest.len() * 2);
        for byte in &self.digest {
            for nibble in [byte >> 4, byte & 0x0f] {
                // A nibble is always below 16, so this always yields a lowercase digit.
                if let Some(digit) = char::from_digit(u32::from(nibble), 16) {
                    out.push(digit);
                }
            }
        }
        out
    }

    /// Short hex prefix for UI display (up to 8 hex characters).
    pub fn short_hex(&self) -> String {
        let full = self.hex_digest();
        full.chars().take(8).collect()
    }
}

/// Logical entry identifier separated into `(parent_dir, name)` for `O(log N)` lookup
/// and `O(log N + k)` direct-child directory listing.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EntryKey {
    /// Vault-relative parent directory (`""` for vault root, `"2026/papers"` for nested).
    pub parent_dir: String,
    /// Direct child file or directory name (no `/` separator).
    pub name: String,
}

impl EntryKey {
    /// Creates an [`EntryKey`] from a vault-relative `parent_dir` and child `name`.
    pub fn new(parent_dir: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            parent_dir: parent_dir.into(),
            name: name.into(),
        }
    }

    /// Joins `parent_dir` and `name` back into a normalized forward-slash relative path.
    pub fn to_rel_path(&self) -> String {
        join_rel_path(&self.parent_dir, &self.name)
    }
}

/// Splits a normalized vault-relative path (`"a/b/c.txt"` or `"root.txt"`) into `(parent_dir, name)`.
///
/// Leading and trailing `/` characters are trimmed. Returns `None` if the resulting path is empty.
pub fn split_rel_path(rel_path: &str) -> Option<EntryKey> {
    let trimmed = rel_path.trim_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.rsplit_once('/') {
        Some((parent, name)) if !name.is_empty() => Some(EntryKey::new(parent, name)),
        Some(_) => None,
        None => Some(EntryKey::new("", trimmed)),
    }
}

/// Joins `parent_dir` and `name` into a vault-relative forward-slash path.
pub fn join_rel_path(parent_dir: &str, name: &str) -> String {
    if parent_dir.is_empty() {
        name.to_owned()
    } else {
        format!("{parent_dir}/{name}")
    }
}

/// Returns the canonical remote object key for a content blob:
/// `blobs/<algo_tag>/<prefix>/<hex_digest>`.
pub fn blob_object_key(hash: &TaggedHash) -> String {
    let hex = hash.hex_digest();
    let prefix = hex.get(..2).unwrap_or(hex.as_str());
    format!("blobs/{}/{prefix}/{hex}", hash.algo)
}

/// Parses a canonical remote blob key for a supported hash algorithm.
///
/// GC skips keys for which this returns `None`.
pub fn parse_blob_object_key(key: &str) -> Option<TaggedHash> {
    let mut components = key.strip_prefix("blobs/")?.split('/');
    let algo = components.next()?.parse::<u8>().ok()?;
    let prefix = components.next()?;
    let hex = components.next()?;
    if components.next().is_some()
        || !matches!(algo, hash_algo::BLAKE3 | hash_algo::SHA256)
        || hex.len() != 64
        || hex.get(..2)? != prefix
    {
        return None;
    }

    let (pairs, _) = hex.as_bytes().as_chunks::<2>();
    let mut digest = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let digits = std::str::from_utf8(pair).ok()?;
        digest.push(u8::from_str_radix(digits, 16).ok()?);
    }
    let parsed = TaggedHash::new(algo, digest);
    (blob_object_key(&parsed) == key).then_some(parsed)
}

/// Returns the canonical remote object key for a vault manifest:
/// `vaults/<vault_id>/manifest`.
pub fn manifest_object_key(vault_id: &str) -> String {
    format!("vaults/{vault_id}/manifest")
}

/// Borrows the vault ID from a canonical remote manifest key.
///
/// GC does not delete keys for which this returns `None`, including the reserved vault index.
pub fn parse_manifest_object_key(key: &str) -> Option<&str> {
    let (vault_id, suffix) = key.strip_prefix("vaults/")?.split_once('/')?;
    (suffix == "manifest" && is_valid_vault_id(vault_id)).then_some(vault_id)
}

/// Snapshot of a single file or directory used as input to the 3-way sync planner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeSnapshot {
    /// Vault-relative parent directory (`""` for the vault root).
    pub parent_dir: String,
    /// Direct child file or directory name.
    pub name: String,
    /// Whether the node is a directory.
    pub is_dir: bool,
    /// Content digest for files, or `None` for directories.
    pub content_hash: Option<TaggedHash>,
    /// File size in bytes (`0` for directories).
    pub size: u64,
    /// Last modification timestamp in Unix nanoseconds.
    pub mtime_ns: i64,
}

impl NodeSnapshot {
    /// Returns the owned [`EntryKey`] identifying this node.
    pub fn key(&self) -> EntryKey {
        EntryKey::new(self.parent_dir.clone(), self.name.clone())
    }
}

/// Active entry stored inside a remote [`VaultManifest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    /// Vault-relative parent directory (`""` for the vault root).
    pub parent_dir: String,
    /// Direct child file or directory name.
    pub name: String,
    /// Whether the entry is a directory.
    pub is_dir: bool,
    /// Content blob digest for files, or `None` for directories.
    pub blob_hash: Option<TaggedHash>,
    /// File size in bytes (`0` for directories).
    pub size: u64,
    /// Last modification timestamp in Unix nanoseconds.
    pub mtime_ns: i64,
}

impl ManifestEntry {
    /// Returns the borrowed `(parent_dir, name)` sort and lookup key.
    pub fn key_tuple(&self) -> (&str, &str) {
        (&self.parent_dir, &self.name)
    }
}

/// Soft-deleted entry kept in a vault's remote logical trash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashEntry {
    /// Vault-relative parent directory before deletion.
    pub original_parent: String,
    /// File name before deletion.
    pub original_name: String,
    /// Content blob digest of the deleted file.
    pub blob_hash: TaggedHash,
    /// File size in bytes.
    pub size: u64,
    /// Manifest commit timestamp when the entry was moved to trash, in Unix milliseconds.
    pub deleted_at_ms: i64,
}

/// Authoritative remote ledger for a single vault (`vaults/<vault_id>/manifest`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultManifest {
    /// Strictly increasing manifest commit timestamp in Unix milliseconds.
    pub updated_at_ms: i64,
    /// Name of the device that wrote this manifest revision.
    pub writer_device: String,
    /// Must remain sorted in ascending `(parent_dir, name)` order at codec boundaries.
    pub entries: Vec<ManifestEntry>,
    /// Soft-deleted file entries retained until GC expiration.
    pub trash: Vec<TrashEntry>,
}

impl VaultManifest {
    /// Sorts `entries` in ascending `(parent_dir, name)` order to enforce the manifest invariant.
    pub fn sort_entries(&mut self) {
        self.entries
            .sort_by(|a, b| a.key_tuple().cmp(&b.key_tuple()));
    }
}

/// Read-only view pairing a `vault_id` with its [`VaultManifest`] for cross-vault GC planning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaultManifestView {
    /// Identifier of the vault.
    pub vault_id: String,
    /// Decoded manifest snapshot for the vault.
    pub manifest: VaultManifest,
}

/// Per-entry synchronization status tracked in the local [`crate::index::StateIndex`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncStatus {
    /// Local entry matches the last synced Base state.
    Synced = 0,
    /// Local entry has pending changes not yet synced to remote.
    Dirty = 1,
    /// Entry experienced a sync conflict and produced a conflict copy.
    Conflict = 2,
    /// Entry cannot be synced due to a local path, name, or size restriction.
    Blocked = 3,
}

/// Full local entry state persisted in the local index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryRecord {
    /// Vault-relative parent directory (`""` for the vault root).
    pub parent_dir: String,
    /// Direct child file or directory name.
    pub name: String,
    /// Whether the entry is a directory.
    pub is_dir: bool,
    /// Content digest from the last completed sync (Base), or `None` for directories or unsynced entries.
    pub base_hash: Option<TaggedHash>,
    /// Most recently observed local content digest, or `None` when invalidated or for directories.
    pub local_hash: Option<TaggedHash>,
    /// File size in bytes (`0` for directories).
    pub size: u64,
    /// Last modification timestamp in Unix nanoseconds.
    pub mtime_ns: i64,
    /// Current synchronization status of the entry.
    pub status: SyncStatus,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_join_rel_path_roundtrip() {
        let root = split_rel_path("draft.pdf").expect("root file");
        assert_eq!(root, EntryKey::new("", "draft.pdf"));
        assert_eq!(root.to_rel_path(), "draft.pdf");

        let nested = split_rel_path("/2026/papers/draft.pdf").expect("nested file");
        assert_eq!(nested, EntryKey::new("2026/papers", "draft.pdf"));
        assert_eq!(nested.to_rel_path(), "2026/papers/draft.pdf");

        assert_eq!(split_rel_path(""), None);
        assert_eq!(split_rel_path("/"), None);
    }

    #[test]
    fn tagged_hash_roundtrip_and_blob_key() {
        let hash = TaggedHash::new(hash_algo::BLAKE3, vec![0xab, 0xcd, 0x01, 0x23]);
        let raw = hash.to_tagged_bytes();
        assert_eq!(raw, vec![1, 0xab, 0xcd, 0x01, 0x23]);
        assert_eq!(TaggedHash::from_tagged_bytes(&raw), Some(hash.clone()));
        assert_eq!(blob_object_key(&hash), "blobs/1/ab/abcd0123");
    }
}
