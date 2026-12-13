//! Contract tests for emptying a trash from the dashboard and the JSON API: the trash threshold
//! issue's actions, `approve_gc`, and withdrawing a request by acknowledging
//! (docs/modules/frontend/interface.md §7①②, §9①; docs/plans/M5.md "M5-e 설계" 6).
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other HTTP layer tests share this setup")]
mod web_support;

use axum::body::Body;
use axum::http::{Response, StatusCode};
use meari_core::api::{
    ApiErrorCode, InboxAction, InboxIssueDto, InboxListResponse, ResolveIssueResponse,
};
use meari_core::index::{IssueInbox as _, IssueKind, IssueResolution};
use serde_json::json;

use web_support::{
    Page, TestResult, Web, check_fragment, expect_error, expect_json, input_values, row,
};

async fn listed(web: &Web, issue_id: i64) -> TestResult<InboxIssueDto> {
    let list: InboxListResponse = expect_json(
        web.get("/api/v1/inbox?include_resolved=true").await?,
        StatusCode::OK,
    )
    .await?;
    list.issues
        .into_iter()
        .find(|issue| issue.issue_id == issue_id)
        .ok_or_else(|| format!("issue #{issue_id} is not listed").into())
}

async fn resolve(web: &Web, issue_id: i64, action: &str) -> TestResult<Response<Body>> {
    web.send_json(
        "POST",
        &format!("/api/v1/inbox/{issue_id}/resolve"),
        &json!({ "action": action }),
    )
    .await
}

fn expect_page(page: &Page, status: StatusCode) -> TestResult {
    if page.status != status {
        return Err(format!("expected {status}, got {}: {}", page.status, page.html).into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// JSON API (frontend §7①②)

#[tokio::test]
async fn a_trash_issue_offers_emptying_and_acknowledging() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let trash = web.trash_issue("papers")?;

    let issue = listed(&web, trash).await?;
    assert_eq!(issue.kind, IssueKind::TrashThreshold);
    assert_eq!(issue.target_path, "");
    assert!(!issue.approval_requested);
    assert_eq!(
        issue.available_actions,
        vec![InboxAction::ApproveGc, InboxAction::Acknowledge]
    );
    Ok(())
}

#[tokio::test]
async fn approve_gc_records_the_request_once_and_hides_the_actions() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let trash = web.trash_issue("papers")?;
    let expected = ResolveIssueResponse {
        issue_id: trash,
        resolved: false,
        follow_up_triggered: true,
    };

    let first: ResolveIssueResponse =
        expect_json(resolve(&web, trash, "approve_gc").await?, StatusCode::OK).await?;
    assert_eq!(first, expected);
    let pending = web.index.pending_gc_approvals()?;
    assert_eq!(
        pending
            .iter()
            .map(|issue| issue.issue_id)
            .collect::<Vec<_>>(),
        vec![trash]
    );
    assert!(
        web.index.pending_approvals()?.is_empty(),
        "an approve_gc is not a sync approval"
    );
    let issue = listed(&web, trash).await?;
    assert!(issue.approval_requested);
    assert_eq!(issue.resolution, None);
    assert_eq!(
        issue.available_actions,
        Vec::<InboxAction>::new(),
        "the daemon is about to empty it"
    );

    let again: ResolveIssueResponse =
        expect_json(resolve(&web, trash, "approve_gc").await?, StatusCode::OK).await?;
    assert_eq!(again, expected, "asking again changes nothing");
    Ok(())
}

#[tokio::test]
async fn acknowledging_a_requested_trash_issue_withdraws_the_request() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let trash = web.trash_issue("papers")?;
    let _requested: ResolveIssueResponse =
        expect_json(resolve(&web, trash, "approve_gc").await?, StatusCode::OK).await?;

    let acknowledged: ResolveIssueResponse =
        expect_json(resolve(&web, trash, "acknowledge").await?, StatusCode::OK).await?;
    assert_eq!(
        acknowledged,
        ResolveIssueResponse {
            issue_id: trash,
            resolved: true,
            follow_up_triggered: false,
        }
    );
    assert!(web.index.pending_gc_approvals()?.is_empty(), "withdrawn");
    let issue = listed(&web, trash).await?;
    assert_eq!(issue.resolution, Some(IssueResolution::Acknowledged));
    assert!(!issue.approval_requested);
    Ok(())
}

#[tokio::test]
async fn actions_a_trash_issue_does_not_allow_are_409() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let trash = web.trash_issue("papers")?;

    for action in ["approve_sync", "exclude_path"] {
        let response = resolve(&web, trash, action).await?;
        let error = expect_error(
            response,
            StatusCode::CONFLICT,
            ApiErrorCode::ActionNotAllowed,
        )
        .await
        .map_err(|error| format!("{action}: {error}"))?;
        assert_eq!(error.replaced_by, None);
    }
    let issue = listed(&web, trash).await?;
    assert!(!issue.approval_requested);
    assert_eq!(issue.resolution, None);

    // Closed comes before what the kind allows.
    let _acknowledged: ResolveIssueResponse =
        expect_json(resolve(&web, trash, "acknowledge").await?, StatusCode::OK).await?;
    let response = resolve(&web, trash, "approve_gc").await?;
    let error = expect_error(response, StatusCode::CONFLICT, ApiErrorCode::IssueClosed).await?;
    assert_eq!(error.replaced_by, None);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Dashboard (frontend §9①)

#[tokio::test]
async fn the_inbox_page_offers_an_empty_trash_button() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let trash = web.trash_issue("papers")?;
    let id = web.login().await?;

    for uri in ["/", "/inbox"] {
        let page = web.page(&id, uri).await?;
        expect_page(&page, StatusCode::OK)?;
        let issue_row = row(&page.html, &format!("issue-{trash}")).ok_or("no issue row")?;
        assert_eq!(
            input_values(issue_row, "action"),
            vec!["approve_gc".to_owned(), "acknowledge".to_owned()],
            "{uri}: {issue_row}"
        );
        assert!(issue_row.contains("Empty trash"), "{uri}: {issue_row}");
    }
    Ok(())
}

#[tokio::test]
async fn emptying_from_the_page_returns_the_changed_row() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let trash = web.trash_issue("papers")?;
    let id = web.login().await?;

    let page = web
        .submit(
            &id,
            &format!("/inbox/{trash}/resolve"),
            &[("action", "approve_gc")],
        )
        .await?;
    expect_page(&page, StatusCode::OK)?;
    check_fragment("an approve_gc answer", &page)?;
    assert!(
        page.html
            .trim_start()
            .starts_with(&format!("<tr id=\"issue-{trash}\"")),
        "the fragment is the row it replaces: {}",
        page.html
    );
    let issue_row = row(&page.html, &format!("issue-{trash}")).ok_or("no issue row")?;
    assert!(
        input_values(issue_row, "action").is_empty(),
        "a requested trash issue offers no button: {issue_row}"
    );
    let issue = web.index.get_issue(trash)?.ok_or("issue gone")?;
    assert!(issue.approval_requested);
    assert_eq!(issue.resolution, None);

    // A hold still refuses approve_gc from the page.
    web.vault("notes")?;
    let hold = web.hold("notes", "tok-1")?;
    let refused = web
        .submit(
            &id,
            &format!("/inbox/{hold}/resolve"),
            &[("action", "approve_gc")],
        )
        .await?;
    expect_page(&refused, StatusCode::CONFLICT)?;
    check_fragment("a refused approve_gc", &refused)?;
    Ok(())
}
