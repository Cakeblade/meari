//! Contract tests for `InMemoryObjectStore`
//! (docs/modules/storage/interface.md §2, docs/plans/M1.md D9, docs/plans/M2.md M2-b).
//!
//! The shared checks in `store_contract` run here against the in-memory store; the S3 adapter
//! runs the same checks in `contract_s3_store.rs`.

mod store_contract;

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use meari_core::storage::{ByteStream, ETag, ObjectStore, StorageError, WriteCondition};
use meari_storage::memory::InMemoryObjectStore;

const PREFIX: &str = "contract";

/// A store dated by a hand-moved clock (Unix ms), and the clock.
fn clocked(start_ms: i64) -> (InMemoryObjectStore, Arc<AtomicI64>) {
    let clock = Arc::new(AtomicI64::new(start_ms));
    let reading = Arc::clone(&clock);
    let store = InMemoryObjectStore::with_clock(Arc::new(move || reading.load(Ordering::SeqCst)));
    (store, clock)
}

fn body(bytes: &[u8]) -> ByteStream {
    Box::pin(std::io::Cursor::new(bytes.to_vec()))
}

async fn put(
    store: &InMemoryObjectStore,
    key: &str,
    bytes: &[u8],
    condition: WriteCondition,
) -> Result<ETag, StorageError> {
    let size =
        u64::try_from(bytes.len()).map_err(|error| StorageError::Other(error.to_string()))?;
    store.put_stream(key, body(bytes), size, condition).await
}

#[tokio::test]
async fn written_bytes_come_back_with_their_etag() {
    let store = InMemoryObjectStore::new();
    store_contract::written_bytes_come_back_with_their_etag(&store, PREFIX)
        .await
        .expect("contract");
}

#[tokio::test]
async fn if_not_exists_only_creates() {
    let store = InMemoryObjectStore::new();
    store_contract::if_not_exists_only_creates(&store, PREFIX)
        .await
        .expect("contract");
}

#[tokio::test]
async fn if_match_requires_the_current_etag() {
    let store = InMemoryObjectStore::new();
    store_contract::if_match_requires_the_current_etag(&store, PREFIX)
        .await
        .expect("contract");
}

#[tokio::test]
async fn delete_batch_removes_and_ignores_missing() {
    let store = InMemoryObjectStore::new();
    store_contract::delete_batch_removes_and_ignores_missing(&store, PREFIX)
        .await
        .expect("contract");
}

#[tokio::test]
async fn failed_body_leaves_nothing() {
    let store = InMemoryObjectStore::new();
    store_contract::failed_body_leaves_nothing(&store, PREFIX)
        .await
        .expect("contract");
}

#[tokio::test]
async fn failed_large_body_leaves_nothing() {
    let store = InMemoryObjectStore::new();
    store_contract::failed_large_body_leaves_nothing(&store, PREFIX)
        .await
        .expect("contract");
}

#[tokio::test]
async fn content_length_mismatch_leaves_nothing() {
    let store = InMemoryObjectStore::new();
    store_contract::content_length_mismatch_leaves_nothing(&store, PREFIX)
        .await
        .expect("contract");
}

#[tokio::test]
async fn sizes_around_the_part_boundary_round_trip() {
    let store = InMemoryObjectStore::new();
    store_contract::sizes_around_the_part_boundary_round_trip(&store, PREFIX)
        .await
        .expect("contract");
}

#[tokio::test]
async fn oversized_conditional_write_is_refused() {
    let store = InMemoryObjectStore::new();
    store_contract::oversized_conditional_write_is_refused(&store, PREFIX)
        .await
        .expect("contract");
}

#[tokio::test]
async fn large_object_streams_both_ways() {
    // Small here; the S3 run uses a 100 MiB object.
    let store = InMemoryObjectStore::new();
    store_contract::large_object_streams_both_ways(&store, PREFIX, 3 * 1024 * 1024 + 7)
        .await
        .expect("contract");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_if_match_writes_have_exactly_one_winner() {
    // The in-memory store is stricter than the shared contract: exactly one writer wins.
    for round in 0..50 {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemoryObjectStore::new());
        let winners =
            store_contract::concurrent_conditional_writes_have_at_most_one_winner(store, PREFIX, 8)
                .await
                .expect("contract");
        assert_eq!(winners.len(), 1, "round {round}: winners {winners:?}");
    }
}

#[tokio::test]
async fn writes_record_their_modification_time() {
    let (store, clock) = clocked(1_765_500_000_000);
    let wait = || {
        clock.fetch_add(2_000, Ordering::SeqCst);
    };
    store_contract::writes_record_their_modification_time(&store, PREFIX, &wait)
        .await
        .expect("contract");
}

#[tokio::test]
async fn listing_matches_whole_segments() {
    let store = InMemoryObjectStore::new();
    store_contract::listing_matches_whole_segments(&store, PREFIX)
        .await
        .expect("contract");
}

#[tokio::test]
async fn listing_and_deleting_go_past_a_thousand_keys() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemoryObjectStore::new());
    store_contract::listing_and_deleting_go_past_a_thousand_keys(store, PREFIX, 1_005)
        .await
        .expect("contract");
}

// The checks below are properties of the in-memory store only.

#[tokio::test]
async fn the_injected_clock_dates_every_write() {
    // Exact dates here; a clock at or below zero reads as undated on `head` (storage §2.7),
    // which lets GC tests build objects GC must never delete.
    let (store, clock) = clocked(1_765_500_000_123);
    put(&store, "dir/a", b"one", WriteCondition::Unconditional)
        .await
        .expect("put");
    let head = store.head("dir/a").await.expect("head").expect("present");
    assert_eq!(head.last_modified_ms, Some(1_765_500_000_123));
    let listed = store.list("dir/").await.expect("list");
    assert_eq!(
        listed
            .iter()
            .map(|object| (object.key.as_str(), object.size, object.last_modified_ms))
            .collect::<Vec<_>>(),
        [("dir/a", 3, 1_765_500_000_123)]
    );
    let (meta, _) = store.get_stream("dir/a").await.expect("get");
    assert_eq!(meta, head, "get agrees with head");

    clock.store(0, Ordering::SeqCst);
    put(&store, "dir/b", b"two", WriteCondition::Unconditional)
        .await
        .expect("put");
    let undated = store.head("dir/b").await.expect("head").expect("present");
    assert_eq!(
        undated.last_modified_ms, None,
        "a date at or below zero is unknown"
    );
    let listed = store.list("dir/").await.expect("list");
    assert_eq!(
        listed
            .iter()
            .map(|object| (object.key.as_str(), object.last_modified_ms))
            .collect::<Vec<_>>(),
        [("dir/a", 1_765_500_000_123), ("dir/b", 0)],
        "listings keep the raw date"
    );
}

#[tokio::test]
async fn the_system_clock_dates_writes_by_default() {
    let now = || -> i64 {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("after 1970");
        i64::try_from(elapsed.as_millis()).expect("fits")
    };
    let store = InMemoryObjectStore::new();
    let before = now();
    put(&store, "k", b"v", WriteCondition::Unconditional)
        .await
        .expect("put");
    let after = now();
    let dated = store
        .head("k")
        .await
        .expect("head")
        .expect("present")
        .last_modified_ms
        .expect("dated");
    assert!(
        (before..=after).contains(&dated),
        "{before} <= {dated} <= {after}"
    );
}

#[tokio::test]
async fn listing_the_empty_prefix_returns_everything() {
    let store = InMemoryObjectStore::new();
    for key in ["z", "a/b/c", "a/b", "gc/lease"] {
        put(&store, key, b"x", WriteCondition::Unconditional)
            .await
            .expect("put");
    }
    let keys: Vec<String> = store
        .list("")
        .await
        .expect("list")
        .into_iter()
        .map(|object| object.key)
        .collect();
    assert_eq!(keys, ["a/b", "a/b/c", "gc/lease", "z"]);
}

// The two checks below are properties of the in-memory store only. R2 and S3 derive the
// ETag of a single PUT from the content (MD5), so equal content gives an equal ETag there
// (storage interface §2.3).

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
