//! Contract tests for `InMemoryObjectStore`
//! (docs/modules/storage/interface.md §2, docs/plans/M1.md D9).

use std::sync::Arc;

use meari_core::storage::{ByteStream, ETag, HeadMeta, ObjectStore, StorageError, WriteCondition};
use meari_storage::memory::InMemoryObjectStore;
use tokio::io::AsyncReadExt as _;
use tokio::sync::Barrier;

fn body(bytes: &[u8]) -> ByteStream {
    Box::pin(std::io::Cursor::new(bytes.to_vec()))
}

fn len(bytes: &[u8]) -> Result<u64, StorageError> {
    u64::try_from(bytes.len()).map_err(|error| StorageError::Other(error.to_string()))
}

async fn put(
    store: &InMemoryObjectStore,
    key: &str,
    bytes: &[u8],
    condition: WriteCondition,
) -> Result<ETag, StorageError> {
    store
        .put_stream(key, body(bytes), len(bytes)?, condition)
        .await
}

async fn read(store: &InMemoryObjectStore, key: &str) -> Result<(HeadMeta, Vec<u8>), StorageError> {
    let (meta, mut stream) = store.get_stream(key).await?;
    let mut bytes = Vec::new();
    stream
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| StorageError::Other(error.to_string()))?;
    Ok((meta, bytes))
}

#[tokio::test]
async fn written_bytes_come_back_with_their_etag() {
    let store = InMemoryObjectStore::new();
    let etag = put(&store, "k", b"hello", WriteCondition::Unconditional)
        .await
        .expect("put");

    let expected = HeadMeta {
        etag: etag.clone(),
        size: 5,
    };
    assert_eq!(store.head("k").await.expect("head"), Some(expected.clone()));
    assert_eq!(
        read(&store, "k").await.expect("get"),
        (expected, b"hello".to_vec())
    );

    assert_eq!(store.head("missing").await.expect("head"), None);
    assert!(matches!(
        store.get_stream("missing").await,
        Err(StorageError::NotFound)
    ));
}

#[tokio::test]
async fn every_write_gets_a_new_etag() {
    // ETags come from one store-wide counter: equal content and different keys still differ.
    let store = InMemoryObjectStore::new();
    let first = put(&store, "a", b"same", WriteCondition::Unconditional)
        .await
        .expect("put");
    let second = put(&store, "a", b"same", WriteCondition::Unconditional)
        .await
        .expect("put");
    let other_key = put(&store, "b", b"same", WriteCondition::Unconditional)
        .await
        .expect("put");
    assert_ne!(first, second);
    assert_ne!(first, other_key);
    assert_ne!(second, other_key);
}

#[tokio::test]
async fn if_not_exists_only_creates() {
    let store = InMemoryObjectStore::new();
    put(&store, "k", b"first", WriteCondition::IfNotExists)
        .await
        .expect("create");
    assert!(matches!(
        put(&store, "k", b"second", WriteCondition::IfNotExists).await,
        Err(StorageError::PreconditionFailed)
    ));
    assert_eq!(read(&store, "k").await.expect("get").1, b"first");
}

#[tokio::test]
async fn if_match_requires_the_current_etag() {
    let store = InMemoryObjectStore::new();
    let original = put(&store, "k", b"v1", WriteCondition::Unconditional)
        .await
        .expect("put");
    let updated = put(
        &store,
        "k",
        b"v2",
        WriteCondition::IfMatch(original.clone()),
    )
    .await
    .expect("update with the current etag");

    assert!(matches!(
        put(&store, "k", b"v3", WriteCondition::IfMatch(original)).await,
        Err(StorageError::PreconditionFailed)
    ));
    assert!(matches!(
        put(
            &store,
            "missing",
            b"v1",
            WriteCondition::IfMatch(updated.clone())
        )
        .await,
        Err(StorageError::PreconditionFailed)
    ));
    let (meta, bytes) = read(&store, "k").await.expect("get");
    assert_eq!((meta.etag, bytes), (updated, b"v2".to_vec()));
}

#[tokio::test]
async fn recreated_object_rejects_the_old_etag() {
    // ABA: a key deleted and written again must not accept an ETag from before the delete.
    let store = InMemoryObjectStore::new();
    let before = put(&store, "k", b"v1", WriteCondition::Unconditional)
        .await
        .expect("put");
    store
        .delete_batch(&["k".to_owned(), "never-existed".to_owned()])
        .await
        .expect("delete, missing keys are fine");
    assert_eq!(store.head("k").await.expect("head"), None);

    let after = put(&store, "k", b"v1", WriteCondition::Unconditional)
        .await
        .expect("put");
    assert_ne!(before, after);
    assert!(matches!(
        put(&store, "k", b"v2", WriteCondition::IfMatch(before)).await,
        Err(StorageError::PreconditionFailed)
    ));
}

#[tokio::test]
async fn content_length_mismatch_is_rejected() {
    let store = InMemoryObjectStore::new();
    assert!(matches!(
        store
            .put_stream("k", body(b"short"), 10, WriteCondition::Unconditional)
            .await,
        Err(StorageError::Other(_))
    ));
    assert_eq!(store.head("k").await.expect("head"), None, "nothing stored");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_if_match_writes_have_exactly_one_winner() {
    const WRITERS: u8 = 8;
    const ROUNDS: usize = 50;

    for round in 0..ROUNDS {
        let store = Arc::new(InMemoryObjectStore::new());
        let base = put(&store, "manifest", b"base", WriteCondition::Unconditional)
            .await
            .expect("put");
        let barrier = Arc::new(Barrier::new(usize::from(WRITERS)));

        let mut tasks = Vec::new();
        for writer in 0..WRITERS {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            let condition = WriteCondition::IfMatch(base.clone());
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                let result = put(&store, "manifest", &[writer], condition).await;
                (writer, result)
            }));
        }

        let mut winners = Vec::new();
        for task in tasks {
            let (writer, result) = task.await.expect("writer task");
            match result {
                Ok(_) => winners.push(writer),
                Err(StorageError::PreconditionFailed) => {}
                Err(other) => panic!("round {round}: unexpected error {other}"),
            }
        }
        assert_eq!(winners.len(), 1, "round {round}: winners {winners:?}");
        assert_eq!(
            read(&store, "manifest").await.expect("get").1,
            winners,
            "round {round}: the stored body is the winner's"
        );
    }
}
