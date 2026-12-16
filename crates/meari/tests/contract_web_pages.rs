//! Contract tests for the dashboard's frame and its first screens (docs/modules/frontend/
//! interface.md §3③ 화면 세션, §4② 화면 오류, §9 화면; docs/plans/M4.md "M4-d 설계" and its
//! advisor review, d-01a): the frame every session page shares, the HTMX config, the stylesheet,
//! login notices without actions, the home, inbox, and vaults pages with their forms and
//! targets, escaping of issue and vault text, and error pages and fragments. Pages are not
//! compared whole; requests go straight into the router.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other HTTP layer tests share this setup")]
mod web_support;

use axum::http::StatusCode;
use meari_core::index::{IssueInbox as _, RoundRecord, StateIndex as _};
use serde_json::json;

use web_support::{
    HOST, Page, TestResult, Web, attribute_values, check_fragment, check_frame, check_markup,
    header_value, html_unescape, input_values, request, row, section, tags_with, text,
};

/// Text that must never reach a page as markup.
const MARKUP: &str = "<script>alert(1)</script> & \"q\" 'r'.txt";

async fn ok_page(web: &Web, id: &str, uri: &str) -> TestResult<Page> {
    let page = web.page(id, uri).await?;
    if page.status != StatusCode::OK {
        return Err(format!("{uri}: {} {}", page.status, page.html).into());
    }
    Ok(page)
}

/// The `hx-target` and `hx-swap` of every form in `html` that posts to `post`.
fn form_targets(html: &str, post: &str) -> Vec<(Vec<String>, Vec<String>)> {
    tags_with(html, &format!(" hx-post=\"{post}\""))
        .into_iter()
        .map(|tag| {
            (
                attribute_values(tag, "hx-target"),
                attribute_values(tag, "hx-swap"),
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// The frame (frontend §3④, §9②)

#[tokio::test]
async fn every_session_page_shares_the_frame() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    web.hold("papers", "tok-1")?;
    let id = web.login().await?;
    for uri in ["/", "/inbox", "/vaults"] {
        let page = ok_page(&web, &id, uri).await?;
        check_frame(uri, &page)?;
    }
    Ok(())
}

#[tokio::test]
async fn the_htmx_config_is_the_fixed_literal() -> TestResult {
    let web = Web::start()?;
    let id = web.login().await?;
    let page = ok_page(&web, &id, "/").await?;
    let meta = tags_with(&page.html, " name=\"htmx-config\"");
    let content = meta
        .first()
        .map(|tag| attribute_values(tag, "content"))
        .unwrap_or_default();
    let config: serde_json::Value =
        serde_json::from_str(content.first().ok_or("no htmx-config content")?)?;
    assert_eq!(
        config,
        json!({
            "includeIndicatorStyles": false,
            "allowEval": false,
            "allowScriptTags": false,
            "selfRequestsOnly": true,
            "historyCacheSize": 0,
            "historyRestoreAsHxRequest": false,
            "responseHandling": [
                { "code": "204", "swap": false },
                { "code": "[23]..", "swap": true },
                {
                    "code": "[45]..",
                    "swap": true,
                    "error": true,
                    "target": "#messages",
                    "swapOverride": "innerHTML"
                },
                { "code": "...", "swap": false }
            ]
        }),
        "the whole config, since HTMX merges it shallowly"
    );
    Ok(())
}

#[tokio::test]
async fn the_stylesheet_loads_without_a_session_and_pulls_in_nothing() -> TestResult {
    let web = Web::start()?;
    let response = web
        .send(request("GET", "/assets/meari.css", &[("host", HOST)])?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = header_value(response.headers(), "content-type")
        .unwrap_or_default()
        .to_owned();
    assert!(content_type.starts_with("text/css"), "{content_type}");
    let css = text(response).await?;
    assert!(!css.trim().is_empty(), "a stylesheet");
    let lower = css.to_ascii_lowercase();
    assert!(!lower.contains("url("), "no outside resource (CSP)");
    assert!(!lower.contains("@import"), "no import (CSP)");
    Ok(())
}

#[tokio::test]
async fn the_favicon_loads_without_a_session() -> TestResult {
    let web = Web::start()?;
    let response = web
        .send(request("GET", "/assets/favicon.svg", &[("host", HOST)])?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = header_value(response.headers(), "content-type")
        .unwrap_or_default()
        .to_owned();
    assert!(content_type.starts_with("image/svg+xml"), "{content_type}");
    let svg = text(response).await?;
    assert!(svg.contains("<svg"), "{svg}");
    Ok(())
}

#[tokio::test]
async fn login_notices_offer_no_action() -> TestResult {
    let web = Web::start()?;
    let notice = web.send(request("GET", "/", &[("host", HOST)])?).await?;
    assert_eq!(notice.status(), StatusCode::UNAUTHORIZED);
    let notice = text(notice).await?;
    let expired = web
        .send(request("GET", "/login?code=unknown", &[("host", HOST)])?)
        .await?;
    assert_eq!(expired.status(), StatusCode::FORBIDDEN);
    let expired = text(expired).await?;
    for (what, html) in [("login notice", &notice), ("expired login", &expired)] {
        assert!(html.contains("meari dashboard"), "{what}: says what to run");
        assert!(
            attribute_values(html, "hx-post").is_empty(),
            "{what}: no action"
        );
        assert!(
            !html.to_ascii_lowercase().contains("<form"),
            "{what}: no form"
        );
        check_markup(what, html)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Home, inbox, and vaults (frontend §9①)

/// Vaults `papers` (held), `notes` (an open conflict), and `drafts` (a closed conflict).
fn issues() -> TestResult<(Web, i64, i64, i64)> {
    let web = Web::start()?;
    web.vault("papers")?;
    web.vault("notes")?;
    web.vault("drafts")?;
    let closed = web.conflict("drafts", "old (conflict pc-b).txt")?;
    web.index.acknowledge(closed)?;
    let conflict = web.conflict("notes", "a (conflict pc-b).txt")?;
    let hold = web.hold("papers", "tok-1")?;
    Ok((web, hold, conflict, closed))
}

#[tokio::test]
async fn home_shows_each_vault_and_the_open_issues_with_their_forms() -> TestResult {
    let (web, hold, conflict, closed) = issues()?;
    let id = web.login().await?;

    let page = ok_page(&web, &id, "/").await?;
    let links = attribute_values(&page.html, "href");
    for vault in ["papers", "notes", "drafts"] {
        let browse = format!("/vaults/{vault}/browse");
        assert!(
            links.iter().any(|link| link == &browse),
            "{vault} sidebar browse link missing: {links:?}"
        );
    }
    assert!(
        page.html.contains("Index of vault://"),
        "vault-first landing renders the first vault's file index"
    );
    assert!(
        page.html.contains("보류"),
        "held vault state is surfaced on the landing page"
    );
    assert!(
        row(&page.html, &format!("issue-{closed}")).is_none(),
        "closed issues are not on the home page"
    );
    for (issue, action) in [(hold, "approve_sync"), (conflict, "acknowledge")] {
        let issue_row = row(&page.html, &format!("issue-{issue}")).ok_or("issue row")?;
        assert_eq!(input_values(issue_row, "action"), [action], "#{issue}");
        assert_eq!(
            form_targets(issue_row, &format!("/inbox/{issue}/resolve")),
            [(
                vec![format!("#issue-{issue}")],
                vec!["outerHTML".to_owned()]
            )],
            "#{issue}: the answer replaces the row"
        );
    }
    Ok(())
}

#[tokio::test]
async fn the_inbox_lists_every_issue_with_forms_only_for_allowed_actions() -> TestResult {
    let (web, hold, conflict, closed) = issues()?;
    let requested = web.hold("notes", "tok-2")?;
    web.index.request_approval(requested)?;
    let id = web.login().await?;

    let page = ok_page(&web, &id, "/inbox").await?;
    let expected = [
        (hold, vec!["approve_sync"]),
        (conflict, vec!["acknowledge"]),
        (requested, vec![]),
        (closed, vec![]),
    ];
    for (issue, actions) in expected {
        let issue_row =
            row(&page.html, &format!("issue-{issue}")).ok_or(format!("no row for #{issue}"))?;
        assert_eq!(
            input_values(issue_row, "action"),
            actions,
            "#{issue}: {issue_row}"
        );
        let forms = form_targets(issue_row, &format!("/inbox/{issue}/resolve"));
        assert_eq!(forms.len(), actions.len(), "#{issue}: one form per action");
        for (target, swap) in forms {
            assert_eq!(target, [format!("#issue-{issue}")]);
            assert_eq!(swap, ["outerHTML"]);
        }
    }
    Ok(())
}

#[tokio::test]
async fn the_vaults_page_links_each_vault_and_offers_the_connect_form() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    web.vault("notes")?;
    let id = web.login().await?;

    let page = ok_page(&web, &id, "/vaults").await?;
    assert_eq!(page.html.matches("id=\"vaults\"").count(), 1);
    let rows = section(&page.html, "id=\"vaults\"", "</tbody>").ok_or("no vault rows")?;
    let links = attribute_values(&page.html, "href");
    for vault in ["papers", "notes"] {
        assert!(
            row(rows, &format!("vault-{vault}")).is_some(),
            "{vault} row"
        );
        for view in ["browse", "trash"] {
            let prefix = format!("/vaults/{vault}/{view}");
            assert!(
                links.iter().any(|link| link.starts_with(&prefix)),
                "{prefix} link: {links:?}"
            );
        }
    }
    assert_eq!(
        form_targets(&page.html, "/vaults"),
        [(vec!["#vaults".to_owned()], vec!["beforeend".to_owned()])],
        "a new vault row goes at the end of the list"
    );
    let form = section(&page.html, "hx-post=\"/vaults\"", "</form>").ok_or("no connect form")?;
    let names = attribute_values(form, "name");
    for field in ["vault_id", "local_path"] {
        assert!(
            names.contains(&field.to_owned()),
            "{field} field: {names:?}"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Escaping (frontend §9②)

#[tokio::test]
async fn issue_and_vault_text_is_escaped() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    web.vault("notes")?;
    web.conflict("papers", MARKUP)?;
    web.index.record_round(
        "notes",
        &RoundRecord::Failed {
            message: "<b>boom</b> & more".to_owned(),
        },
    )?;
    web.index
        .set_watch_error("notes", Some("<i>no watch</i>"))?;
    let id = web.login().await?;

    for uri in ["/", "/inbox", "/vaults"] {
        let page = ok_page(&web, &id, uri).await?;
        for raw in ["<script>alert", "<b>boom", "<i>no watch"] {
            assert!(!page.html.contains(raw), "{uri}: {raw} as markup");
        }
    }
    let home = ok_page(&web, &id, "/").await?;
    assert!(
        html_unescape(&home.html).contains("<b>boom</b> & more"),
        "the last error is shown, escaped"
    );
    assert!(
        html_unescape(&home.html).contains("<i>no watch</i>"),
        "so is the watch error"
    );
    let inbox = ok_page(&web, &id, "/inbox").await?;
    assert!(
        html_unescape(&inbox.html).contains(MARKUP),
        "the issue path is shown, escaped"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Errors (frontend §4②)

#[tokio::test]
async fn screen_errors_are_pages_and_htmx_errors_are_fragments() -> TestResult {
    let web = Web::start()?;
    let id = web.login().await?;
    for (uri, status) in [
        ("/nope", StatusCode::NOT_FOUND),
        ("/logout", StatusCode::METHOD_NOT_ALLOWED),
        ("/%3Cscript%3E", StatusCode::NOT_FOUND),
    ] {
        let page = web.page(&id, uri).await?;
        assert_eq!(page.status, status, "{uri}");
        assert!(page.is_document(), "{uri}: an error page");
        assert!(page.content_type.starts_with("text/html"), "{uri}");
        assert!(
            !page.html.contains("<script>"),
            "{uri}: nothing reflected as markup"
        );
        check_markup(uri, &page.html)?;

        let fragment = web.fragment(&id, uri).await?;
        assert_eq!(fragment.status, status, "{uri} (htmx)");
        check_fragment(uri, &fragment)?;
    }
    Ok(())
}
