//! Contract tests for the dashboard's write screens (docs/modules/frontend/interface.md §3③ 화면
//! 쓰기, §4② 화면 오류, §9 화면; docs/plans/M4.md "M4-d 설계" and its advisor review, d-02):
//! forms that approve, acknowledge, connect a vault, and restore chosen trash items, answered
//! with fragments for the element they replace. The trash items go back by the tokens the trash
//! page hands out, odd names, line breaks, and names that look encoded included.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other HTTP layer tests share this setup")]
mod web_support;

use std::path::Path;

use axum::http::StatusCode;
use meari_core::index::{IssueInbox as _, IssueResolution, StateIndex as _};
use meari_core::model::join_rel_path;

use web_support::{
    Page, TestResult, Web, check_fragment, daemon_remote, form_body, input_values, item_token,
    normalized, request, row, trash_manifest, trashed, with_body, write,
};

/// A name with everything a form value must survive: markup, quotes, `&`, `#`, `?`, `%`, `+`,
/// spaces, a line break, and Hangul.
const ODD: &str = "a&b <c> \"d\" 'e' #f ?g %h +i j\nk 한글";

/// A form post: URI, fields, and the expected status.
type Case<'a> = (String, Vec<(&'a str, &'a str)>, StatusCode);

const RESTORE: &str = "/vaults/papers/trash/restore";

fn expect(page: &Page, status: StatusCode) -> TestResult {
    if page.status != status {
        return Err(format!("expected {status}, got {}: {}", page.status, page.html).into());
    }
    check_fragment("a write answer", page)
}

fn path_text(path: &Path) -> TestResult<&str> {
    Ok(path.to_str().ok_or("non-UTF-8 path")?)
}

/// A write with every header a screen write needs but with this content type and raw body.
async fn submit_raw(
    web: &Web,
    id: &str,
    uri: &str,
    content_type: &str,
    body: String,
) -> TestResult<Page> {
    let mut headers = write(id);
    headers.push(("content-type", content_type.to_owned()));
    let response = web.send(with_body("POST", uri, &headers, body)?).await?;
    let status = response.status();
    let content_type = web_support::header_value(response.headers(), "content-type")
        .unwrap_or_default()
        .to_owned();
    Ok(Page {
        status,
        content_type,
        html: web_support::text(response).await?,
    })
}

// ---------------------------------------------------------------------------------------------
// Approve and acknowledge (frontend §9①, §7②)

#[tokio::test]
async fn approving_returns_the_changed_row() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let hold = web.hold("papers", "tok-1")?;
    let id = web.login().await?;

    let page = web
        .submit(
            &id,
            &format!("/inbox/{hold}/resolve"),
            &[("action", "approve_sync")],
        )
        .await?;
    expect(&page, StatusCode::OK)?;
    assert!(
        page.html
            .trim_start()
            .starts_with(&format!("<tr id=\"issue-{hold}\"")),
        "the fragment is the row it replaces: {}",
        page.html
    );
    let issue_row = row(&page.html, &format!("issue-{hold}")).ok_or("no issue row")?;
    assert!(
        input_values(issue_row, "action").is_empty(),
        "a requested hold offers no action: {issue_row}"
    );
    let issue = web.index.get_issue(hold)?.ok_or("issue gone")?;
    assert!(issue.approval_requested);
    assert_eq!(issue.resolution, None);
    Ok(())
}

#[tokio::test]
async fn acknowledging_returns_the_closed_row() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let conflict = web.conflict("papers", "a (conflict pc-b).txt")?;
    let id = web.login().await?;

    let page = web
        .submit(
            &id,
            &format!("/inbox/{conflict}/resolve"),
            &[("action", "acknowledge")],
        )
        .await?;
    expect(&page, StatusCode::OK)?;
    assert!(
        page.html
            .trim_start()
            .starts_with(&format!("<tr id=\"issue-{conflict}\"")),
        "{}",
        page.html
    );
    let issue_row = row(&page.html, &format!("issue-{conflict}")).ok_or("no issue row")?;
    assert!(input_values(issue_row, "action").is_empty(), "{issue_row}");
    let issue = web.index.get_issue(conflict)?.ok_or("issue gone")?;
    assert_eq!(issue.resolution, Some(IssueResolution::Acknowledged));
    Ok(())
}

#[tokio::test]
async fn refused_or_unreadable_resolutions_are_error_fragments() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    web.vault("notes")?;
    let hold = web.hold("papers", "tok-1")?;
    let closed = web.conflict("notes", "a (conflict pc-b).txt")?;
    web.index.acknowledge(closed)?;
    let id = web.login().await?;

    let cases: [Case<'_>; 6] = [
        (
            format!("/inbox/{hold}/resolve"),
            vec![("action", "acknowledge")],
            StatusCode::CONFLICT,
        ),
        (
            format!("/inbox/{closed}/resolve"),
            vec![("action", "acknowledge")],
            StatusCode::CONFLICT,
        ),
        (
            "/inbox/999/resolve".to_owned(),
            vec![("action", "acknowledge")],
            StatusCode::NOT_FOUND,
        ),
        (
            format!("/inbox/{hold}/resolve"),
            vec![("action", "delete")],
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("/inbox/{hold}/resolve"),
            vec![],
            StatusCode::BAD_REQUEST,
        ),
        (
            "/inbox/abc/resolve".to_owned(),
            vec![("action", "acknowledge")],
            StatusCode::BAD_REQUEST,
        ),
    ];
    for (uri, form, status) in cases {
        let page = web.submit(&id, &uri, &form).await?;
        expect(&page, status).map_err(|error| format!("{uri} {form:?}: {error}"))?;
    }
    let hold = web.index.get_issue(hold)?.ok_or("issue gone")?;
    assert!(!hold.approval_requested);
    assert_eq!(hold.resolution, None);
    Ok(())
}

#[tokio::test]
async fn unreadable_form_bodies_are_400_fragments() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let hold = web.hold("papers", "tok-1")?;
    let id = web.login().await?;
    let uri = format!("/inbox/{hold}/resolve");

    let json = submit_raw(
        &web,
        &id,
        &uri,
        "application/json",
        r#"{"action":"approve_sync"}"#.to_owned(),
    )
    .await?;
    expect(&json, StatusCode::BAD_REQUEST).map_err(|error| format!("JSON body: {error}"))?;

    let mut huge = "action=approve_sync&pad=".to_owned();
    huge.push_str(&"a".repeat(4 * 1024 * 1024));
    let oversized = submit_raw(&web, &id, &uri, "application/x-www-form-urlencoded", huge).await?;
    expect(&oversized, StatusCode::BAD_REQUEST)
        .map_err(|error| format!("4 MiB + 1 form: {error}"))?;

    let issue = web.index.get_issue(hold)?.ok_or("issue gone")?;
    assert!(!issue.approval_requested, "nothing was approved");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Connecting a vault (frontend §9①, §5②)

#[tokio::test]
async fn connecting_returns_the_new_vault_row() -> TestResult {
    let web = Web::start()?;
    let folder = web.folder("Papers Folder")?;
    let id = web.login().await?;

    let page = web
        .submit(
            &id,
            "/vaults",
            &[("vault_id", "papers"), ("local_path", path_text(&folder)?)],
        )
        .await?;
    expect(&page, StatusCode::CREATED)?;
    assert!(
        page.html
            .trim_start()
            .starts_with("<tr id=\"vault-papers\""),
        "the fragment is the new row: {}",
        page.html
    );
    let record = web.index.get_vault("papers")?.ok_or("not registered")?;
    assert_eq!(record.remote, daemon_remote());
    assert_eq!(record.local_path, normalized(&folder)?);
    assert!(record.filter_preset, "the default filter is always on");
    Ok(())
}

#[tokio::test]
async fn refused_connections_are_error_fragments() -> TestResult {
    let web = Web::start()?;
    let papers = web.vault("papers")?;
    let other = web.folder("other")?;
    let id = web.login().await?;
    let other = path_text(&other)?.to_owned();
    let missing = web.root().join("missing");
    let missing = path_text(&missing)?.to_owned();
    let papers = path_text(&papers)?.to_owned();

    let cases = [
        (
            vec![("vault_id", "Bad Id"), ("local_path", other.as_str())],
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![("vault_id", "notes"), ("local_path", "relative")],
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![("vault_id", "notes"), ("local_path", missing.as_str())],
            StatusCode::BAD_REQUEST,
        ),
        (vec![("vault_id", "notes")], StatusCode::BAD_REQUEST),
        (
            vec![("vault_id", "papers"), ("local_path", other.as_str())],
            StatusCode::CONFLICT,
        ),
        (
            vec![("vault_id", "again"), ("local_path", papers.as_str())],
            StatusCode::CONFLICT,
        ),
    ];
    for (form, status) in cases {
        let page = web.submit(&id, "/vaults", &form).await?;
        expect(&page, status).map_err(|error| format!("{form:?}: {error}"))?;
    }
    let ids: Vec<_> = web
        .index
        .list_vaults()?
        .into_iter()
        .map(|vault| vault.vault_id)
        .collect();
    assert_eq!(ids, ["papers"]);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Restoring chosen trash items (frontend §9①·②, §6④)

/// Vault `papers` whose trash holds `2026/a.pdf`, `<ODD>/<ODD>.txt`, the root item
/// `root:+name.txt`, `%41/100%25`, and `2026/a+b.pdf`, with their blobs.
async fn trash_vault() -> TestResult<Web> {
    let web = Web::start()?;
    web.vault("papers")?;
    let blob = web.put_blob(b"content").await?;
    web.put_manifest(
        "papers",
        &trash_manifest(vec![
            trashed("2026", "a.pdf", &blob, 7, 5_000),
            trashed(ODD, &format!("{ODD}.txt"), &blob, 7, 7_000),
            trashed("", "root:+name.txt", &blob, 7, 6_000),
            trashed("%41", "100%25", &blob, 7, 4_000),
            trashed("2026", "a+b.pdf", &blob, 7, 3_000),
        ]),
    )
    .await?;
    Ok(web)
}

async fn manifest_files(web: &Web) -> TestResult<Vec<String>> {
    let manifest = web.manifest("papers").await?.ok_or("no manifest")?;
    let mut files: Vec<String> = manifest
        .entries
        .iter()
        .filter(|entry| !entry.is_dir)
        .map(|entry| join_rel_path(&entry.parent_dir, &entry.name))
        .collect();
    files.sort();
    Ok(files)
}

#[tokio::test]
async fn the_trash_page_tokens_restore_exactly_their_items() -> TestResult {
    let web = trash_vault().await?;
    let id = web.login().await?;

    let listing = web.page(&id, "/vaults/papers/trash").await?;
    let tokens = input_values(&listing.html, "item");
    assert_eq!(tokens.len(), 5, "{tokens:?}");
    let form: Vec<(&str, &str)> = tokens
        .iter()
        .map(|token| ("item", token.as_str()))
        .collect();
    let page = web.submit(&id, RESTORE, &form).await?;
    expect(&page, StatusCode::OK)?;
    assert!(page.html.contains("restored"), "{}", page.html);
    assert!(
        !page.html.contains("<c>"),
        "names are escaped in the result"
    );

    let mut expected = vec![
        "2026/a.pdf".to_owned(),
        format!("{ODD}/{ODD}.txt"),
        "root:+name.txt".to_owned(),
        "%41/100%25".to_owned(),
        "2026/a+b.pdf".to_owned(),
    ];
    expected.sort();
    assert_eq!(
        manifest_files(&web).await?,
        expected,
        "every odd byte, the line break, and every name that looks encoded survived"
    );
    Ok(())
}

#[tokio::test]
async fn tokens_decode_strictly_but_accept_either_hex_case_and_raw_characters() -> TestResult {
    let web = trash_vault().await?;
    let id = web.login().await?;
    let form = [
        // Lower-case hex for the dot.
        ("item", "5000:2026:a%2epdf"),
        // A raw `+` stays a plus (the token decoder is not a form decoder).
        ("item", "3000:2026:a+b.pdf"),
        // Keys other than `item` are ignored.
        ("other", "whatever"),
    ];

    let page = web.submit(&id, RESTORE, &form).await?;
    expect(&page, StatusCode::OK)?;
    assert_eq!(manifest_files(&web).await?, ["2026/a+b.pdf", "2026/a.pdf"]);
    Ok(())
}

#[tokio::test]
async fn one_chosen_item_restores_alone() -> TestResult {
    let web = trash_vault().await?;
    let id = web.login().await?;
    let token = item_token("2026", "a.pdf", 5_000);

    let page = web
        .submit(&id, RESTORE, &[("item", token.as_str())])
        .await?;
    expect(&page, StatusCode::OK)?;
    assert_eq!(manifest_files(&web).await?, ["2026/a.pdf"]);

    let gone = web
        .submit(&id, RESTORE, &[("item", "-5:2026:a.pdf")])
        .await?;
    expect(&gone, StatusCode::OK).map_err(|error| format!("a negative time parses: {error}"))?;
    assert!(gone.html.contains("not_found") || gone.html.contains("not found"));
    Ok(())
}

#[tokio::test]
async fn bad_tokens_and_empty_choices_are_400_fragments() -> TestResult {
    let web = trash_vault().await?;
    let id = web.login().await?;
    let cases: [Vec<(&str, &str)>; 9] = [
        vec![],
        vec![("other", "5000:2026:a.pdf")],
        vec![("item", "")],
        vec![("item", "abc")],
        vec![("item", "5000:2026")],
        vec![("item", "x:2026:a.pdf")],
        vec![("item", "5000:%ZZ:a.pdf")],
        vec![("item", "5000:%FF:a.pdf")],
        vec![("item", "5000:2026:a.pdf:extra")],
    ];
    for form in cases {
        let page = web.submit(&id, RESTORE, &form).await?;
        expect(&page, StatusCode::BAD_REQUEST).map_err(|error| format!("{form:?}: {error}"))?;
    }
    assert!(
        manifest_files(&web).await?.is_empty(),
        "nothing was restored"
    );
    Ok(())
}

#[tokio::test]
async fn screen_writes_need_htmx_and_the_same_origin() -> TestResult {
    let web = trash_vault().await?;
    let id = web.login().await?;
    let body = form_body(&[("item", &item_token("2026", "a.pdf", 5_000))]);
    let form_type = (
        "content-type",
        "application/x-www-form-urlencoded".to_owned(),
    );

    let mut no_htmx = write(&id);
    no_htmx.retain(|(name, _)| *name != "hx-request");
    no_htmx.push(form_type.clone());
    let mut no_origin = write(&id);
    no_origin.retain(|(name, _)| *name != "origin");
    no_origin.push(form_type);
    for headers in [no_htmx, no_origin] {
        let response = web
            .send(with_body("POST", RESTORE, &headers, body.clone())?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    let response = web.send(request("GET", RESTORE, &write(&id))?).await?;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(
        manifest_files(&web).await?.is_empty(),
        "nothing was restored"
    );
    Ok(())
}
