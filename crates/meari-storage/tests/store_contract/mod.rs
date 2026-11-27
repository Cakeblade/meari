//! Contract checks shared by every `ObjectStore` implementation
//! (docs/modules/storage/interface.md §2).
//!
//! Each check takes the store and a key prefix, so a real bucket can run it under a unique,
//! disposable prefix. Checks delete the keys they create when they finish.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use meari_core::storage::{
    ByteStream, ETag, HeadMeta, MAX_MANIFEST_BYTES, ObjectStore, StorageError, WriteCondition,
};
use tokio::io::{AsyncRead, AsyncReadExt as _, ReadBuf};
use tokio::sync::Barrier;

pub type CheckResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Multipart threshold and part size of the S3 adapter (docs/plans/M2.md E4).
pub const PART_BYTES: u64 = 8 * 1024 * 1024;

fn body(bytes: &[u8]) -> ByteStream {
    Box::pin(std::io::Cursor::new(bytes.to_vec()))
}

fn len(bytes: &[u8]) -> CheckResult<u64> {
    Ok(u64::try_from(bytes.len())?)
}

async fn put(
    store: &dyn ObjectStore,
    key: &str,
    bytes: &[u8],
    condition: WriteCondition,
) -> Result<ETag, StorageError> {
    let size =
        u64::try_from(bytes.len()).map_err(|error| StorageError::Other(error.to_string()))?;
    store.put_stream(key, body(bytes), size, condition).await
}

async fn read(store: &dyn ObjectStore, key: &str) -> CheckResult<(HeadMeta, Vec<u8>)> {
    let (meta, mut stream) = store.get_stream(key).await?;
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await?;
    Ok((meta, bytes))
}

async fn cleanup(store: &dyn ObjectStore, keys: &[String]) -> CheckResult {
    store.delete_batch(keys).await?;
    Ok(())
}

/// Hands out `prefix` and then fails, like a file that becomes unreadable mid-upload.
struct FailingReader {
    prefix: Vec<u8>,
}

impl AsyncRead for FailingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.prefix.is_empty() {
            return Poll::Ready(Err(std::io::Error::other("source became unreadable")));
        }
        let count = buf.remaining().min(self.prefix.len());
        let head: Vec<u8> = self.prefix.drain(..count).collect();
        buf.put_slice(&head);
        Poll::Ready(Ok(()))
    }
}

/// Produces `remaining` bytes of the pattern `offset % 251` without holding them in memory.
struct PatternReader {
    offset: u64,
    remaining: u64,
}

impl AsyncRead for PatternReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let room = u64::try_from(buf.remaining()).unwrap_or(u64::MAX);
        let count = room.min(self.remaining);
        let bytes = pattern_bytes(self.offset, count).map_err(std::io::Error::other)?;
        buf.put_slice(&bytes);
        self.offset += count;
        self.remaining -= count;
        Poll::Ready(Ok(()))
    }
}

/// `len` bytes of the pattern where the byte at absolute position `p` is `p % 251`.
fn pattern_bytes(offset: u64, len: u64) -> Result<Vec<u8>, std::num::TryFromIntError> {
    let start = usize::try_from(offset % 251)?;
    let len = usize::try_from(len)?;
    Ok((0..=250u8).cycle().skip(start).take(len).collect())
}

fn pattern(offset: u64, len: usize) -> CheckResult<Vec<u8>> {
    Ok(pattern_bytes(offset, u64::try_from(len)?)?)
}

/// Bytes written come back with one `ETag` shared by `PUT`, `HEAD`, and `GET`, and that
/// `ETag` is accepted by `IfMatch`. Missing keys are `None` for `head` and `NotFound` for `get`.
pub async fn written_bytes_come_back_with_their_etag(
    store: &dyn ObjectStore,
    prefix: &str,
) -> CheckResult {
    let key = format!("{prefix}/object");
    let etag = put(store, &key, b"hello", WriteCondition::Unconditional).await?;
    let expected = HeadMeta {
        etag: etag.clone(),
        size: 5,
    };
    assert_eq!(store.head(&key).await?, Some(expected.clone()));
    assert_eq!(read(store, &key).await?, (expected, b"hello".to_vec()));

    put(store, &key, b"hello again", WriteCondition::IfMatch(etag)).await?;
    assert_eq!(read(store, &key).await?.1, b"hello again");

    let missing = format!("{prefix}/missing");
    assert_eq!(store.head(&missing).await?, None);
    assert!(matches!(
        store.get_stream(&missing).await,
        Err(StorageError::NotFound)
    ));
    cleanup(store, &[key]).await
}

pub async fn if_not_exists_only_creates(store: &dyn ObjectStore, prefix: &str) -> CheckResult {
    let key = format!("{prefix}/created");
    put(store, &key, b"first", WriteCondition::IfNotExists).await?;
    assert!(matches!(
        put(store, &key, b"second", WriteCondition::IfNotExists).await,
        Err(StorageError::PreconditionFailed)
    ));
    assert_eq!(read(store, &key).await?.1, b"first");
    cleanup(store, &[key]).await
}

pub async fn if_match_requires_the_current_etag(
    store: &dyn ObjectStore,
    prefix: &str,
) -> CheckResult {
    let key = format!("{prefix}/versioned");
    let original = put(store, &key, b"v1", WriteCondition::Unconditional).await?;
    let updated = put(
        store,
        &key,
        b"v2",
        WriteCondition::IfMatch(original.clone()),
    )
    .await?;
    assert_ne!(original, updated, "different content, different etag");

    assert!(matches!(
        put(store, &key, b"v3", WriteCondition::IfMatch(original)).await,
        Err(StorageError::PreconditionFailed)
    ));
    let missing = format!("{prefix}/missing");
    assert!(matches!(
        put(
            store,
            &missing,
            b"v1",
            WriteCondition::IfMatch(updated.clone())
        )
        .await,
        Err(StorageError::PreconditionFailed)
    ));
    assert_eq!(store.head(&missing).await?, None);
    let (meta, bytes) = read(store, &key).await?;
    assert_eq!((meta.etag, bytes), (updated, b"v2".to_vec()));
    cleanup(store, &[key]).await
}

pub async fn delete_batch_removes_and_ignores_missing(
    store: &dyn ObjectStore,
    prefix: &str,
) -> CheckResult {
    let first = format!("{prefix}/first");
    let second = format!("{prefix}/second");
    put(store, &first, b"1", WriteCondition::Unconditional).await?;
    put(store, &second, b"2", WriteCondition::Unconditional).await?;
    store
        .delete_batch(&[first.clone(), format!("{prefix}/never-existed")])
        .await?;
    assert_eq!(store.head(&first).await?, None);
    assert!(store.head(&second).await?.is_some(), "only listed keys go");
    store.delete_batch(&[]).await?;
    cleanup(store, &[second]).await
}

/// A body that fails part-way stores nothing and leaves an existing object untouched
/// (commit only on a clean EOF, storage interface §2.4).
pub async fn failed_body_leaves_nothing(store: &dyn ObjectStore, prefix: &str) -> CheckResult {
    let fresh = format!("{prefix}/fresh");
    let failing = Box::pin(FailingReader {
        prefix: b"abc".to_vec(),
    });
    let result = store
        .put_stream(&fresh, failing, 10, WriteCondition::Unconditional)
        .await;
    assert!(result.is_err(), "fresh key: {result:?}");
    assert_eq!(store.head(&fresh).await?, None, "nothing stored");

    let existing = format!("{prefix}/existing");
    let etag = put(store, &existing, b"old", WriteCondition::Unconditional).await?;
    let failing = Box::pin(FailingReader {
        prefix: b"new".to_vec(),
    });
    let result = store
        .put_stream(&existing, failing, 10, WriteCondition::Unconditional)
        .await;
    assert!(result.is_err(), "existing key: {result:?}");
    let (meta, bytes) = read(store, &existing).await?;
    assert_eq!(
        (meta.etag, bytes),
        (etag, b"old".to_vec()),
        "old object kept"
    );
    cleanup(store, &[existing]).await
}

/// Above the multipart threshold, a body that fails part-way, ends early, or runs long
/// stores nothing: the upload is aborted instead of completed (storage interface §2.4).
pub async fn failed_large_body_leaves_nothing(
    store: &dyn ObjectStore,
    prefix: &str,
) -> CheckResult {
    let part = usize::try_from(PART_BYTES)?;
    let declared = 2 * PART_BYTES + 5;

    let failing = format!("{prefix}/failing");
    let reader = Box::pin(FailingReader {
        prefix: pattern(0, part + 1024)?,
    });
    let result = store
        .put_stream(&failing, reader, declared, WriteCondition::Unconditional)
        .await;
    assert!(result.is_err(), "failing body: {result:?}");
    assert_eq!(store.head(&failing).await?, None);

    let short = format!("{prefix}/short");
    let result = store
        .put_stream(
            &short,
            body(&pattern(0, part + 1)?),
            declared,
            WriteCondition::Unconditional,
        )
        .await;
    assert!(result.is_err(), "short body: {result:?}");
    assert_eq!(store.head(&short).await?, None);

    let long = format!("{prefix}/long");
    let result = store
        .put_stream(
            &long,
            body(&pattern(0, part + 2)?),
            PART_BYTES + 1,
            WriteCondition::Unconditional,
        )
        .await;
    assert!(result.is_err(), "long body: {result:?}");
    assert_eq!(store.head(&long).await?, None);
    Ok(())
}

/// A body shorter or longer than `content_len` stores nothing.
pub async fn content_length_mismatch_leaves_nothing(
    store: &dyn ObjectStore,
    prefix: &str,
) -> CheckResult {
    let short = format!("{prefix}/short");
    let result = store
        .put_stream(&short, body(b"short"), 10, WriteCondition::Unconditional)
        .await;
    assert!(result.is_err(), "short body: {result:?}");
    assert_eq!(store.head(&short).await?, None);

    let long = format!("{prefix}/long");
    let result = store
        .put_stream(
            &long,
            body(b"longer than said"),
            4,
            WriteCondition::Unconditional,
        )
        .await;
    assert!(result.is_err(), "long body: {result:?}");
    assert_eq!(store.head(&long).await?, None);
    Ok(())
}

/// Empty objects and sizes on both sides of the multipart threshold round-trip exactly.
pub async fn sizes_around_the_part_boundary_round_trip(
    store: &dyn ObjectStore,
    prefix: &str,
) -> CheckResult {
    let threshold = usize::try_from(PART_BYTES)?;
    let mut keys = Vec::new();
    for size in [0, 1, threshold, threshold + 1] {
        let key = format!("{prefix}/size-{size}");
        let bytes = pattern(0, size)?;
        let etag = put(store, &key, &bytes, WriteCondition::Unconditional).await?;
        let (meta, read_back) = read(store, &key).await?;
        assert_eq!(meta.size, len(&bytes)?, "size {size}");
        assert_eq!(meta.etag, etag, "size {size}");
        assert!(read_back == bytes, "size {size}: content differs");
        keys.push(key);
    }
    cleanup(store, &keys).await
}

/// Conditional writes are single `PUT`s capped at `MAX_MANIFEST_BYTES`; larger ones are
/// refused before anything is stored (storage interface §2.5).
pub async fn oversized_conditional_write_is_refused(
    store: &dyn ObjectStore,
    prefix: &str,
) -> CheckResult {
    let key = format!("{prefix}/oversized");
    let size = MAX_MANIFEST_BYTES + 1;
    let lazy = Box::pin(PatternReader {
        offset: 0,
        remaining: size,
    });
    let result = store
        .put_stream(&key, lazy, size, WriteCondition::IfNotExists)
        .await;
    assert!(matches!(result, Err(StorageError::Other(_))), "{result:?}");
    assert_eq!(store.head(&key).await?, None);
    Ok(())
}

/// Streams `size` bytes up and back without holding the object in memory.
pub async fn large_object_streams_both_ways(
    store: &dyn ObjectStore,
    prefix: &str,
    size: u64,
) -> CheckResult {
    let key = format!("{prefix}/large");
    let upload = Box::pin(PatternReader {
        offset: 0,
        remaining: size,
    });
    let etag = store
        .put_stream(&key, upload, size, WriteCondition::Unconditional)
        .await?;
    let (meta, mut stream) = store.get_stream(&key).await?;
    assert_eq!(meta, HeadMeta { etag, size });

    let mut offset = 0;
    let mut chunk = vec![0; 1024 * 1024];
    loop {
        let count = stream.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        let read_bytes = chunk.get(..count).ok_or("read past the buffer")?;
        assert!(
            read_bytes == pattern(offset, count)?.as_slice(),
            "content differs near byte {offset}"
        );
        offset += u64::try_from(count)?;
    }
    assert_eq!(offset, size, "streamed length");
    cleanup(store, &[key]).await
}

/// Several writers race with `IfMatch` on the same `ETag`. At most one wins, the rest get
/// `PreconditionFailed`, and the stored body is the winner's. Returns the winners.
pub async fn concurrent_conditional_writes_have_at_most_one_winner(
    store: Arc<dyn ObjectStore>,
    prefix: &str,
    writers: u8,
) -> CheckResult<Vec<u8>> {
    let key = format!("{prefix}/manifest");
    let base = put(store.as_ref(), &key, b"base", WriteCondition::Unconditional).await?;
    let barrier = Arc::new(Barrier::new(usize::from(writers)));

    let mut tasks = Vec::new();
    for writer in 0..writers {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let key = key.clone();
        let condition = WriteCondition::IfMatch(base.clone());
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            let result = put(store.as_ref(), &key, &[writer], condition).await;
            (writer, result)
        }));
    }

    let mut winners = Vec::new();
    for task in tasks {
        let (writer, result) = task.await?;
        match result {
            Ok(_) => winners.push(writer),
            Err(StorageError::PreconditionFailed) => {}
            Err(other) => return Err(format!("writer {writer}: unexpected error {other}").into()),
        }
    }
    assert!(winners.len() <= 1, "winners {winners:?}");
    let stored = read(store.as_ref(), &key).await?.1;
    if winners.is_empty() {
        assert_eq!(stored, b"base");
    } else {
        assert_eq!(stored, winners, "the stored body is the winner's");
    }
    cleanup(store.as_ref(), &[key]).await?;
    Ok(winners)
}
