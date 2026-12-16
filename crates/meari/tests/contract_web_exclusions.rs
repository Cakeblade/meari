//! Contract tests for the M7-c-01 JSON API: `POST /api/v1/vaults` with
//! `use_default_filter: false`, `/api/v1/vaults/{vault_id}/exclusions*`, and
//! `exclude_path` inbox actions (`docs/modules/frontend/interface.md` §4①·§5②·§7①②,
//! `docs/plans/M7.md` "M7-c 설계 (v2)" c-01).
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other HTTP layer tests share this setup")]
mod web_support;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use meari_core::api::{
    ApiErrorCode, InboxAction, InboxListResponse, ResolveIssueResponse, VaultExclusionsResponse,
    VaultStatusDto,
};
use meari_core::builtin::MAX_EXCLUSION_RULES;
use meari_core::daemon::{FilterContext, FilterDecision, PathFilter as _};
use meari_core::index::{
    IssueInbox as _, IssueKind, IssueResolution, RoundRecord, StateIndex as _,
};
use meari_core::model::{EntryRecord, SyncStatus, TaggedHash, hash_algo};
use meari_core::policy::SafetyThresholds;
use meari_engine::daemon::runtime::{RuntimeConfig, run_daemon_with_lock};
use meari_engine::daemon::schedule::SchedulerConfig;
use meari_engine::lock::{LOCK_WAIT, lock_daemon};
use serde_json::json;

use web_support::{
    TestResult, Web, api, api_json, eventually, expect_error, expect_json, request, with_body,
};

fn path_text(path: &std::path::Path) -> TestResult<&str> {
    path.to_str()
        .ok_or_else(|| format!("non-UTF-8 path {}", path.display()).into())
}

const HOUR: Duration = Duration::from_secs(3600);

fn sleepy_config() -> RuntimeConfig {
    RuntimeConfig {
        schedule: SchedulerConfig {
            poll_interval: HOUR,
            poll_backoff_max: HOUR,
            safety_scan: HOUR,
            safety_scan_unwatched: HOUR,
            retry_soon_initial: HOUR,
            transient_initial: HOUR,
            ..SchedulerConfig::default()
        },
        ..RuntimeConfig::default()
    }
}

fn filter_decision(
    web: &Web,
    vault_id: &str,
    parent_dir: &str,
    name: &str,
    is_dir: bool,
) -> FilterDecision {
    web.daemon.filter_cache.evaluate(&FilterContext {
        vault_id,
        parent_dir,
        name,
        is_dir,
        marker_files: &[],
    })
}

fn record_excludable_hold(
    web: &Web,
    vault_id: &str,
    token: &str,
    target_path: &str,
    excludable: bool,
) -> TestResult<i64> {
    web.index.record_round(
        vault_id,
        &RoundRecord::NeedsApproval {
            at_ms: 1_760_000_000_000,
            token: token.to_owned(),
            target_path: target_path.to_owned(),
            detail: format!("mass create under {target_path}"),
            excludable,
        },
    )?;
    web.index
        .list_issues(false)?
        .into_iter()
        .find(|issue| issue.vault_id == vault_id && issue.kind == IssueKind::MassChangeHold)
        .map(|issue| issue.issue_id)
        .ok_or_else(|| format!("missing hold issue for {vault_id}").into())
}

// ---------------------------------------------------------------------------------------------
// 1. POST /api/v1/vaults with use_default_filter: false

#[tokio::test]
async fn connecting_a_vault_allows_disabling_the_default_filter_and_refreshes_cache() -> TestResult
{
    let web = Web::start()?;
    let on_dir = web.folder("with-filter")?;
    let off_dir = web.folder("without-filter")?;

    let created_on: VaultStatusDto = expect_json(
        web.send_json(
            "POST",
            "/api/v1/vaults",
            &json!({
                "vault_id": "with-filter",
                "local_path": path_text(&on_dir)?,
                "use_default_filter": true,
            }),
        )
        .await?,
        StatusCode::CREATED,
    )
    .await?;
    assert_eq!(created_on.vault_id, "with-filter");

    let created_off: VaultStatusDto = expect_json(
        web.send_json(
            "POST",
            "/api/v1/vaults",
            &json!({
                "vault_id": "without-filter",
                "local_path": path_text(&off_dir)?,
                "use_default_filter": false,
            }),
        )
        .await?,
        StatusCode::CREATED,
    )
    .await?;
    assert_eq!(created_off.vault_id, "without-filter");

    let on_record = web
        .index
        .get_vault("with-filter")?
        .ok_or("with-filter missing")?;
    let off_record = web
        .index
        .get_vault("without-filter")?
        .ok_or("without-filter missing")?;
    assert!(on_record.filter_preset);
    assert!(!off_record.filter_preset);

    // Filter cache reflects both presets immediately after connect.
    assert!(
        matches!(
            filter_decision(&web, "with-filter", "", "node_modules", true),
            FilterDecision::Ignore(_)
        ),
        "default filter enabled vault must ignore node_modules in filter_cache"
    );
    assert_eq!(
        filter_decision(&web, "without-filter", "", "node_modules", true),
        FilterDecision::Allow,
        "default filter disabled vault must allow node_modules in filter_cache"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 2. GET /api/v1/vaults/{id}/exclusions & HEAD 405 & 404

#[tokio::test]
async fn exclusions_list_returns_sorted_rules_rejects_head_and_missing_vaults() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    web.index.add_exclusion("papers", "z.tmp")?;
    web.index.add_exclusion("papers", "/Project/Build_Out")?;
    web.index.add_exclusion("papers", "*.log")?;

    let listed: VaultExclusionsResponse = expect_json(
        web.get("/api/v1/vaults/papers/exclusions").await?,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(
        listed,
        VaultExclusionsResponse {
            vault_id: "papers".to_owned(),
            use_default_filter: true,
            rules: vec![
                "*.log".to_owned(),
                "Project/Build_Out".to_owned(),
                "z.tmp".to_owned(),
            ],
        }
    );

    let head = web
        .send(request("HEAD", "/api/v1/vaults/papers/exclusions", &api())?)
        .await?;
    assert_eq!(head.status(), StatusCode::METHOD_NOT_ALLOWED);

    let missing = web.get("/api/v1/vaults/unknown/exclusions").await?;
    expect_error(missing, StatusCode::NOT_FOUND, ApiErrorCode::NotFound).await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 3. POST /api/v1/vaults/{id}/exclusions/{add,remove,default-filter}

#[tokio::test]
async fn exclusion_updates_normalize_invalidate_hashes_and_update_filter_cache() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let sample_hash = TaggedHash::new(hash_algo::BLAKE3, vec![7; 32]);
    web.upsert(
        "papers",
        vec![EntryRecord {
            parent_dir: String::new(),
            name: "app.log".to_owned(),
            is_dir: false,
            base_hash: Some(sample_hash.clone()),
            local_hash: Some(sample_hash),
            size: 10,
            mtime_ns: 100,
            status: SyncStatus::Synced,
        }],
    )?;

    // Add normalizes `/Project/Build_Out` -> `Project/Build_Out` and updates cache (Allow -> Ignore).
    let added: VaultExclusionsResponse = expect_json(
        web.send_json(
            "POST",
            "/api/v1/vaults/papers/exclusions/add",
            &json!({ "pattern": "*.log" }),
        )
        .await?,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(added.rules, vec!["*.log".to_owned()]);
    assert!(matches!(
        filter_decision(&web, "papers", "", "app.log", false),
        FilterDecision::Ignore(_)
    ));

    // Duplicate case-differing add is idempotent.
    let dup: VaultExclusionsResponse = expect_json(
        web.send_json(
            "POST",
            "/api/v1/vaults/papers/exclusions/add",
            &json!({ "pattern": "*.LOG" }),
        )
        .await?,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(dup.rules, vec!["*.log".to_owned()]);

    // Remove clears rule, invalidates matching Base local_hash, and updates cache (Ignore -> Allow).
    let removed: VaultExclusionsResponse = expect_json(
        web.send_json(
            "POST",
            "/api/v1/vaults/papers/exclusions/remove",
            &json!({ "pattern": "*.LOG" }),
        )
        .await?,
        StatusCode::OK,
    )
    .await?;
    assert!(removed.rules.is_empty(), "rule must be removed");
    assert_eq!(
        filter_decision(&web, "papers", "", "app.log", false),
        FilterDecision::Allow
    );
    let entry = web
        .index
        .get_entry("papers", "", "app.log")?
        .ok_or("missing app.log entry")?;
    assert!(
        entry.local_hash.is_none(),
        "removing matching rule must invalidate Base local_hash"
    );

    // Toggle default-filter off and back on updates both DB and filter_cache bidirectionally.
    let off: VaultExclusionsResponse = expect_json(
        web.send_json(
            "POST",
            "/api/v1/vaults/papers/exclusions/default-filter",
            &json!({ "use_default_filter": false }),
        )
        .await?,
        StatusCode::OK,
    )
    .await?;
    assert!(!off.use_default_filter);
    assert_eq!(
        filter_decision(&web, "papers", "", "node_modules", true),
        FilterDecision::Allow
    );

    let on: VaultExclusionsResponse = expect_json(
        web.send_json(
            "POST",
            "/api/v1/vaults/papers/exclusions/default-filter",
            &json!({ "use_default_filter": true }),
        )
        .await?,
        StatusCode::OK,
    )
    .await?;
    assert!(on.use_default_filter);
    assert!(matches!(
        filter_decision(&web, "papers", "", "node_modules", true),
        FilterDecision::Ignore(_)
    ));
    Ok(())
}

#[tokio::test]
async fn exclusion_update_errors_map_400_404_503_and_enforce_limit() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;

    // Malformed JSON and wrong Content-Type must return 400 JSON (not 422 or 415).
    let bad_json = web
        .send(with_body(
            "POST",
            "/api/v1/vaults/papers/exclusions/add",
            &api_json(),
            "{not json".to_owned(),
        )?)
        .await?;
    expect_error(bad_json, StatusCode::BAD_REQUEST, ApiErrorCode::BadRequest).await?;

    let bad_ct = web
        .send(with_body(
            "POST",
            "/api/v1/vaults/papers/exclusions/add",
            &api(),
            r#"{"pattern":"*.log"}"#.to_owned(),
        )?)
        .await?;
    expect_error(bad_ct, StatusCode::BAD_REQUEST, ApiErrorCode::BadRequest).await?;

    // Invalid rule syntax -> 400.
    for invalid in ["", "a\\b", "a/**", "!neg", "a/"] {
        let resp = web
            .send_json(
                "POST",
                "/api/v1/vaults/papers/exclusions/add",
                &json!({ "pattern": invalid }),
            )
            .await?;
        expect_error(resp, StatusCode::BAD_REQUEST, ApiErrorCode::BadRequest).await?;
    }

    // Missing vault -> 404 for add, remove, and default-filter.
    for (uri, body) in [
        (
            "/api/v1/vaults/unknown/exclusions/add",
            json!({ "pattern": "*.log" }),
        ),
        (
            "/api/v1/vaults/unknown/exclusions/remove",
            json!({ "pattern": "*.log" }),
        ),
        (
            "/api/v1/vaults/unknown/exclusions/default-filter",
            json!({ "use_default_filter": false }),
        ),
    ] {
        let resp = web.send_json("POST", uri, &body).await?;
        expect_error(resp, StatusCode::NOT_FOUND, ApiErrorCode::NotFound).await?;
    }

    // 500-rule cap: duplicate succeeds with 200, 501st returns 400 bad_request.
    for idx in 0..MAX_EXCLUSION_RULES {
        web.index
            .add_exclusion("papers", &format!("rule-{idx:03}"))?;
    }
    let dup_at_cap: VaultExclusionsResponse = expect_json(
        web.send_json(
            "POST",
            "/api/v1/vaults/papers/exclusions/add",
            &json!({ "pattern": "RULE-000" }),
        )
        .await?,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(dup_at_cap.rules.len(), MAX_EXCLUSION_RULES);

    let over_cap = web
        .send_json(
            "POST",
            "/api/v1/vaults/papers/exclusions/add",
            &json!({ "pattern": "rule-overflow" }),
        )
        .await?;
    expect_error(over_cap, StatusCode::BAD_REQUEST, ApiErrorCode::BadRequest).await?;

    // After shutdown, writes return 503 unavailable while GET still works.
    web.shutdown.cancel();
    let after_stop = web
        .send_json(
            "POST",
            "/api/v1/vaults/papers/exclusions/remove",
            &json!({ "pattern": "rule-000" }),
        )
        .await?;
    expect_error(
        after_stop,
        StatusCode::SERVICE_UNAVAILABLE,
        ApiErrorCode::Unavailable,
    )
    .await?;
    let still_readable = web.get("/api/v1/vaults/papers/exclusions").await?;
    assert_eq!(still_readable.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn exclusion_change_wakes_live_vault_loop_immediately() -> TestResult {
    let web = Web::start_with(sleepy_config())?;
    let papers = web.vault("papers")?;
    std::fs::write(papers.join("keep.txt"), b"keep")?;
    std::fs::write(papers.join("debug.log"), b"log")?;
    web.index.add_exclusion("papers", "*.log")?;

    let lock = lock_daemon(web.state_dir(), LOCK_WAIT)?;
    let daemon = run_daemon_with_lock(Arc::clone(&web.daemon), &lock, web.shutdown.clone());

    let (stopped, checked) = tokio::join!(Box::pin(daemon), async {
        let checked: TestResult = async {
            eventually("startup round completes with keep.txt only", || {
                web.index
                    .get_vault("papers")
                    .ok()
                    .flatten()
                    .is_some_and(|v| v.last_synced_at_ms.is_some())
            })
            .await?;
            assert!(web.index.get_entry("papers", "", "debug.log")?.is_none());

            let _: VaultExclusionsResponse = expect_json(
                web.send_json(
                    "POST",
                    "/api/v1/vaults/papers/exclusions/remove",
                    &json!({ "pattern": "*.log" }),
                )
                .await?,
                StatusCode::OK,
            )
            .await?;

            eventually("woken round uploads debug.log", || {
                web.index
                    .get_entry("papers", "", "debug.log")
                    .ok()
                    .flatten()
                    .is_some()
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
// 4 & 5. Inbox available_actions and POST /api/v1/inbox/{id}/resolve with exclude_path

async fn resolve_exclude(
    web: &Web,
    issue_id: i64,
) -> TestResult<axum::http::Response<axum::body::Body>> {
    web.send_json(
        "POST",
        &format!("/api/v1/inbox/{issue_id}/resolve"),
        &json!({ "action": "exclude_path" }),
    )
    .await
}

#[tokio::test]
async fn inbox_exposes_and_executes_exclude_path_with_full_error_mapping() -> TestResult {
    let web = Web::start()?;
    web.vault("v1")?;
    web.vault("v2")?;
    web.vault("v3")?;
    let excludable_id = record_excludable_hold(&web, "v1", "tok-1", "build_out", true)?;
    let non_excludable_id = record_excludable_hold(&web, "v2", "tok-2", "docs/old", false)?;
    let requested_id = record_excludable_hold(&web, "v3", "tok-3", "cache", true)?;
    web.index.request_approval(requested_id)?;

    let listed: InboxListResponse =
        expect_json(web.get("/api/v1/inbox").await?, StatusCode::OK).await?;
    let actions_of = |id: i64| -> Vec<InboxAction> {
        listed
            .issues
            .iter()
            .find(|issue| issue.issue_id == id)
            .map(|issue| issue.available_actions.clone())
            .unwrap_or_default()
    };
    assert_eq!(
        actions_of(excludable_id),
        vec![InboxAction::ApproveSync, InboxAction::ExcludePath]
    );
    assert_eq!(
        actions_of(non_excludable_id),
        vec![InboxAction::ApproveSync]
    );
    assert!(
        actions_of(requested_id).is_empty(),
        "requested hold has no actions"
    );

    let resolved: ResolveIssueResponse =
        expect_json(resolve_exclude(&web, excludable_id).await?, StatusCode::OK).await?;
    assert_eq!(
        resolved,
        ResolveIssueResponse {
            issue_id: excludable_id,
            resolved: false,
            follow_up_triggered: true,
        }
    );
    assert_eq!(
        web.index.list_exclusions("v1")?,
        vec!["/build_out".to_owned()]
    );
    assert_eq!(
        web.index
            .get_issue(excludable_id)?
            .ok_or("missing issue")?
            .resolution,
        None
    );
    assert!(matches!(
        filter_decision(&web, "v1", "build_out", "a.o", false),
        FilterDecision::Ignore(_)
    ));

    for blocked_id in [non_excludable_id, requested_id] {
        expect_error(
            resolve_exclude(&web, blocked_id).await?,
            StatusCode::CONFLICT,
            ApiErrorCode::ActionNotAllowed,
        )
        .await?;
    }

    let replacement = record_excludable_hold(&web, "v1", "tok-1b", "build_out", true)?;
    let closed_err = expect_error(
        resolve_exclude(&web, excludable_id).await?,
        StatusCode::CONFLICT,
        ApiErrorCode::IssueClosed,
    )
    .await?;
    assert_eq!(closed_err.replaced_by, Some(replacement));

    expect_error(
        resolve_exclude(&web, 99999).await?,
        StatusCode::NOT_FOUND,
        ApiErrorCode::NotFound,
    )
    .await?;

    web.vault("full")?;
    for idx in 0..MAX_EXCLUSION_RULES {
        web.index.add_exclusion("full", &format!("rule-{idx:03}"))?;
    }
    let full_hold = record_excludable_hold(&web, "full", "tok-full", "overflow_dir", true)?;
    expect_error(
        resolve_exclude(&web, full_hold).await?,
        StatusCode::BAD_REQUEST,
        ApiErrorCode::BadRequest,
    )
    .await?;

    web.shutdown.cancel();
    expect_error(
        resolve_exclude(&web, full_hold).await?,
        StatusCode::SERVICE_UNAVAILABLE,
        ApiErrorCode::Unavailable,
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn exclude_path_wakes_live_vault_loop_and_resolves_hold() -> TestResult {
    let web = Web::start_with_safety(
        sleepy_config(),
        SafetyThresholds {
            max_batch_create_count: 5,
            ..SafetyThresholds::default()
        },
    )?;
    let papers = web.vault("papers")?;
    std::fs::write(papers.join("anchor.txt"), b"stay")?;
    web.sync("papers").await?;
    let build = papers.join("build_out");
    std::fs::create_dir(&build)?;
    for idx in 0..6 {
        std::fs::write(build.join(format!("f{idx:03}.o")), b"x")?;
    }

    let lock = lock_daemon(web.state_dir(), LOCK_WAIT)?;
    let daemon = run_daemon_with_lock(Arc::clone(&web.daemon), &lock, web.shutdown.clone());

    let (stopped, checked) = tokio::join!(Box::pin(daemon), async {
        let checked: TestResult = async {
            eventually("startup round opens an excludable MassCreate hold", || {
                web.index.list_issues(false).is_ok_and(|issues| {
                    issues.iter().any(|issue| {
                        issue.vault_id == "papers"
                            && issue.kind == IssueKind::MassChangeHold
                            && issue.excludable
                    })
                })
            })
            .await?;

            let hold_id = web
                .index
                .list_issues(false)?
                .into_iter()
                .find(|issue| issue.vault_id == "papers" && issue.kind == IssueKind::MassChangeHold)
                .map(|issue| issue.issue_id)
                .ok_or("missing hold issue")?;

            let _: ResolveIssueResponse = expect_json(
                web.send_json(
                    "POST",
                    &format!("/api/v1/inbox/{hold_id}/resolve"),
                    &json!({ "action": "exclude_path" }),
                )
                .await?,
                StatusCode::OK,
            )
            .await?;

            eventually("woken round resolves hold to Completed", || {
                web.index
                    .get_issue(hold_id)
                    .ok()
                    .flatten()
                    .is_some_and(|issue| issue.resolution == Some(IssueResolution::Completed))
            })
            .await?;
            assert!(web.index.get_entry("papers", "", "anchor.txt")?.is_some());
            assert!(
                web.index
                    .get_entry("papers", "build_out", "f000.o")?
                    .is_none()
            );
            Ok(())
        }
        .await;
        web.shutdown.cancel();
        checked
    });
    checked?;
    stopped?;
    Ok(())
}
