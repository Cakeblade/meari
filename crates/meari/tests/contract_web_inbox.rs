//! Contract tests for the JSON API of the issue inbox and for the request rules every JSON path
//! shares (docs/modules/frontend/interface.md §4① 오류 형식, §5③ 미룬 경로, §7 이슈 보관함;
//! docs/plans/M4.md "M4-c 설계", c-02a). Requests go straight into the router (`oneshot`) on
//! real time; the HTTP layer has its own connection to the state database, as in the daemon.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other HTTP layer tests share this setup")]
mod web_support;

use axum::body::Body;
use axum::http::{Response, StatusCode};
use meari_core::api::{
    ApiErrorCode, InboxAction, InboxIssueDto, InboxListResponse, ResolveIssueResponse,
};
use meari_core::index::{IssueInbox as _, IssueKind, IssueResolution, StateIndex as _};
use serde_json::json;

use web_support::{
    TestResult, Web, api, api_json, expect_error, expect_json, header_value, request, with_body,
};

const MIB: usize = 1024 * 1024;

/// A named request: method, URI, headers, and body.
type Case<'a> = (&'a str, &'a str, &'a str, Vec<(&'a str, &'a str)>, &'a str);

async fn inbox(web: &Web, query: &str) -> TestResult<Vec<InboxIssueDto>> {
    let list: InboxListResponse = expect_json(
        web.get(&format!("/api/v1/inbox{query}")).await?,
        StatusCode::OK,
    )
    .await?;
    Ok(list.issues)
}

async fn resolve(web: &Web, issue_id: i64, action: &str) -> TestResult<Response<Body>> {
    resolve_at(web, &issue_id.to_string(), action).await
}

async fn resolve_at(web: &Web, issue_id: &str, action: &str) -> TestResult<Response<Body>> {
    web.send_json(
        "POST",
        &format!("/api/v1/inbox/{issue_id}/resolve"),
        &json!({ "action": action }),
    )
    .await
}

// ---------------------------------------------------------------------------------------------
// Inbox list (frontend §7①)

#[tokio::test]
async fn the_inbox_lists_open_issues_newest_first_with_their_actions() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    web.vault("notes")?;
    web.vault("drafts")?;
    let conflict = web.conflict("papers", "a (conflict pc-b).txt")?;
    let hold = web.hold("notes", "tok-1")?;
    let requested = web.hold("papers", "tok-2")?;
    web.index.request_approval(requested)?;
    let closed = web.conflict("drafts", "b (conflict pc-b).txt")?;
    web.index.acknowledge(closed)?;

    let open = inbox(&web, "").await?;
    let summary: Vec<_> = open
        .iter()
        .map(|issue| {
            (
                issue.issue_id,
                issue.kind,
                issue.approval_requested,
                issue.resolution,
                issue.available_actions.clone(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (requested, IssueKind::MassChangeHold, true, None, vec![]),
            (
                hold,
                IssueKind::MassChangeHold,
                false,
                None,
                vec![InboxAction::ApproveSync]
            ),
            (
                conflict,
                IssueKind::Conflict,
                false,
                None,
                vec![InboxAction::Acknowledge]
            ),
        ],
        "open issues only, newest first; a requested hold waits for its round"
    );
    let first = open.first().ok_or("no issue")?;
    assert_eq!(first.vault_id, "papers");
    assert_eq!(first.target_path, "project/build_out");
    assert!(!first.detail_msg.is_empty(), "the detail is shown");
    assert!(first.created_at_ms > 0);

    assert_eq!(inbox(&web, "?include_resolved=false").await?, open);

    let all = inbox(&web, "?include_resolved=true").await?;
    let newest = all.first().ok_or("no issue")?;
    assert_eq!(newest.issue_id, closed);
    assert_eq!(newest.resolution, Some(IssueResolution::Acknowledged));
    assert!(
        newest.available_actions.is_empty(),
        "closed issues allow nothing"
    );
    assert_eq!(all.get(1..), Some(open.as_slice()));
    Ok(())
}

#[tokio::test]
async fn a_superseded_hold_is_listed_as_superseded() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let old = web.hold("papers", "tok-1")?;
    let new = web.hold("papers", "tok-2")?;

    let all = inbox(&web, "?include_resolved=true").await?;
    let ids: Vec<_> = all.iter().map(|issue| issue.issue_id).collect();
    assert_eq!(ids, [new, old]);
    let old_issue = all.get(1).ok_or("no old issue")?;
    assert_eq!(old_issue.resolution, Some(IssueResolution::Superseded));
    assert!(
        old_issue.available_actions.is_empty(),
        "closed issues allow nothing"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Approve and acknowledge (frontend §7②)

#[tokio::test]
async fn approve_sync_records_the_request_and_leaves_the_issue_open() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let hold = web.hold("papers", "tok-1")?;
    let expected = ResolveIssueResponse {
        issue_id: hold,
        resolved: false,
        follow_up_triggered: true,
    };

    let first: ResolveIssueResponse =
        expect_json(resolve(&web, hold, "approve_sync").await?, StatusCode::OK).await?;
    assert_eq!(first, expected);
    let issue = web.index.get_issue(hold)?.ok_or("issue gone")?;
    assert!(issue.approval_requested);
    assert_eq!(issue.resolution, None, "the daemon's round closes it");

    let again: ResolveIssueResponse =
        expect_json(resolve(&web, hold, "approve_sync").await?, StatusCode::OK).await?;
    assert_eq!(again, expected, "a repeated approval is the same");

    let listed = inbox(&web, "").await?;
    let listed = listed.first().ok_or("no issue")?;
    assert!(listed.approval_requested);
    assert!(
        listed.available_actions.is_empty(),
        "a requested hold waits for its round"
    );
    Ok(())
}

#[tokio::test]
async fn acknowledge_closes_a_conflict() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let conflict = web.conflict("papers", "a (conflict pc-b).txt")?;

    let resolved: ResolveIssueResponse = expect_json(
        resolve(&web, conflict, "acknowledge").await?,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(
        resolved,
        ResolveIssueResponse {
            issue_id: conflict,
            resolved: true,
            follow_up_triggered: false,
        }
    );
    let issue = web.index.get_issue(conflict)?.ok_or("issue gone")?;
    assert_eq!(issue.resolution, Some(IssueResolution::Acknowledged));

    let again = resolve(&web, conflict, "acknowledge").await?;
    let error = expect_error(again, StatusCode::CONFLICT, ApiErrorCode::IssueClosed).await?;
    assert_eq!(error.replaced_by, None);
    Ok(())
}

#[tokio::test]
async fn actions_the_issue_does_not_allow_are_409() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    web.vault("notes")?;
    let conflict = web.conflict("papers", "a (conflict pc-b).txt")?;
    let hold = web.hold("notes", "tok-1")?;

    let cases = [
        (hold, "acknowledge"),
        (hold, "exclude_path"),
        (hold, "approve_gc"),
        (conflict, "approve_sync"),
        (conflict, "exclude_path"),
        (conflict, "approve_gc"),
    ];
    for (issue_id, action) in cases {
        let response = resolve(&web, issue_id, action).await?;
        let error = expect_error(
            response,
            StatusCode::CONFLICT,
            ApiErrorCode::ActionNotAllowed,
        )
        .await
        .map_err(|error| format!("#{issue_id} {action}: {error}"))?;
        assert_eq!(error.replaced_by, None);
    }
    let hold = web.index.get_issue(hold)?.ok_or("issue gone")?;
    assert!(!hold.approval_requested);
    assert_eq!(hold.resolution, None);
    let conflict = web.index.get_issue(conflict)?.ok_or("issue gone")?;
    assert_eq!(conflict.resolution, None);
    Ok(())
}

#[tokio::test]
async fn a_superseded_hold_names_its_replacement() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let old = web.hold("papers", "tok-1")?;
    let new = web.hold("papers", "tok-2")?;
    assert_ne!(old, new, "a changed judgment opens a new hold");

    for action in ["approve_sync", "acknowledge", "exclude_path"] {
        let response = resolve(&web, old, action).await?;
        let error = expect_error(response, StatusCode::CONFLICT, ApiErrorCode::IssueClosed)
            .await
            .map_err(|error| format!("{action}: {error}"))?;
        assert_eq!(
            error.replaced_by,
            Some(new),
            "{action}: closed comes before not allowed, and names the open hold"
        );
    }
    let old_issue = web.index.get_issue(old)?.ok_or("issue gone")?;
    assert!(!old_issue.approval_requested);

    // A completed round closes the open hold as completed: closed, replaced by nothing, and the
    // superseded one has no open hold left to name.
    web.conflict("papers", "a (conflict pc-b).txt")?;
    let response = resolve(&web, new, "approve_sync").await?;
    let error = expect_error(response, StatusCode::CONFLICT, ApiErrorCode::IssueClosed).await?;
    assert_eq!(error.replaced_by, None, "completed, not replaced");
    let response = resolve(&web, old, "approve_sync").await?;
    let error = expect_error(response, StatusCode::CONFLICT, ApiErrorCode::IssueClosed).await?;
    assert_eq!(error.replaced_by, None, "no hold is open now");
    Ok(())
}

#[tokio::test]
async fn an_unknown_issue_is_404() -> TestResult {
    let web = Web::start()?;
    for issue_id in ["999", "0", "-1"] {
        for action in ["approve_sync", "acknowledge", "exclude_path"] {
            let response = resolve_at(&web, issue_id, action).await?;
            expect_error(response, StatusCode::NOT_FOUND, ApiErrorCode::NotFound)
                .await
                .map_err(|error| format!("#{issue_id} {action}: {error}"))?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Unreadable requests and the body limit (frontend §4①)

#[tokio::test]
async fn unreadable_requests_are_400_api_errors() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let issue = web.conflict("papers", "a (conflict pc-b).txt")?;
    let resolve_uri = format!("/api/v1/inbox/{issue}/resolve");
    let text_plain = {
        let mut headers = api();
        headers.push(("content-type", "text/plain"));
        headers
    };
    let acknowledge = r#"{"action":"acknowledge"}"#;

    let cases: Vec<Case<'_>> = vec![
        (
            "broken JSON",
            "POST",
            &resolve_uri,
            api_json(),
            r#"{"action":"#,
        ),
        ("no content type", "POST", &resolve_uri, api(), acknowledge),
        (
            "a text content type",
            "POST",
            &resolve_uri,
            text_plain,
            acknowledge,
        ),
        (
            "an unknown action",
            "POST",
            &resolve_uri,
            api_json(),
            r#"{"action":"delete_everything"}"#,
        ),
        ("a missing action", "POST", &resolve_uri, api_json(), "{}"),
        (
            "a body that is no object",
            "POST",
            &resolve_uri,
            api_json(),
            "[]",
        ),
        (
            "an issue id that is no number",
            "POST",
            "/api/v1/inbox/abc/resolve",
            api_json(),
            acknowledge,
        ),
        (
            "an issue id beyond 64 bits",
            "POST",
            "/api/v1/inbox/99999999999999999999/resolve",
            api_json(),
            acknowledge,
        ),
        (
            "a flag that is no boolean",
            "GET",
            "/api/v1/inbox?include_resolved=maybe",
            api(),
            "",
        ),
    ];
    for (case, method, uri, headers, body) in cases {
        let response = web
            .send(with_body(method, uri, &headers, body.to_owned())?)
            .await?;
        assert_eq!(
            header_value(response.headers(), "content-type"),
            Some("application/json"),
            "{case}"
        );
        let error = expect_error(response, StatusCode::BAD_REQUEST, ApiErrorCode::BadRequest)
            .await
            .map_err(|error| format!("{case}: {error}"))?;
        assert_eq!(error.replaced_by, None, "{case}");
        assert!(!error.message.is_empty(), "{case}");
    }
    let issue = web.index.get_issue(issue)?.ok_or("issue gone")?;
    assert_eq!(issue.resolution, None, "nothing was acknowledged");
    Ok(())
}

/// `{"action":"acknowledge"}` padded with spaces to `len` bytes (still valid JSON).
fn padded_body(len: usize) -> String {
    let body = r#"{"action":"acknowledge"}"#;
    format!("{body}{}", " ".repeat(len.saturating_sub(body.len())))
}

#[tokio::test]
async fn bodies_up_to_4_mib_are_read_and_larger_ones_are_400() -> TestResult {
    let web = Web::start()?;
    let uri = "/api/v1/inbox/999/resolve";

    // Past axum's default limit of 2 MiB, and exactly 4,194,304 bytes.
    for len in [3 * MIB, 4 * MIB] {
        let response = web
            .send(with_body("POST", uri, &api_json(), padded_body(len))?)
            .await?;
        expect_error(response, StatusCode::NOT_FOUND, ApiErrorCode::NotFound)
            .await
            .map_err(|error| format!("{len} bytes are read: {error}"))?;
    }
    let response = web
        .send(with_body(
            "POST",
            uri,
            &api_json(),
            padded_body(4 * MIB + 1),
        )?)
        .await?;
    expect_error(response, StatusCode::BAD_REQUEST, ApiErrorCode::BadRequest).await?;
    Ok(())
}

#[tokio::test]
async fn other_methods_on_inbox_paths_are_405() -> TestResult {
    let web = Web::start()?;
    for (method, uri) in [
        ("POST", "/api/v1/inbox"),
        ("DELETE", "/api/v1/inbox"),
        ("GET", "/api/v1/inbox/1/resolve"),
        ("PUT", "/api/v1/inbox/1/resolve"),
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

// ---------------------------------------------------------------------------------------------
// Deferred paths and shutdown (frontend §5③, §2①)

#[tokio::test]
async fn deferred_paths_are_501() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let listing = web.get("/api/v1/remote-vaults").await?;
    expect_error(
        listing,
        StatusCode::NOT_IMPLEMENTED,
        ApiErrorCode::NotImplemented,
    )
    .await?;
    for vault in ["papers", "unknown"] {
        let response = web
            .send(request(
                "DELETE",
                &format!("/api/v1/vaults/{vault}"),
                &api(),
            )?)
            .await?;
        expect_error(
            response,
            StatusCode::NOT_IMPLEMENTED,
            ApiErrorCode::NotImplemented,
        )
        .await?;
    }
    assert!(web.index.get_vault("papers")?.is_some(), "still connected");
    Ok(())
}

#[tokio::test]
async fn after_shutdown_inbox_writes_are_503_and_reads_still_work() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let issue = web.conflict("papers", "a (conflict pc-b).txt")?;
    web.shutdown.cancel();

    let writes = [
        resolve(&web, issue, "acknowledge").await?,
        web.send(request("DELETE", "/api/v1/vaults/papers", &api())?)
            .await?,
    ];
    for response in writes {
        let error = expect_error(
            response,
            StatusCode::SERVICE_UNAVAILABLE,
            ApiErrorCode::Unavailable,
        )
        .await?;
        assert!(!error.message.is_empty(), "the error says why");
    }
    let issue = web.index.get_issue(issue)?.ok_or("issue gone")?;
    assert_eq!(issue.resolution, None, "nothing was acknowledged");
    assert_eq!(inbox(&web, "").await?.len(), 1);
    let listing = web.get("/api/v1/remote-vaults").await?;
    expect_error(
        listing,
        StatusCode::NOT_IMPLEMENTED,
        ApiErrorCode::NotImplemented,
    )
    .await?;
    Ok(())
}
