//! Contract tests for `S3ObjectStore`
//! (docs/modules/storage/interface.md §2, docs/plans/M2.md M2-b).
//!
//! The offline tests always run. The tests against a real bucket are ignored; run them with
//! `cargo test -p meari-storage --test contract_s3_store -- --ignored` after setting
//! `MEARI_S3_TEST_ENDPOINT`, `MEARI_S3_TEST_BUCKET`, `MEARI_S3_TEST_ACCESS_KEY_ID` and
//! `MEARI_S3_TEST_SECRET_ACCESS_KEY` (optionally `MEARI_S3_TEST_REGION`, default `auto`, and
//! `MEARI_S3_TEST_ALLOW_HTTP=1` for a local `MinIO`). Every check writes under its own
//! `meari-contract/<check>/<millis>` prefix and deletes its keys when it finishes.

mod store_contract;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use meari_core::storage::{ObjectStore, StorageError};
use meari_storage::s3::{S3Config, S3ObjectStore, SecretString};
use store_contract::CheckResult;

const SECRET: &str = "very-secret-test-value";

fn offline_config(endpoint: &str, allow_http: bool) -> S3Config {
    S3Config {
        endpoint: endpoint.to_owned(),
        region: "auto".to_owned(),
        bucket: "meari-test".to_owned(),
        access_key_id: "test-key-id".to_owned(),
        secret_access_key: SecretString::new(SECRET.to_owned()),
        allow_http,
    }
}

fn env(name: &str) -> CheckResult<String> {
    std::env::var(name).map_err(|_| format!("set {name} to run the S3 contract tests").into())
}

fn live_store() -> CheckResult<Arc<dyn ObjectStore>> {
    let config = S3Config {
        endpoint: env("MEARI_S3_TEST_ENDPOINT")?,
        region: std::env::var("MEARI_S3_TEST_REGION").unwrap_or_else(|_| "auto".to_owned()),
        bucket: env("MEARI_S3_TEST_BUCKET")?,
        access_key_id: env("MEARI_S3_TEST_ACCESS_KEY_ID")?,
        secret_access_key: SecretString::new(env("MEARI_S3_TEST_SECRET_ACCESS_KEY")?),
        allow_http: std::env::var("MEARI_S3_TEST_ALLOW_HTTP").is_ok_and(|value| value == "1"),
    };
    Ok(Arc::new(S3ObjectStore::new(config)?))
}

fn prefix(check: &str) -> CheckResult<String> {
    let millis = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    Ok(format!("meari-contract/{check}/{millis}"))
}

#[test]
fn debug_output_never_shows_the_secret() {
    let config = offline_config("https://account.r2.cloudflarestorage.com", false);
    let shown = format!("{config:?}");
    assert!(!shown.contains(SECRET), "config debug: {shown}");

    let store = S3ObjectStore::new(config).expect("build without network");
    let shown = format!("{store:?}");
    assert!(!shown.contains(SECRET), "store debug: {shown}");
    assert!(
        !format!("{:?}", SecretString::new(SECRET.to_owned())).contains(SECRET),
        "secret debug"
    );
}

#[test]
fn plain_http_needs_loopback_or_an_explicit_opt_in() {
    for endpoint in [
        "https://account.r2.cloudflarestorage.com",
        "http://127.0.0.1:9000",
        "http://localhost:9000",
        "http://[::1]:9000",
    ] {
        let result = S3ObjectStore::new(offline_config(endpoint, false));
        assert!(result.is_ok(), "{endpoint}: {result:?}");
    }

    let result = S3ObjectStore::new(offline_config("http://storage.example.com", false));
    assert!(
        matches!(result, Err(StorageError::Other(_))),
        "plain HTTP to a remote host: {result:?}"
    );
    let result = S3ObjectStore::new(offline_config("http://storage.example.com", true));
    assert!(result.is_ok(), "explicit opt-in: {result:?}");

    let result = S3ObjectStore::new(offline_config("ftp://storage.example.com", true));
    assert!(
        matches!(result, Err(StorageError::Other(_))),
        "only http and https: {result:?}"
    );
}

#[tokio::test]
#[ignore = "needs MEARI_S3_TEST_* and network"]
async fn written_bytes_come_back_with_their_etag() {
    let store = live_store().expect("store");
    let prefix = prefix("written").expect("prefix");
    store_contract::written_bytes_come_back_with_their_etag(store.as_ref(), &prefix)
        .await
        .expect("contract");
}

#[tokio::test]
#[ignore = "needs MEARI_S3_TEST_* and network"]
async fn if_not_exists_only_creates() {
    let store = live_store().expect("store");
    let prefix = prefix("if-not-exists").expect("prefix");
    store_contract::if_not_exists_only_creates(store.as_ref(), &prefix)
        .await
        .expect("contract");
}

#[tokio::test]
#[ignore = "needs MEARI_S3_TEST_* and network"]
async fn if_match_requires_the_current_etag() {
    let store = live_store().expect("store");
    let prefix = prefix("if-match").expect("prefix");
    store_contract::if_match_requires_the_current_etag(store.as_ref(), &prefix)
        .await
        .expect("contract");
}

#[tokio::test]
#[ignore = "needs MEARI_S3_TEST_* and network"]
async fn delete_batch_removes_and_ignores_missing() {
    let store = live_store().expect("store");
    let prefix = prefix("delete").expect("prefix");
    store_contract::delete_batch_removes_and_ignores_missing(store.as_ref(), &prefix)
        .await
        .expect("contract");
}

#[tokio::test]
#[ignore = "needs MEARI_S3_TEST_* and network"]
async fn failed_body_leaves_nothing() {
    let store = live_store().expect("store");
    let prefix = prefix("failed-body").expect("prefix");
    store_contract::failed_body_leaves_nothing(store.as_ref(), &prefix)
        .await
        .expect("contract");
}

#[tokio::test]
#[ignore = "needs MEARI_S3_TEST_* and network"]
async fn failed_large_body_leaves_nothing() {
    let store = live_store().expect("store");
    let prefix = prefix("failed-large-body").expect("prefix");
    store_contract::failed_large_body_leaves_nothing(store.as_ref(), &prefix)
        .await
        .expect("contract");
}

#[tokio::test]
#[ignore = "needs MEARI_S3_TEST_* and network"]
async fn content_length_mismatch_leaves_nothing() {
    let store = live_store().expect("store");
    let prefix = prefix("length-mismatch").expect("prefix");
    store_contract::content_length_mismatch_leaves_nothing(store.as_ref(), &prefix)
        .await
        .expect("contract");
}

#[tokio::test]
#[ignore = "needs MEARI_S3_TEST_* and network"]
async fn sizes_around_the_part_boundary_round_trip() {
    let store = live_store().expect("store");
    let prefix = prefix("part-boundary").expect("prefix");
    store_contract::sizes_around_the_part_boundary_round_trip(store.as_ref(), &prefix)
        .await
        .expect("contract");
}

#[tokio::test]
#[ignore = "needs MEARI_S3_TEST_* and network"]
async fn oversized_conditional_write_is_refused() {
    let store = live_store().expect("store");
    let prefix = prefix("oversized").expect("prefix");
    store_contract::oversized_conditional_write_is_refused(store.as_ref(), &prefix)
        .await
        .expect("contract");
}

#[tokio::test]
#[ignore = "needs MEARI_S3_TEST_* and network"]
async fn large_object_streams_both_ways() {
    // 100 MiB + 3: twelve full parts and a short last part.
    let store = live_store().expect("store");
    let prefix = prefix("large").expect("prefix");
    store_contract::large_object_streams_both_ways(store.as_ref(), &prefix, 100 * 1024 * 1024 + 3)
        .await
        .expect("contract");
}

#[tokio::test]
#[ignore = "needs MEARI_S3_TEST_* and network"]
async fn writes_record_their_modification_time() {
    // R2 dates HEAD in whole seconds, so wait past the next one.
    let store = live_store().expect("store");
    let prefix = prefix("dated").expect("prefix");
    let wait = || std::thread::sleep(std::time::Duration::from_millis(2_100));
    store_contract::writes_record_their_modification_time(store.as_ref(), &prefix, &wait)
        .await
        .expect("contract");
}

#[tokio::test]
#[ignore = "needs MEARI_S3_TEST_* and network"]
async fn listing_matches_whole_segments() {
    let store = live_store().expect("store");
    let prefix = prefix("segments").expect("prefix");
    store_contract::listing_matches_whole_segments(store.as_ref(), &prefix)
        .await
        .expect("contract");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs MEARI_S3_TEST_* and network"]
async fn listing_and_deleting_go_past_a_thousand_keys() {
    // 1,005 keys: two listing pages and two DeleteObjects requests.
    let store = live_store().expect("store");
    let prefix = prefix("many").expect("prefix");
    store_contract::listing_and_deleting_go_past_a_thousand_keys(store, &prefix, 1_005)
        .await
        .expect("contract");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs MEARI_S3_TEST_* and network"]
async fn concurrent_conditional_writes_have_at_most_one_winner() {
    let store = live_store().expect("store");
    let prefix = prefix("concurrent").expect("prefix");
    let winners =
        store_contract::concurrent_conditional_writes_have_at_most_one_winner(store, &prefix, 4)
            .await
            .expect("contract");
    println!("winners: {winners:?}");
}
