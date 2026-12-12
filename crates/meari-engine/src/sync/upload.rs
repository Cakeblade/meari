use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, ready};

use meari_core::model::{
    EntryKey, NodeSnapshot, TaggedHash, VaultManifest, blob_object_key, hash_algo,
};
use meari_core::policy::SyncPlan;
use meari_core::storage::WriteCondition;
use tokio::fs::{self, File};
use tokio::io::{AsyncRead, ReadBuf};

use crate::round::RoundError;

use super::transfer::{TransferKind, TransferPermits};
use super::{EngineError, SyncEngine, TransferLimits, transfer};

const VERIFY_CHUNK_BYTES: usize = 64 * 1024;

impl SyncEngine {
    pub(super) async fn upload_blobs(
        &self,
        vault_id: &str,
        root: &Path,
        plan: &SyncPlan,
        remote: &VaultManifest,
        limits: &TransferLimits,
    ) -> Result<(), EngineError> {
        let failed = &AtomicBool::new(false);
        let jobs = prepare_uploads(plan, remote)?;
        // The error drain only needs results from work already pulled from the queues.
        let queues = transfer::split_transfers(jobs, |(entry, _)| entry.size).map(|jobs| {
            jobs.into_iter()
                .take_while(|_| !failed.load(Ordering::Relaxed))
        });
        let uploads = transfer::run_transfers(
            queues,
            |(entry, hash)| async move {
                let permits = acquire_upload(limits, failed, entry.size).await;
                ((entry, hash), permits)
            },
            |((entry, hash), permits)| async move {
                let Some(_permits) = permits? else {
                    return Ok(());
                };
                self.upload_file(vault_id, root, entry, hash, failed).await
            },
        );
        transfer::finish_uploads(uploads, failed).await
    }

    async fn upload_file(
        &self,
        vault_id: &str,
        root: &Path,
        entry: &NodeSnapshot,
        hash: &TaggedHash,
        failed: &AtomicBool,
    ) -> Result<(), EngineError> {
        if failed.load(Ordering::Relaxed) {
            return Ok(());
        }
        let key = blob_object_key(hash);
        let entry_key = entry.key();
        let file = open_local_file(root, &entry_key).await?;
        if failed.load(Ordering::Relaxed) {
            return Ok(());
        }
        let changed = Arc::new(AtomicBool::new(false));
        let reader = VerifyingReader::new(file, hash, entry.size, Arc::clone(&changed))?;
        let result = self
            .store
            .put_stream(
                &key,
                Box::pin(reader),
                entry.size,
                WriteCondition::Unconditional,
            )
            .await;
        if changed.load(Ordering::Relaxed) {
            return Err(EngineError::FileChangedDuringUpload { key: entry_key });
        }
        result?;
        tracing::debug!(vault_id, key, bytes = entry.size, "blob uploaded");
        Ok(())
    }
}

fn prepare_uploads<'a>(
    plan: &'a SyncPlan,
    remote: &VaultManifest,
) -> Result<Vec<(&'a NodeSnapshot, &'a TaggedHash)>, RoundError> {
    let mut seen: BTreeSet<_> = remote
        .entries
        .iter()
        .filter(|entry| !entry.is_dir)
        .filter_map(|entry| entry.blob_hash.as_ref())
        .chain(remote.trash.iter().map(|entry| &entry.blob_hash))
        .collect();
    let mut jobs = Vec::new();
    for entry in plan
        .uploads
        .iter()
        .map(|op| &op.entry)
        .chain(plan.conflicts.iter().map(|op| &op.local_entry))
        .filter(|entry| !entry.is_dir)
    {
        let hash = entry
            .content_hash
            .as_ref()
            .ok_or_else(|| RoundError::MissingHash(entry.key()))?;
        if seen.insert(hash) {
            jobs.push((entry, hash));
        }
    }
    jobs.sort_unstable_by_key(|(entry, _)| (&entry.parent_dir, &entry.name));
    Ok(jobs)
}

async fn acquire_upload<'a>(
    limits: &'a TransferLimits,
    failed: &AtomicBool,
    size: u64,
) -> io::Result<Option<TransferPermits<'a>>> {
    if failed.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let permits = limits
        .acquire(size, TransferKind::Upload)
        .await
        .map_err(io::Error::other)?;
    Ok((!failed.load(Ordering::Relaxed)).then_some(permits))
}

async fn open_local_file(root: &Path, entry_key: &EntryKey) -> Result<File, EngineError> {
    let relative = entry_key.to_rel_path();
    let mut path = PathBuf::from(root);
    let mut components = Path::new(&relative).components().peekable();
    if components.peek().is_none() {
        return Err(invalid_upload_path().into());
    }
    require_local_type(&path, entry_key, true).await?;
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            return Err(invalid_upload_path().into());
        };
        path.push(name);
        require_local_type(&path, entry_key, components.peek().is_some()).await?;
    }
    File::open(path)
        .await
        .map_err(|error| local_open_error(error, entry_key))
}

fn invalid_upload_path() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "invalid local upload path")
}

async fn require_local_type(
    path: &Path,
    entry_key: &EntryKey,
    directory: bool,
) -> Result<(), EngineError> {
    let metadata = fs::symlink_metadata(path)
        .await
        .map_err(|error| local_open_error(error, entry_key))?;
    let expected_type = if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    };
    if !expected_type {
        return Err(EngineError::FileChangedDuringUpload {
            key: entry_key.clone(),
        });
    }
    Ok(())
}

fn local_open_error(error: io::Error, entry_key: &EntryKey) -> EngineError {
    if matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    ) {
        EngineError::FileChangedDuringUpload {
            key: entry_key.clone(),
        }
    } else {
        EngineError::Io(error)
    }
}

struct VerifyingReader<R> {
    inner: R,
    remaining: u64,
    expected_digest: Vec<u8>,
    hasher: blake3::Hasher,
    changed: Arc<AtomicBool>,
}

impl<R> VerifyingReader<R> {
    fn new(inner: R, hash: &TaggedHash, size: u64, changed: Arc<AtomicBool>) -> io::Result<Self> {
        // The digest tag fixes the streaming algorithm, independently of the scanner's hasher.
        if hash.algo != hash_algo::BLAKE3 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported upload hash algorithm",
            ));
        }
        Ok(Self {
            inner,
            remaining: size,
            expected_digest: hash.digest.clone(),
            hasher: blake3::Hasher::new(),
            changed,
        })
    }

    fn verify_digest(&self) -> io::Result<()> {
        if self.hasher.finalize().as_bytes().as_slice() == self.expected_digest {
            Ok(())
        } else {
            Err(self.changed_error("upload hash differs from the scanned hash"))
        }
    }

    fn changed_error(&self, message: &'static str) -> io::Error {
        self.changed.store(true, Ordering::Relaxed);
        io::Error::new(io::ErrorKind::InvalidData, message)
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for VerifyingReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let reader = self.get_mut();
        if output.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if reader.remaining == 0 {
            return reader.poll_end(context);
        }

        let limit = usize::try_from(reader.remaining)
            .unwrap_or(usize::MAX)
            .min(output.remaining())
            .min(VERIFY_CHUNK_BYTES);
        let mut chunk = ReadBuf::new(output.initialize_unfilled_to(limit));
        ready!(Pin::new(&mut reader.inner).poll_read(context, &mut chunk))?;
        let bytes = chunk.filled();
        if bytes.is_empty() {
            return Poll::Ready(Err(
                reader.changed_error("upload ended before the scanned size")
            ));
        }
        let len = bytes.len();
        reader.hasher.update(bytes);
        reader.remaining -= u64::try_from(len).map_err(io::Error::other)?;
        if reader.remaining == 0 {
            reader.verify_digest()?;
        }
        output.advance(len);
        Poll::Ready(Ok(()))
    }
}

impl<R: AsyncRead + Unpin> VerifyingReader<R> {
    fn poll_end(&mut self, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.verify_digest()?;
        // Storage only confirms a write after EOF, so check for data beyond the advertised size.
        let mut byte = [0];
        let mut probe = ReadBuf::new(&mut byte);
        ready!(Pin::new(&mut self.inner).poll_read(context, &mut probe))?;
        if !probe.filled().is_empty() {
            return Poll::Ready(Err(self.changed_error("upload exceeded the scanned size")));
        }
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncReadExt as _;

    use super::*;

    #[tokio::test]
    async fn upload_rejects_extra_bytes_after_a_valid_prefix() -> io::Result<()> {
        let hash = TaggedHash::new(hash_algo::BLAKE3, blake3::hash(b"old").as_bytes().to_vec());
        let changed = Arc::new(AtomicBool::new(false));
        let mut reader = VerifyingReader::new(b"older".as_slice(), &hash, 3, Arc::clone(&changed))?;
        let mut uploaded = Vec::new();
        let error = reader
            .read_to_end(&mut uploaded)
            .await
            .expect_err("trailing bytes");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(uploaded, b"old");
        assert!(changed.load(Ordering::Relaxed));
        Ok(())
    }
}
