//! Contract tests for the JSON API of daemon status and vaults (docs/modules/frontend/interface.md
//! §5 상태·볼트; docs/plans/M4.md "M4-c 설계", c-02b). Requests go straight into the router
//! (`oneshot`) on real time; the HTTP layer has its own connection to the state database, as in
//! the daemon.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other HTTP layer tests share this setup")]
mod web_support;

use std::path::Path;

use axum::body::Body;
use axum::http::{Response, StatusCode};
use meari_core::api::{
    ActiveTransfers, ApiErrorCode, DaemonState, DaemonStatusResponse, VaultListResponse,
    VaultStatusDto,
};
use meari_core::index::{IssueInbox as _, RoundRecord, StateIndex as _, VaultState};
use meari_engine::lock::{LOCK_WAIT, lock_vault};
use serde_json::json;

use web_support::{
    Point, TestResult, Web, api, api_json, daemon_remote, expect_error, expect_json, normalized,
    request, with_body,
};

async fn status(web: &Web) -> TestResult<DaemonStatusResponse> {
    expect_json(web.get("/api/v1/status").await?, StatusCode::OK).await
}

async fn connect(web: &Web, vault_id: &str, local_path: &str) -> TestResult<Response<Body>> {
    web.send_json(
        "POST",
        "/api/v1/vaults",
        &json!({ "vault_id": vault_id, "local_path": local_path, "use_default_filter": true }),
    )
    .await
}

fn path_text(path: &Path) -> TestResult<&str> {
    Ok(path.to_str().ok_or("non-UTF-8 path")?)
}

fn idle_vault(vault_id: &str, local_path: String) -> VaultStatusDto {
    VaultStatusDto {
        vault_id: vault_id.to_owned(),
        local_path,
        state: VaultState::Synced,
        last_synced_at_ms: None,
        last_error: None,
        watch_error: None,
        hold_issue_id: None,
    }
}

fn no_transfers() -> ActiveTransfers {
    ActiveTransfers {
        uploading: 0,
        downloading: 0,
    }
}

fn states(status: &DaemonStatusResponse) -> Vec<VaultState> {
    status.vaults.iter().map(|vault| vault.state).collect()
}

// ---------------------------------------------------------------------------------------------
// Status (frontend §5①)

#[tokio::test]
async fn an_idle_daemon_without_vaults_reports_nothing_to_do() -> TestResult {
    let web = Web::start()?;
    assert_eq!(
        status(&web).await?,
        DaemonStatusResponse {
            daemon_state: DaemonState::Idle,
            unresolved_issue_count: 0,
            latest_issue_id: None,
            active_transfers: no_transfers(),
            vaults: Vec::new(),
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_held_vault_needs_attention() -> TestResult {
    let web = Web::start()?;
    let papers = web.vault("papers")?;
    let notes = web.vault("notes")?;
    let hold = web.hold("papers", "tok-1")?;

    let status = status(&web).await?;
    assert_eq!(status.daemon_state, DaemonState::AttentionRequired);
    assert_eq!(status.unresolved_issue_count, 1);
    assert_eq!(status.latest_issue_id, Some(hold));
    assert_eq!(status.active_transfers, no_transfers());
    assert_eq!(
        status.vaults,
        vec![
            idle_vault("notes", normalized(&notes)?),
            VaultStatusDto {
                state: VaultState::Hold,
                hold_issue_id: Some(hold),
                ..idle_vault("papers", normalized(&papers)?)
            },
        ],
        "vaults in id order; only the held one names its hold issue"
    );
    Ok(())
}

#[tokio::test]
async fn a_replaced_hold_names_the_new_hold_issue() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    web.hold("papers", "tok-1")?;
    let new = web.hold("papers", "tok-2")?;

    let status = status(&web).await?;
    assert_eq!(status.unresolved_issue_count, 1, "the old hold is closed");
    assert_eq!(status.latest_issue_id, Some(new));
    let papers = status.vaults.first().ok_or("no vault")?;
    assert_eq!(papers.hold_issue_id, Some(new));
    Ok(())
}

#[tokio::test]
async fn open_issues_need_attention_and_closed_ones_still_count_as_latest() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let conflict = web.conflict("papers", "a (conflict pc-b).txt")?;

    let open = status(&web).await?;
    assert_eq!(open.daemon_state, DaemonState::AttentionRequired);
    assert_eq!(open.unresolved_issue_count, 1);
    assert_eq!(open.latest_issue_id, Some(conflict));
    let papers = open.vaults.first().ok_or("no vault")?;
    assert!(
        papers.last_synced_at_ms.is_some(),
        "the completed round is recorded"
    );
    assert_eq!(papers.state, VaultState::Synced);

    web.index.acknowledge(conflict)?;
    let closed = status(&web).await?;
    assert_eq!(closed.daemon_state, DaemonState::Idle);
    assert_eq!(closed.unresolved_issue_count, 0);
    assert_eq!(
        closed.latest_issue_id,
        Some(conflict),
        "closed issues count for the largest id"
    );
    Ok(())
}

#[tokio::test]
async fn a_locked_vault_is_syncing_unless_it_is_held() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    web.vault("notes")?;

    let papers_lock = lock_vault(web.state_dir(), "papers", LOCK_WAIT)?;
    let syncing = status(&web).await?;
    assert_eq!(syncing.daemon_state, DaemonState::Syncing);
    assert_eq!(states(&syncing), [VaultState::Synced, VaultState::Syncing]);

    web.hold("notes", "tok-1")?;
    let notes_lock = lock_vault(web.state_dir(), "notes", LOCK_WAIT)?;
    let held = status(&web).await?;
    assert_eq!(held.daemon_state, DaemonState::AttentionRequired);
    assert_eq!(
        states(&held),
        [VaultState::Hold, VaultState::Syncing],
        "a held vault stays hold while its lock is taken"
    );

    drop(papers_lock);
    drop(notes_lock);
    let released = status(&web).await?;
    assert_eq!(states(&released), [VaultState::Hold, VaultState::Synced]);
    Ok(())
}

#[tokio::test]
async fn errors_show_on_the_vault_without_changing_the_daemon_state() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    web.index.record_round(
        "papers",
        &RoundRecord::Failed {
            message: "remote unreachable".to_owned(),
        },
    )?;
    web.index
        .set_watch_error("papers", Some("too many watched folders"))?;

    let status = status(&web).await?;
    assert_eq!(status.daemon_state, DaemonState::Idle);
    let papers = status.vaults.first().ok_or("no vault")?;
    assert_eq!(papers.last_error.as_deref(), Some("remote unreachable"));
    assert_eq!(
        papers.watch_error.as_deref(),
        Some("too many watched folders")
    );
    assert_eq!(papers.state, VaultState::Synced);
    Ok(())
}

/// The round runs `sync_once_with` directly with the daemon's permits and holds no vault lock,
/// so only the transfers can make the daemon `syncing`.
#[tokio::test]
async fn transfers_in_flight_make_the_daemon_syncing() -> TestResult {
    let web = Web::start()?;
    let papers = web.vault("papers")?;
    std::fs::write(papers.join("a.txt"), b"first file")?;
    std::fs::write(papers.join("b.txt"), b"second file")?;
    web.store.hold(Point::BlobHead);

    let (report, checked) = tokio::join!(Box::pin(web.sync("papers")), async {
        web.store.wait_for(Point::BlobHead, 2).await?;
        let during = status(&web).await;
        web.store.release(Point::BlobHead);
        during
    });
    report?;
    let during = checked?;
    assert_eq!(
        during.active_transfers,
        ActiveTransfers {
            uploading: 2,
            downloading: 0,
        }
    );
    assert_eq!(during.daemon_state, DaemonState::Syncing);
    assert_eq!(
        states(&during),
        [VaultState::Synced],
        "no vault lock is held"
    );

    let after = status(&web).await?;
    assert_eq!(after.active_transfers, no_transfers());
    assert_eq!(after.daemon_state, DaemonState::Idle);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Vaults (frontend §5②)

#[tokio::test]
async fn the_vault_list_matches_the_status() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    web.vault("notes")?;
    web.hold("papers", "tok-1")?;

    let list: VaultListResponse =
        expect_json(web.get("/api/v1/vaults").await?, StatusCode::OK).await?;
    assert_eq!(list.vaults, status(&web).await?.vaults);
    assert_eq!(list.vaults.len(), 2);
    Ok(())
}

#[tokio::test]
async fn connecting_a_vault_registers_it_with_the_daemon_remote() -> TestResult {
    let web = Web::start()?;
    let folder = web.folder("Papers Folder")?;

    let created: VaultStatusDto = expect_json(
        connect(&web, "papers", path_text(&folder)?).await?,
        StatusCode::CREATED,
    )
    .await?;
    assert_eq!(created, idle_vault("papers", normalized(&folder)?));

    let record = web.index.get_vault("papers")?.ok_or("not registered")?;
    assert_eq!(record.remote, daemon_remote());
    assert_eq!(record.local_path, normalized(&folder)?);
    assert!(record.filter_preset, "the default filter");

    let list: VaultListResponse =
        expect_json(web.get("/api/v1/vaults").await?, StatusCode::OK).await?;
    assert_eq!(list.vaults, vec![created]);
    Ok(())
}

#[tokio::test]
async fn connecting_refuses_bad_vaults_with_400() -> TestResult {
    let web = Web::start()?;
    let good = web.folder("good")?;
    let good = path_text(&good)?.to_owned();
    let file = web.root().join("file.txt");
    std::fs::write(&file, b"not a folder")?;
    let file = path_text(&file)?.to_owned();
    let missing = web.root().join("missing");
    let missing = path_text(&missing)?.to_owned();
    let root = path_text(web.root())?.to_owned();
    let body = |vault_id: &str, local_path: &str, filter: bool| json!({ "vault_id": vault_id, "local_path": local_path, "use_default_filter": filter });

    let mut cases = vec![
        (
            "the default filter turned off",
            body("papers", &good, false),
        ),
        ("an upper-case id", body("Papers", &good, true)),
        ("an empty id", body("", &good, true)),
        ("a slash in the id", body("a/b", &good, true)),
        ("a 65-character id", body(&"a".repeat(65), &good, true)),
        ("an empty path", body("papers", "", true)),
        // `src` exists next to the test process; the daemon's working folder means nothing to
        // the client, so a relative path is refused even when it resolves.
        ("a relative path", body("papers", "src", true)),
        ("a missing folder", body("papers", &missing, true)),
        ("a file", body("papers", &file, true)),
        (
            "a folder holding the state folder",
            body("papers", &root, true),
        ),
    ];
    if cfg!(windows) {
        cases.push(("a drive-relative path", body("papers", "C:src", true)));
        cases.push(("a root-relative path", body("papers", r"\Windows", true)));
    }
    for (case, request_body) in cases {
        let response = web
            .send_json("POST", "/api/v1/vaults", &request_body)
            .await?;
        expect_error(response, StatusCode::BAD_REQUEST, ApiErrorCode::BadRequest)
            .await
            .map_err(|error| format!("{case}: {error}"))?;
    }
    assert!(
        web.index.list_vaults()?.is_empty(),
        "nothing was registered"
    );
    Ok(())
}

#[tokio::test]
async fn a_taken_id_or_an_overlapping_path_is_a_conflict() -> TestResult {
    let web = Web::start()?;
    let papers = web.vault("papers")?;
    let other = web.folder("other")?;
    let inner = papers.join("inner");
    std::fs::create_dir(&inner)?;

    let taken = connect(&web, "papers", path_text(&other)?).await?;
    expect_error(taken, StatusCode::CONFLICT, ApiErrorCode::VaultConflict).await?;
    let nested = connect(&web, "inner", path_text(&inner)?).await?;
    expect_error(nested, StatusCode::CONFLICT, ApiErrorCode::VaultConflict).await?;
    let same = connect(&web, "again", path_text(&papers)?).await?;
    expect_error(same, StatusCode::CONFLICT, ApiErrorCode::VaultConflict).await?;

    let ids: Vec<_> = web
        .index
        .list_vaults()?
        .into_iter()
        .map(|vault| vault.vault_id)
        .collect();
    assert_eq!(ids, ["papers"]);
    Ok(())
}

#[tokio::test]
async fn unreadable_vault_bodies_are_400() -> TestResult {
    let web = Web::start()?;
    let cases = [
        ("missing fields", api_json(), r#"{"vault_id":"notes"}"#),
        ("no object", api_json(), "[]"),
        (
            "a filter that is no boolean",
            api_json(),
            r#"{"vault_id":"notes","local_path":"C:\\x","use_default_filter":"yes"}"#,
        ),
        ("no content type", api(), r#"{"vault_id":"notes"}"#),
    ];
    for (case, headers, body) in cases {
        let response = web
            .send(with_body(
                "POST",
                "/api/v1/vaults",
                &headers,
                body.to_owned(),
            )?)
            .await?;
        expect_error(response, StatusCode::BAD_REQUEST, ApiErrorCode::BadRequest)
            .await
            .map_err(|error| format!("{case}: {error}"))?;
    }
    Ok(())
}

#[tokio::test]
async fn other_methods_on_status_and_vault_paths_are_405() -> TestResult {
    let web = Web::start()?;
    for (method, uri) in [
        ("PUT", "/api/v1/status"),
        ("POST", "/api/v1/status"),
        ("PATCH", "/api/v1/vaults"),
        ("DELETE", "/api/v1/vaults"),
    ] {
        let response = web.send(request(method, uri, &api())?).await?;
        expect_error(
            response,
            StatusCode::METHOD_NOT_ALLOWED,
            ApiErrorCode::MethodNotAllowed,
        )
        .await
        .map_err(|error| format!("{method} {uri}: {error}"))?;
    }
    Ok(())
}

#[tokio::test]
async fn after_shutdown_connecting_is_503_and_status_still_works() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let folder = web.folder("notes")?;
    web.shutdown.cancel();

    let response = connect(&web, "notes", path_text(&folder)?).await?;
    expect_error(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        ApiErrorCode::Unavailable,
    )
    .await?;
    assert!(web.index.get_vault("notes")?.is_none());
    assert_eq!(status(&web).await?.vaults.len(), 1);
    let list: VaultListResponse =
        expect_json(web.get("/api/v1/vaults").await?, StatusCode::OK).await?;
    assert_eq!(list.vaults.len(), 1);
    Ok(())
}
