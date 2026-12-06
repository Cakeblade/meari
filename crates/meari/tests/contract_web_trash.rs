//! Contract tests for the trash over the JSON API (docs/modules/frontend/interface.md §6③ 휴지통
//! 목록, §6④ 휴지통 복원, §2① 종료; docs/modules/daemon/interface.md §6 "HTTP 계층과 조립";
//! docs/plans/M4.md "M4-c 설계", c-03). Manifests and blobs are written straight into the store;
//! the store holds or fails chosen requests. Most requests go straight into the router
//! (`oneshot`); the shutdown tests serve a real loopback port through `serve_until_stopped`.
//! Everything runs on real time.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other HTTP layer tests share this setup")]
mod web_support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use meari::web::serve_until_stopped;
use meari_core::api::{
    ApiErrorCode, RestoreItemResult, RestoreItemStatus, RestoreTrashResponse, TOKEN_HEADER,
    TrashItemDto, TrashItemRef, TrashListResponse,
};
use meari_core::index::StateIndex as _;
use meari_core::model::{ManifestEntry, TaggedHash, VaultManifest, join_rel_path};
use meari_engine::daemon::runtime::{RuntimeConfig, run_daemon_with_lock};
use meari_engine::daemon::schedule::SchedulerConfig;
use meari_engine::lock::{LOCK_WAIT, lock_daemon};
use serde_json::json;
use tokio::task::JoinHandle;
use tower::ServiceExt as _;

use web_support::{
    Failure, HOST, Point, RawResponse, TOKEN, TestResult, WAIT, Web, api, api_json, eventually,
    expect_error, expect_json, hash_of, listen, other_remote, raw, request, trash_manifest,
    trashed, with_body,
};

// ---------------------------------------------------------------------------------------------
// Setup

/// Vault `papers` whose manifest holds this trash (sorted newest first: `d.txt`, `b.pdf`,
/// `c.pdf`, `a.pdf`; 1,000 bytes in all).
async fn listed_trash() -> TestResult<Web> {
    let web = Web::start()?;
    web.vault("papers")?;
    web.put_manifest(
        "papers",
        &trash_manifest(vec![
            trashed("2026", "a.pdf", &hash_of(0x11), 100, 5_000),
            trashed("2026/papers", "b.pdf", &hash_of(0x22), 200, 7_000),
            trashed("20261", "c.pdf", &hash_of(0x33), 300, 6_000),
            trashed("", "d.txt", &hash_of(0x44), 400, 7_000),
        ]),
    )
    .await?;
    Ok(web)
}

fn item(parent: &str, name: &str, hash_short: &str, size: u64, deleted_at_ms: i64) -> TrashItemDto {
    TrashItemDto {
        original_parent: parent.to_owned(),
        original_name: name.to_owned(),
        hash_short: hash_short.to_owned(),
        size,
        deleted_at_ms,
    }
}

async fn trash_list(web: &Web, query: &str) -> TestResult<TrashListResponse> {
    expect_json(
        web.get(&format!("/api/v1/vaults/papers/trash{query}"))
            .await?,
        StatusCode::OK,
    )
    .await
}

fn reference(parent: &str, name: &str, deleted_at_ms: i64) -> TrashItemRef {
    TrashItemRef {
        original_parent: parent.to_owned(),
        original_name: name.to_owned(),
        deleted_at_ms,
    }
}

fn restore_body(items: &[TrashItemRef]) -> serde_json::Value {
    json!({ "items": items })
}

const RESTORE_URI: &str = "/api/v1/vaults/papers/trash/restore";

/// Vault `papers` whose trash holds `2026/old.pdf` (deleted at 5,000) with its blob.
async fn one_restorable() -> TestResult<(Web, TaggedHash)> {
    let web = Web::start()?;
    web.vault("papers")?;
    let hash = web.put_blob(b"old content").await?;
    web.put_manifest(
        "papers",
        &trash_manifest(vec![trashed("2026", "old.pdf", &hash, 11, 5_000)]),
    )
    .await?;
    Ok((web, hash))
}

fn old_pdf() -> TrashItemRef {
    reference("2026", "old.pdf", 5_000)
}

/// The vault-relative paths of the manifest's files.
async fn manifest_files(web: &Web) -> TestResult<Vec<String>> {
    let manifest = web.manifest("papers").await?.ok_or("no manifest")?;
    Ok(manifest
        .entries
        .iter()
        .filter(|entry| !entry.is_dir)
        .map(|entry| join_rel_path(&entry.parent_dir, &entry.name))
        .collect())
}

fn manifest_file(parent: &str, name: &str, hash: &TaggedHash, size: u64) -> ManifestEntry {
    ManifestEntry {
        parent_dir: parent.to_owned(),
        name: name.to_owned(),
        is_dir: false,
        blob_hash: Some(hash.clone()),
        size,
        mtime_ns: 1_000_000,
    }
}

fn manifest_folder(parent: &str, name: &str) -> ManifestEntry {
    ManifestEntry {
        parent_dir: parent.to_owned(),
        name: name.to_owned(),
        is_dir: true,
        blob_hash: None,
        size: 0,
        mtime_ns: 1_000_000,
    }
}

// ---------------------------------------------------------------------------------------------
// Listing (frontend §6③)

#[tokio::test]
async fn the_trash_lists_newest_first_with_totals() -> TestResult {
    let web = listed_trash().await?;
    assert_eq!(
        trash_list(&web, "").await?,
        TrashListResponse {
            vault_id: "papers".to_owned(),
            dir: String::new(),
            total_count: 4,
            total_bytes: 1_000,
            matched_count: 4,
            items: vec![
                item("", "d.txt", "44444444", 400, 7_000),
                item("2026/papers", "b.pdf", "22222222", 200, 7_000),
                item("20261", "c.pdf", "33333333", 300, 6_000),
                item("2026", "a.pdf", "11111111", 100, 5_000),
            ],
        },
        "deleted_at_ms descending, then original_parent and name ascending"
    );
    Ok(())
}

#[tokio::test]
async fn dir_filters_by_whole_components() -> TestResult {
    let web = listed_trash().await?;
    let filtered = trash_list(&web, "?dir=2026").await?;
    assert_eq!(filtered.dir, "2026");
    assert_eq!(filtered.total_count, 4, "totals cover the whole trash");
    assert_eq!(filtered.total_bytes, 1_000);
    assert_eq!(filtered.matched_count, 2, "20261 is not under 2026");
    assert_eq!(
        filtered.items,
        vec![
            item("2026/papers", "b.pdf", "22222222", 200, 7_000),
            item("2026", "a.pdf", "11111111", 100, 5_000),
        ]
    );
    let nested = trash_list(&web, "?dir=2026/papers").await?;
    assert_eq!(nested.matched_count, 1);
    let none = trash_list(&web, "?dir=2026/pap").await?;
    assert_eq!(none.matched_count, 0);
    assert!(none.items.is_empty(), "nothing is listed");
    assert_eq!(trash_list(&web, "?dir=").await?.matched_count, 4);
    Ok(())
}

#[tokio::test]
async fn limit_cuts_the_items_but_not_the_counts() -> TestResult {
    let web = listed_trash().await?;
    let one = trash_list(&web, "?limit=1").await?;
    assert_eq!(one.items.len(), 1);
    assert_eq!(one.matched_count, 4);
    let raised = trash_list(&web, "?limit=0").await?;
    assert_eq!(raised.items.len(), 1, "limit 0 becomes 1");
    Ok(())
}

#[tokio::test]
async fn the_default_limit_is_200_and_the_cap_is_1000() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let trash = (0..1_001_i64)
        .map(|index| {
            trashed(
                "bulk",
                &format!("f{index:04}.dat"),
                &hash_of(0x55),
                1,
                10_000 + index,
            )
        })
        .collect();
    web.put_manifest("papers", &trash_manifest(trash)).await?;

    let default = trash_list(&web, "").await?;
    assert_eq!(default.items.len(), 200);
    assert_eq!(default.matched_count, 1_001);
    let newest = default.items.first().ok_or("no item")?;
    assert_eq!(newest.deleted_at_ms, 11_000);
    let capped = trash_list(&web, "?limit=5000").await?;
    assert_eq!(capped.items.len(), 1_000, "cut to 1,000, not refused");
    Ok(())
}

#[tokio::test]
async fn a_vault_without_a_manifest_has_an_empty_trash() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let empty = trash_list(&web, "").await?;
    assert_eq!(empty.total_count, 0);
    assert_eq!(empty.total_bytes, 0);
    assert!(empty.items.is_empty(), "nothing is listed");
    Ok(())
}

#[tokio::test]
async fn listing_errors_map_to_their_statuses() -> TestResult {
    let web = listed_trash().await?;
    for query in [
        "?dir=2026%5Cpapers",
        "?dir=/2026",
        "?dir=2026/..",
        "?limit=abc",
    ] {
        expect_error(
            web.get(&format!("/api/v1/vaults/papers/trash{query}"))
                .await?,
            StatusCode::BAD_REQUEST,
            ApiErrorCode::BadRequest,
        )
        .await
        .map_err(|error| format!("{query}: {error}"))?;
    }
    expect_error(
        web.get("/api/v1/vaults/notes/trash").await?,
        StatusCode::NOT_FOUND,
        ApiErrorCode::NotFound,
    )
    .await?;

    let elsewhere = web.folder("elsewhere")?;
    web.register("elsewhere", &elsewhere, &other_remote())?;
    expect_error(
        web.get("/api/v1/vaults/elsewhere/trash").await?,
        StatusCode::CONFLICT,
        ApiErrorCode::RemoteMismatch,
    )
    .await?;

    web.store
        .fail(Point::ManifestGet, Some(Failure::Transient))?;
    expect_error(
        web.get("/api/v1/vaults/papers/trash").await?,
        StatusCode::SERVICE_UNAVAILABLE,
        ApiErrorCode::Unavailable,
    )
    .await?;
    web.store
        .fail(Point::ManifestGet, Some(Failure::Unauthorized))?;
    expect_error(
        web.get("/api/v1/vaults/papers/trash").await?,
        StatusCode::INTERNAL_SERVER_ERROR,
        ApiErrorCode::Internal,
    )
    .await?;
    web.store.fail(Point::ManifestGet, None)?;

    web.put_raw("vaults/papers/manifest", b"not a manifest".to_vec())
        .await?;
    expect_error(
        web.get("/api/v1/vaults/papers/trash").await?,
        StatusCode::INTERNAL_SERVER_ERROR,
        ApiErrorCode::Internal,
    )
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Restoring (frontend §6④)

#[tokio::test]
async fn restore_reports_each_item_in_request_order() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let fresh = web.put_blob(b"fresh").await?;
    let theirs = web.put_blob(b"theirs").await?;
    let mine = web.put_blob(b"mine").await?;
    let same = web.put_blob(b"same").await?;
    let under = web.put_blob(b"under a file").await?;
    let mut manifest = trash_manifest(vec![
        trashed("2026", "old.pdf", &fresh, 5, 5_000),
        trashed("2026", "taken.pdf", &mine, 4, 5_000),
        trashed("2026", "same.pdf", &same, 4, 5_000),
        trashed("blocker/sub", "x.txt", &under, 12, 5_000),
        trashed("2026", "missing.pdf", &hash_of(0x99), 10, 5_000),
    ]);
    manifest.entries = vec![
        manifest_folder("", "2026"),
        manifest_file("2026", "same.pdf", &same, 4),
        manifest_file("2026", "taken.pdf", &theirs, 6),
        manifest_file("", "blocker", &theirs, 6),
    ];
    manifest.sort_entries();
    web.put_manifest("papers", &manifest).await?;

    let request = [
        reference("2026", "never.pdf", 1_234),
        reference("2026", "old.pdf", 5_000),
        reference("2026", "taken.pdf", 5_000),
        reference("2026", "same.pdf", 5_000),
        reference("blocker/sub", "x.txt", 5_000),
        reference("2026", "missing.pdf", 5_000),
    ];
    let response: RestoreTrashResponse = expect_json(
        web.send_json("POST", RESTORE_URI, &restore_body(&request))
            .await?,
        StatusCode::OK,
    )
    .await?;
    let result = |index: usize, status, path: Option<&str>| -> TestResult<RestoreItemResult> {
        Ok(RestoreItemResult {
            item: request.get(index).ok_or("no such request item")?.clone(),
            status,
            path: path.map(str::to_owned),
        })
    };
    assert_eq!(response.vault_id, "papers");
    assert_eq!(
        response.results,
        vec![
            result(0, RestoreItemStatus::NotFound, None)?,
            result(1, RestoreItemStatus::Restored, Some("2026/old.pdf"))?,
            result(
                2,
                RestoreItemStatus::Restored,
                Some("2026/taken (restored).pdf")
            )?,
            result(3, RestoreItemStatus::AlreadyPresent, Some("2026/same.pdf"))?,
            result(4, RestoreItemStatus::RestorePathBlocked, Some("blocker"))?,
            result(5, RestoreItemStatus::BlobMissing, None)?,
        ]
    );

    let files = manifest_files(&web).await?;
    assert!(files.contains(&"2026/old.pdf".to_owned()), "{files:?}");
    assert!(
        files.contains(&"2026/taken (restored).pdf".to_owned()),
        "{files:?}"
    );
    let after = web.manifest("papers").await?.ok_or("no manifest")?;
    let left: Vec<_> = after
        .trash
        .iter()
        .map(|entry| join_rel_path(&entry.original_parent, &entry.original_name))
        .collect();
    assert!(!left.contains(&"2026/old.pdf".to_owned()), "{left:?}");
    assert!(
        left.contains(&"blocker/sub/x.txt".to_owned()),
        "blocked items stay: {left:?}"
    );
    assert!(left.contains(&"2026/missing.pdf".to_owned()), "{left:?}");
    Ok(())
}

#[tokio::test]
async fn restore_takes_1_to_1000_items() -> TestResult {
    let (web, _) = one_restorable().await?;
    let many: Vec<_> = (0..1_001)
        .map(|index| reference("2026", &format!("n{index}.pdf"), 1))
        .collect();

    for (case, items) in [("no items", &many[..0]), ("1,001 items", &many[..])] {
        let response = web
            .send_json("POST", RESTORE_URI, &restore_body(items))
            .await?;
        expect_error(response, StatusCode::BAD_REQUEST, ApiErrorCode::BadRequest)
            .await
            .map_err(|error| format!("{case}: {error}"))?;
    }
    let response: RestoreTrashResponse = expect_json(
        web.send_json("POST", RESTORE_URI, &restore_body(&many[..1_000]))
            .await?,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(response.results.len(), 1_000, "exactly 1,000 is taken");
    assert!(
        response
            .results
            .iter()
            .all(|result| result.status == RestoreItemStatus::NotFound && result.path.is_none())
    );
    Ok(())
}

#[tokio::test]
async fn restore_errors_map_to_their_statuses() -> TestResult {
    let (web, _) = one_restorable().await?;
    let body = restore_body(&[old_pdf()]);

    let unknown = web
        .send_json("POST", "/api/v1/vaults/notes/trash/restore", &body)
        .await?;
    expect_error(unknown, StatusCode::NOT_FOUND, ApiErrorCode::NotFound).await?;

    let elsewhere = web.folder("elsewhere")?;
    web.register("elsewhere", &elsewhere, &other_remote())?;
    let mismatch = web
        .send_json("POST", "/api/v1/vaults/elsewhere/trash/restore", &body)
        .await?;
    expect_error(mismatch, StatusCode::CONFLICT, ApiErrorCode::RemoteMismatch).await?;

    web.store
        .fail(Point::ManifestGet, Some(Failure::Transient))?;
    let transient = web.send_json("POST", RESTORE_URI, &body).await?;
    expect_error(
        transient,
        StatusCode::SERVICE_UNAVAILABLE,
        ApiErrorCode::Unavailable,
    )
    .await?;
    web.store
        .fail(Point::ManifestGet, Some(Failure::Unauthorized))?;
    let refused = web.send_json("POST", RESTORE_URI, &body).await?;
    expect_error(
        refused,
        StatusCode::INTERNAL_SERVER_ERROR,
        ApiErrorCode::Internal,
    )
    .await?;
    web.store.fail(Point::ManifestGet, None)?;

    let unreadable = web
        .send(with_body(
            "POST",
            RESTORE_URI,
            &api_json(),
            r#"{"items":"#.to_owned(),
        )?)
        .await?;
    expect_error(
        unreadable,
        StatusCode::BAD_REQUEST,
        ApiErrorCode::BadRequest,
    )
    .await?;

    assert!(
        manifest_files(&web).await?.is_empty(),
        "nothing was restored"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// One at a time, and work that outlives its client (daemon §6 "HTTP 계층과 조립")

/// Sends `request` into the router on its own task, as a client would.
fn spawn_request(
    web: &Web,
    request: axum::http::Request<axum::body::Body>,
) -> JoinHandle<Result<axum::http::Response<axum::body::Body>, std::convert::Infallible>> {
    tokio::spawn(web.router.clone().oneshot(request))
}

fn restore_request(items: &[TrashItemRef]) -> TestResult<axum::http::Request<axum::body::Body>> {
    with_body(
        "POST",
        RESTORE_URI,
        &api_json(),
        restore_body(items).to_string(),
    )
}

/// Gives a request that should wait time to reach the store if it wrongly did not wait.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(300)).await;
}

#[tokio::test]
async fn trash_reads_go_one_at_a_time() -> TestResult {
    let (web, _) = one_restorable().await?;
    web.store.hold(Point::ManifestGet);

    let first = spawn_request(&web, request("GET", "/api/v1/vaults/papers/trash", &api())?);
    web.store.wait_for(Point::ManifestGet, 1).await?;
    let second = spawn_request(&web, request("GET", "/api/v1/vaults/papers/trash", &api())?);
    let restore = spawn_request(&web, restore_request(&[old_pdf()])?);
    settle().await;
    assert_eq!(
        web.store.reached(Point::ManifestGet),
        1,
        "neither a second listing nor a restore reads the manifest meanwhile"
    );

    web.store.release(Point::ManifestGet);
    for handle in [first, second, restore] {
        let response = tokio::time::timeout(WAIT, handle).await???;
        assert_eq!(response.status(), StatusCode::OK);
    }
    assert_eq!(web.store.reached(Point::ManifestGet), 3);
    Ok(())
}

#[tokio::test]
async fn a_restore_whose_client_left_still_commits_and_keeps_the_trash_busy() -> TestResult {
    let (web, _) = one_restorable().await?;
    web.store.hold(Point::ManifestPut);

    let restore = spawn_request(&web, restore_request(&[old_pdf()])?);
    web.store.wait_for(Point::ManifestPut, 1).await?;
    restore.abort();
    let _aborted = restore.await;

    let listing = spawn_request(&web, request("GET", "/api/v1/vaults/papers/trash", &api())?);
    settle().await;
    assert_eq!(
        web.store.reached(Point::ManifestGet),
        1,
        "the restore still holds the trash while it commits"
    );

    web.store.release(Point::ManifestPut);
    web.tasks.close();
    tokio::time::timeout(WAIT, web.tasks.wait()).await?;
    assert_eq!(manifest_files(&web).await?, ["2026/old.pdf"]);
    let listed = tokio::time::timeout(WAIT, listing).await???;
    assert_eq!(listed.status(), StatusCode::OK);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Waking the vault loop (frontend §6④ 처리기, daemon §6 PollRequests)

const HOUR: Duration = Duration::from_secs(3_600);

/// Every way the vault loop could run a round on its own waits an hour, so only a poll request
/// can bring the restored file down within the test.
fn sleepy_config() -> RuntimeConfig {
    RuntimeConfig {
        schedule: SchedulerConfig {
            poll_interval: HOUR,
            safety_scan: HOUR,
            safety_scan_unwatched: HOUR,
            retry_soon_initial: HOUR,
            transient_initial: HOUR,
            ..SchedulerConfig::default()
        },
        ..RuntimeConfig::default()
    }
}

#[tokio::test]
async fn a_restore_wakes_the_vault_loop_to_download_the_file() -> TestResult {
    let web = Web::start_with(sleepy_config())?;
    let papers = web.vault("papers")?;
    let content = b"restored content";
    let hash = web.put_blob(content).await?;
    web.put_manifest(
        "papers",
        &trash_manifest(vec![trashed("2026", "old.pdf", &hash, 16, 5_000)]),
    )
    .await?;
    let lock = lock_daemon(web.state_dir(), LOCK_WAIT)?;
    let daemon = run_daemon_with_lock(Arc::clone(&web.daemon), &lock, web.shutdown.clone());

    let (stopped, checked) = tokio::join!(Box::pin(daemon), async {
        let checked = async {
            eventually("the first round is recorded", || {
                web.index
                    .get_vault("papers")
                    .ok()
                    .flatten()
                    .is_some_and(|vault| vault.last_synced_at_ms.is_some())
            })
            .await?;
            let response: RestoreTrashResponse = expect_json(
                web.send_json("POST", RESTORE_URI, &restore_body(&[old_pdf()]))
                    .await?,
                StatusCode::OK,
            )
            .await?;
            let status = response.results.first().map(|result| result.status);
            assert_eq!(status, Some(RestoreItemStatus::Restored));
            let restored = papers.join("2026").join("old.pdf");
            eventually("the restored file comes down", || {
                std::fs::read(&restored).is_ok_and(|bytes| bytes == content)
            })
            .await
        }
        .await;
        web.shutdown.cancel();
        checked
    });
    checked?;
    stopped?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Shutdown (frontend §2①, daemon §6 종료 순서; deferred from M4-b)

/// Serves the router on a real loopback port until `web.shutdown`, with this grace. The daemon
/// future only ends with the shutdown, so it never starts one itself.
async fn serving(web: &Web, grace: Duration) -> TestResult<(SocketAddr, JoinHandle<Option<()>>)> {
    let (listener, address) = listen().await?;
    let server = tokio::spawn(serve_until_stopped(
        listener,
        web.router.clone(),
        web.shutdown.clone().cancelled_owned(),
        web.tasks.clone(),
        web.shutdown.clone(),
        grace,
    ));
    Ok((address, server))
}

/// A restore of `2026/old.pdf` over a real connection, on its own task.
fn raw_restore(address: SocketAddr) -> JoinHandle<TestResult<RawResponse>> {
    let body = restore_body(&[old_pdf()]).to_string();
    tokio::spawn(async move {
        raw(
            address,
            "POST",
            RESTORE_URI,
            &[
                ("host", HOST),
                (TOKEN_HEADER, TOKEN),
                ("content-type", "application/json"),
            ],
            &body,
        )
        .await
    })
}

#[tokio::test]
async fn a_restore_in_its_commit_finishes_during_shutdown() -> TestResult {
    let (web, _) = one_restorable().await?;
    let (address, server) = serving(&web, Duration::from_secs(30)).await?;
    web.store.hold(Point::ManifestPut);

    let client = raw_restore(address);
    web.store.wait_for(Point::ManifestPut, 1).await?;
    web.shutdown.cancel();
    web.store.release(Point::ManifestPut);

    let response = tokio::time::timeout(WAIT, client).await???;
    assert_eq!(response.status, 200, "{}", response.body);
    let restored: RestoreTrashResponse = serde_json::from_str(&response.body)?;
    let status = restored.results.first().map(|result| result.status);
    assert_eq!(status, Some(RestoreItemStatus::Restored));
    tokio::time::timeout(WAIT, server).await??;
    assert_eq!(manifest_files(&web).await?, ["2026/old.pdf"]);
    Ok(())
}

#[tokio::test]
async fn a_restore_checking_blobs_is_cancelled_by_shutdown() -> TestResult {
    let (web, _) = one_restorable().await?;
    let before: Option<VaultManifest> = web.manifest("papers").await?;
    let (address, server) = serving(&web, Duration::from_secs(30)).await?;
    web.store.hold(Point::BlobHead);

    let client = raw_restore(address);
    web.store.wait_for(Point::BlobHead, 1).await?;
    web.shutdown.cancel();

    let response = tokio::time::timeout(WAIT, client).await???;
    assert_eq!(response.status, 503, "{}", response.body);
    let error: meari_core::api::ApiError = serde_json::from_str(&response.body)?;
    assert_eq!(error.error, ApiErrorCode::Unavailable);
    tokio::time::timeout(WAIT, server).await??;
    assert_eq!(
        web.store.reached(Point::ManifestPut),
        0,
        "no commit was tried"
    );
    assert_eq!(
        web.manifest("papers").await?,
        before,
        "the trash is unchanged"
    );
    web.store.release(Point::BlobHead);
    Ok(())
}

#[tokio::test]
async fn shutdown_waits_for_a_restore_whose_client_left() -> TestResult {
    let (web, _) = one_restorable().await?;
    let (address, server) = serving(&web, Duration::from_secs(30)).await?;
    web.store.hold(Point::ManifestPut);

    let client = raw_restore(address);
    web.store.wait_for(Point::ManifestPut, 1).await?;
    client.abort();
    let _aborted = client.await;
    web.shutdown.cancel();
    let store = Arc::clone(&web.store);
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        store.release(Point::ManifestPut);
    });

    tokio::time::timeout(WAIT, server).await??;
    assert_eq!(
        manifest_files(&web).await?,
        ["2026/old.pdf"],
        "the server returned only after the tracked restore committed"
    );
    release.await?;
    Ok(())
}

#[tokio::test]
async fn a_restore_queued_behind_another_ends_at_shutdown() -> TestResult {
    let (web, _) = one_restorable().await?;
    let (address, server) = serving(&web, Duration::from_secs(30)).await?;
    web.store.hold(Point::ManifestPut);

    let first = raw_restore(address);
    web.store.wait_for(Point::ManifestPut, 1).await?;
    let queued = raw_restore(address);
    settle().await;
    web.shutdown.cancel();

    let response = tokio::time::timeout(WAIT, queued).await???;
    assert_eq!(response.status, 503, "{}", response.body);
    assert_eq!(
        web.store.waiting(Point::ManifestPut),
        1,
        "the first restore is still in its commit"
    );
    web.store.release(Point::ManifestPut);
    let response = tokio::time::timeout(WAIT, first).await???;
    assert_eq!(response.status, 200, "{}", response.body);
    tokio::time::timeout(WAIT, server).await??;
    Ok(())
}

#[tokio::test]
async fn shutdown_gives_up_on_a_stuck_restore_after_the_grace() -> TestResult {
    let (web, _) = one_restorable().await?;
    let (address, server) = serving(&web, Duration::from_millis(500)).await?;
    web.store.hold(Point::ManifestPut);

    let client = raw_restore(address);
    web.store.wait_for(Point::ManifestPut, 1).await?;
    web.shutdown.cancel();

    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .map_err(|_| "serve_until_stopped did not give up after its grace")??;
    client.abort();
    web.store.release(Point::ManifestPut);
    Ok(())
}
