//! Contract tests for disconnecting a vault over the JSON API (docs/modules/frontend/interface.md
//! §5② "볼트 해제", §4① 오류 표; docs/modules/daemon/interface.md §6 "볼트 해제";
//! docs/plans/M6.md "M6-b 설계" b-01b): `DELETE /api/v1/vaults/{vault_id}` asks the daemon's
//! supervisor to stop the vault's loop and remove its registration. The daemon runs in-process
//! next to the requests (`run_daemon_with_lock`); requests go straight into the router on real
//! time, after the daemon's first round shows that its supervisor is listening.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other HTTP layer tests share this setup")]
mod web_support;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use meari_core::api::{ApiErrorCode, VaultListResponse};
use meari_core::index::{IssueInbox as _, StateIndex as _};
use meari_engine::daemon::runtime::{RuntimeConfig, run_daemon_with_lock};
use meari_engine::daemon::schedule::SchedulerConfig;
use meari_engine::lock::{LOCK_WAIT, lock_daemon, lock_vault};

use web_support::{
    Point, TestResult, WAIT, Web, api, bytes, eventually, expect_error, expect_json, other_remote,
    request,
};

const HOUR: Duration = Duration::from_secs(3_600);

/// Loops that sync once and then stay quiet.
fn quiet() -> RuntimeConfig {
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

/// Runs `body` next to the daemon of `web`, then shuts both down.
async fn with_daemon(web: &Web, body: impl AsyncFnOnce() -> TestResult) -> TestResult {
    let lock = lock_daemon(web.state_dir(), LOCK_WAIT)?;
    let daemon = run_daemon_with_lock(Arc::clone(&web.daemon), &lock, web.shutdown.clone());
    let (stopped, checked) = tokio::join!(Box::pin(daemon), async {
        let checked = body().await;
        web.shutdown.cancel();
        checked
    });
    checked?;
    stopped?;
    Ok(())
}

/// Waits until the daemon has recorded a round of vault `id`: its supervisor is listening.
async fn first_round(web: &Web, id: &str) -> TestResult {
    eventually(&format!("the first round of {id} is recorded"), || {
        web.index
            .get_vault(id)
            .ok()
            .flatten()
            .is_some_and(|vault| vault.last_synced_at_ms.is_some())
    })
    .await
}

async fn delete(web: &Web, id: &str) -> TestResult<axum::response::Response> {
    web.send(request("DELETE", &format!("/api/v1/vaults/{id}"), &api())?)
        .await
}

async fn expect_no_content(web: &Web, id: &str) -> TestResult {
    let response = delete(web, id).await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT, "DELETE {id}");
    assert!(bytes(response).await?.is_empty(), "204 has no body");
    Ok(())
}

async fn expect_unavailable(web: &Web, id: &str) -> TestResult {
    let error = expect_error(
        delete(web, id).await?,
        StatusCode::SERVICE_UNAVAILABLE,
        ApiErrorCode::Unavailable,
    )
    .await?;
    assert!(!error.message.is_empty(), "the error says why");
    Ok(())
}

fn registered(web: &Web, id: &str) -> TestResult<bool> {
    Ok(web.index.get_vault(id)?.is_some())
}

// ---------------------------------------------------------------------------------------------
// Success

#[tokio::test]
async fn a_disconnected_vault_answers_204_and_is_forgotten() -> TestResult {
    let web = Web::start_with(quiet())?;
    let papers = web.vault("papers")?;
    std::fs::write(papers.join("a.txt"), b"kept")?;
    web.vault("notes")?;
    with_daemon(&web, async || {
        first_round(&web, "papers").await?;
        first_round(&web, "notes").await?;
        let issue = web.conflict("papers", "a (conflict pc-b).txt")?;

        expect_no_content(&web, "papers").await?;
        assert!(!registered(&web, "papers")?, "the registration is gone");
        assert!(web.index.get_issue(issue)?.is_none(), "its issues are gone");
        let listed: VaultListResponse =
            expect_json(web.get("/api/v1/vaults").await?, StatusCode::OK).await?;
        let ids: Vec<&str> = listed
            .vaults
            .iter()
            .map(|vault| vault.vault_id.as_str())
            .collect();
        assert_eq!(ids, ["notes"]);
        assert_eq!(
            std::fs::read(papers.join("a.txt"))?,
            b"kept",
            "the folder is kept"
        );
        assert!(
            web.manifest("papers").await?.is_some(),
            "the remote is kept"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_vault_of_another_remote_is_disconnected_too() -> TestResult {
    let web = Web::start_with(quiet())?;
    web.vault("papers")?;
    let elsewhere = web.folder("elsewhere")?;
    web.register("elsewhere", &elsewhere, &other_remote())?;
    with_daemon(&web, async || {
        first_round(&web, "papers").await?;
        expect_no_content(&web, "elsewhere").await?;
        assert!(!registered(&web, "elsewhere")?);
        assert!(registered(&web, "papers")?, "the other vault stays");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_vault_whose_folder_was_deleted_is_disconnected() -> TestResult {
    let web = Web::start_with(quiet())?;
    web.vault("papers")?;
    let gone = web.vault("gone")?;
    std::fs::remove_dir_all(&gone)?;
    with_daemon(&web, async || {
        first_round(&web, "papers").await?;
        expect_no_content(&web, "gone").await?;
        assert!(!registered(&web, "gone")?);
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Refusals

#[tokio::test]
async fn an_unknown_vault_is_404() -> TestResult {
    let web = Web::start_with(quiet())?;
    web.vault("papers")?;
    with_daemon(&web, async || {
        first_round(&web, "papers").await?;
        expect_error(
            delete(&web, "unknown").await?,
            StatusCode::NOT_FOUND,
            ApiErrorCode::NotFound,
        )
        .await?;
        assert!(registered(&web, "papers")?);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_invalid_vault_id_is_400_before_the_daemon_is_asked() -> TestResult {
    // No daemon runs: an id that breaks the rules is refused before any removal is requested.
    let web = Web::start()?;
    let too_long = "a".repeat(65);
    for id in ["Papers", "a.b", too_long.as_str()] {
        expect_error(
            delete(&web, id).await?,
            StatusCode::BAD_REQUEST,
            ApiErrorCode::BadRequest,
        )
        .await
        .map_err(|error| format!("{id}: {error}"))?;
    }
    Ok(())
}

#[tokio::test]
async fn without_a_supervisor_the_removal_is_503() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    expect_unavailable(&web, "papers").await?;
    assert!(registered(&web, "papers")?, "the registration stays");
    Ok(())
}

#[tokio::test]
async fn a_vault_locked_elsewhere_is_503_and_stays() -> TestResult {
    let web = Web::start_with(RuntimeConfig {
        lock_wait: Duration::from_millis(200),
        ..quiet()
    })?;
    web.vault("papers")?;
    web.vault("busy")?;
    // Another meari process holds the vault lock from before the daemon starts.
    let held = lock_vault(web.state_dir(), "busy", Duration::ZERO)?;
    with_daemon(&web, async || {
        first_round(&web, "papers").await?;
        expect_unavailable(&web, "busy").await?;
        assert!(registered(&web, "busy")?, "the registration stays");
        Ok(())
    })
    .await?;
    drop(held);
    Ok(())
}

#[tokio::test]
async fn a_loop_that_does_not_stop_is_503_and_a_later_request_succeeds() -> TestResult {
    let web = Web::start_with(RuntimeConfig {
        removal_wait: Duration::from_secs(2),
        ..quiet()
    })?;
    let papers = web.vault("papers")?;
    std::fs::write(papers.join("a.txt"), b"new")?;
    // The first round's commit waits until released; a commit is never cancelled.
    web.store.hold(Point::ManifestPut);
    with_daemon(&web, async || {
        let refused = async {
            web.store.wait_for(Point::ManifestPut, 1).await?;
            expect_unavailable(&web, "papers").await
        }
        .await;
        // Released whatever happened: shutdown would wait out its grace for the held commit.
        web.store.release(Point::ManifestPut);
        refused?;
        assert!(registered(&web, "papers")?, "the registration stays");

        let deadline = tokio::time::Instant::now() + WAIT;
        while web.manifest("papers").await?.is_none() {
            if tokio::time::Instant::now() >= deadline {
                return Err("the held commit did not go through".into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        expect_no_content(&web, "papers").await?;
        assert!(!registered(&web, "papers")?);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn after_shutdown_the_removal_is_503() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    web.shutdown.cancel();
    expect_unavailable(&web, "papers").await?;
    assert!(registered(&web, "papers")?, "the registration stays");
    Ok(())
}
