//! Contract tests for M7-d dashboard screens: `/vaults/{vault_id}/exclusions*`,
//! `/` and `/inbox` `[Exclude path]` buttons with `hx-confirm`, and `/vaults` +
//! `/remote-vaults` `Exclusions` links and optional `no_default_filter` checkbox
//! (`docs/modules/frontend/interface.md` §3③④·§4②·§9①②③; `docs/plans/M7.md` "M7-d 설계 (v2)").
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other HTTP layer tests share this setup")]
mod web_support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use meari_core::builtin::MAX_EXCLUSION_RULES;
use meari_core::daemon::{FilterContext, FilterDecision, PathFilter as _};
use meari_core::index::{
    IndexMutation, IssueInbox as _, IssueKind, IssueResolution, RoundRecord, StateIndex as _,
};
use meari_core::model::{EntryRecord, SyncStatus, TaggedHash, hash_algo};
use meari_core::policy::SafetyThresholds;
use meari_engine::daemon::runtime::{RuntimeConfig, run_daemon_with_lock};
use meari_engine::daemon::schedule::SchedulerConfig;
use meari_engine::lock::{LOCK_WAIT, lock_daemon};

use web_support::{
    HOST, Page, TestResult, Web, attribute_values, check_fragment, check_frame, check_markup,
    eventually, header_value, html_unescape, input_values, request, row, section, session,
    tags_with, text, trash_manifest, with_body, write,
};

const HOUR: Duration = Duration::from_secs(3_600);
const SPECIAL_RULE: &str = "a&b=1 \"c\" 'd' <e> ?f #g +1 %41 100%25 한글";

fn path_text(path: &Path) -> TestResult<&str> {
    path.to_str()
        .ok_or_else(|| format!("non-UTF-8 path {}", path.display()).into())
}

fn quiet_config() -> RuntimeConfig {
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

async fn ok_page(web: &Web, id: &str, uri: &str) -> TestResult<Page> {
    let page = web.page(id, uri).await?;
    if page.status != StatusCode::OK {
        return Err(format!("{uri}: {} {}", page.status, page.html).into());
    }
    Ok(page)
}

fn expect_fragment(page: &Page, status: StatusCode) -> TestResult {
    if page.status != status {
        return Err(format!("expected {status}, got {}: {}", page.status, page.html).into());
    }
    check_fragment("screen fragment", page)
}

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
    let content_type = header_value(response.headers(), "content-type")
        .unwrap_or_default()
        .to_owned();
    Ok(Page {
        status,
        content_type,
        html: text(response).await?,
    })
}

fn record_hold(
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

fn synced_entry(parent_dir: &str, name: &str) -> EntryRecord {
    EntryRecord {
        parent_dir: parent_dir.to_owned(),
        name: name.to_owned(),
        is_dir: false,
        base_hash: Some(TaggedHash::new(hash_algo::BLAKE3, vec![1_u8; 32])),
        local_hash: Some(TaggedHash::new(hash_algo::BLAKE3, vec![1_u8; 32])),
        size: 12,
        mtime_ns: 1_760_000_000_000_000_000,
        status: SyncStatus::Synced,
    }
}

fn form_tag<'a>(html: &'a str, post: &str) -> TestResult<&'a str> {
    let tags = tags_with(html, &format!(" hx-post=\"{post}\""));
    match tags.as_slice() {
        [tag] => Ok(tag),
        other => Err(format!("expected 1 form posting to {post}, got {}", other.len()).into()),
    }
}

fn assert_unique_ids(uri: &str, html: &str) -> TestResult {
    let mut ids = attribute_values(html, "id");
    let total = ids.len();
    ids.sort();
    ids.dedup();
    if ids.len() != total {
        return Err(format!("{uri}: duplicate ids in {ids:?}").into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 1. Frame, methods, auth, guard errors, and shutdown

#[tokio::test]
async fn exclusions_page_frame_methods_and_guard_errors() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let id = web.login().await?;

    let page = ok_page(&web, &id, "/vaults/papers/exclusions").await?;
    check_frame("/vaults/papers/exclusions", &page)?;
    assert_unique_ids("/vaults/papers/exclusions", &page.html)?;
    assert!(
        page.html.contains("id=\"default-filter\""),
        "missing #default-filter section"
    );
    assert!(
        page.html.contains("id=\"exclusion-rules\""),
        "missing #exclusion-rules section"
    );
    let df_form = form_tag(&page.html, "/vaults/papers/exclusions/default-filter")?;
    assert_eq!(
        attribute_values(df_form, "hx-target"),
        ["#default-filter"],
        "{df_form}"
    );
    assert_eq!(attribute_values(df_form, "hx-swap"), ["outerHTML"]);
    let add_form = form_tag(&page.html, "/vaults/papers/exclusions/add")?;
    assert_eq!(
        attribute_values(add_form, "hx-target"),
        ["#exclusion-rules"],
        "{add_form}"
    );
    assert_eq!(attribute_values(add_form, "hx-swap"), ["outerHTML"]);

    // HEAD on GET page -> 405 with empty body.
    let head = web
        .send(request("HEAD", "/vaults/papers/exclusions", &session(&id))?)
        .await?;
    assert_eq!(head.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(text(head).await?.is_empty(), "HEAD body must be empty");

    // GET on POST-only routes -> 405 (page for normal GET, fragment for HTMX GET).
    for uri in [
        "/vaults/papers/exclusions/add",
        "/vaults/papers/exclusions/remove",
        "/vaults/papers/exclusions/default-filter",
    ] {
        let p = web.page(&id, uri).await?;
        assert_eq!(p.status, StatusCode::METHOD_NOT_ALLOWED, "{uri}");
        assert!(p.is_document(), "{uri}: error page");
        let f = web.fragment(&id, uri).await?;
        expect_fragment(&f, StatusCode::METHOD_NOT_ALLOWED)?;
    }

    // Missing vault -> 404 (page vs HTMX fragment).
    let missing_page = web.page(&id, "/vaults/ghost/exclusions").await?;
    assert_eq!(missing_page.status, StatusCode::NOT_FOUND);
    assert!(missing_page.is_document());
    let missing_frag = web.fragment(&id, "/vaults/ghost/exclusions").await?;
    expect_fragment(&missing_frag, StatusCode::NOT_FOUND)?;

    check_exclusions_guard_and_shutdown(&web, &id).await?;
    Ok(())
}

async fn check_exclusions_guard_and_shutdown(web: &Web, id: &str) -> TestResult {
    // Unauthenticated GET -> 401; HTMX GET -> 401 with HX-Refresh: true.
    let unauth = web
        .send(request(
            "GET",
            "/vaults/papers/exclusions",
            &[("host", HOST)],
        )?)
        .await?;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    let unauth_htmx = web
        .send(request(
            "GET",
            "/vaults/papers/exclusions",
            &[("host", HOST), ("hx-request", "true")],
        )?)
        .await?;
    assert_eq!(unauth_htmx.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        header_value(unauth_htmx.headers(), "hx-refresh"),
        Some("true")
    );

    // POST missing HX-Request -> 403 error page; POST with HX-Request missing Origin -> 403 fragment.
    let mut no_hx = session(id);
    no_hx.push(("origin", format!("http://{HOST}")));
    no_hx.push((
        "content-type",
        "application/x-www-form-urlencoded".to_owned(),
    ));
    let res_no_hx = web
        .send(with_body(
            "POST",
            "/vaults/papers/exclusions/add",
            &no_hx,
            "pattern=foo".to_owned(),
        )?)
        .await?;
    assert_eq!(res_no_hx.status(), StatusCode::FORBIDDEN);
    assert!(
        text(res_no_hx)
            .await?
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("<!doctype html>"),
        "missing HX-Request returns an error page"
    );

    let mut no_origin = session(id);
    no_origin.push(("hx-request", "true".to_owned()));
    no_origin.push((
        "content-type",
        "application/x-www-form-urlencoded".to_owned(),
    ));
    let res_no_origin = web
        .send(with_body(
            "POST",
            "/vaults/papers/exclusions/add",
            &no_origin,
            "pattern=foo".to_owned(),
        )?)
        .await?;
    let origin_page = Page {
        status: res_no_origin.status(),
        content_type: header_value(res_no_origin.headers(), "content-type")
            .unwrap_or_default()
            .to_owned(),
        html: text(res_no_origin).await?,
    };
    expect_fragment(&origin_page, StatusCode::FORBIDDEN)?;

    // Shutdown -> POST returns 503 HTML fragment.
    web.shutdown.cancel();
    let shutting = web
        .submit(id, "/vaults/papers/exclusions/add", &[("pattern", "*.log")])
        .await?;
    expect_fragment(&shutting, StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 2. `/` and `/inbox` `[Exclude path]` buttons, `hx-confirm`, and resolve fragment

#[tokio::test]
async fn home_and_inbox_render_exclude_path_with_escaped_hx_confirm_only_when_excludable()
-> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    web.vault("notes")?;
    web.vault("drafts")?;
    web.vault("archive")?;

    let root_hold = record_hold(&web, "papers", "tok-1", "build_out", true)?;
    let nested_path = "a/b & \"c\" <d>";
    let nested_hold = record_hold(&web, "notes", "tok-2", nested_path, true)?;
    let non_excl = record_hold(&web, "drafts", "tok-3", "", false)?;
    let requested = record_hold(&web, "archive", "tok-4", "cache", true)?;
    web.index.request_approval(requested)?;

    let id = web.login().await?;
    for uri in ["/", "/inbox"] {
        let page = ok_page(&web, &id, uri).await?;
        check_markup(uri, &page.html)?;
        assert!(!page.html.contains("<d>"), "{uri}: raw markup leaked");

        let root_row = row(&page.html, &format!("issue-{root_hold}")).ok_or("root_hold row")?;
        assert_eq!(
            input_values(root_row, "action"),
            ["approve_sync", "exclude_path"],
            "{uri}: root_hold actions"
        );
        assert!(root_row.contains("경로 제외"), "{root_row}");
        let root_confirms = attribute_values(root_row, "hx-confirm");
        assert!(
            root_confirms.iter().any(|c| c.contains("/build_out")),
            "{uri}: confirm must show rooted rule /build_out: {root_confirms:?}"
        );

        let nested_row =
            row(&page.html, &format!("issue-{nested_hold}")).ok_or("nested_hold row")?;
        let nested_confirms = attribute_values(nested_row, "hx-confirm");
        assert!(
            nested_confirms.iter().any(|c| c.contains(nested_path)),
            "{uri}: confirm must show multi-segment rule: {nested_confirms:?}"
        );

        let non_excl_row = row(&page.html, &format!("issue-{non_excl}")).ok_or("non_excl row")?;
        assert_eq!(input_values(non_excl_row, "action"), ["approve_sync"]);

        let req_row = row(&page.html, &format!("issue-{requested}")).ok_or("requested row")?;
        assert_eq!(input_values(req_row, "action"), Vec::<String>::new());
    }
    Ok(())
}

#[tokio::test]
async fn inbox_exclude_resolve_returns_re_evaluating_row_without_buttons_and_handles_errors()
-> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    web.vault("notes")?;
    let hold = record_hold(&web, "papers", "tok-1", "build_out", true)?;
    let non_excl = record_hold(&web, "notes", "tok-2", "", false)?;
    let id = web.login().await?;

    // No daemon loop running -> deterministic immediate fragment: status updated, actions cleared.
    let page = web
        .submit(
            &id,
            &format!("/inbox/{hold}/resolve"),
            &[("action", "exclude_path")],
        )
        .await?;
    expect_fragment(&page, StatusCode::OK)?;
    let issue_row = row(&page.html, &format!("issue-{hold}")).ok_or("issue row")?;
    assert!(
        issue_row.contains("제외 규칙 추가됨 · 재평가 중"),
        "expected re-evaluating status: {issue_row}"
    );
    assert_eq!(
        input_values(issue_row, "action"),
        Vec::<String>::new(),
        "buttons must be cleared immediately after exclude: {issue_row}"
    );
    assert_eq!(web.index.list_exclusions("papers")?, vec!["/build_out"]);
    assert!(matches!(
        filter_decision(&web, "papers", "", "build_out", true),
        FilterDecision::Ignore(_)
    ));

    // Errors: non-excludable (409), approval requested (409), closed (409), 500-rule cap (400).
    let refused_non_excl = web
        .submit(
            &id,
            &format!("/inbox/{non_excl}/resolve"),
            &[("action", "exclude_path")],
        )
        .await?;
    expect_fragment(&refused_non_excl, StatusCode::CONFLICT)?;

    web.index.request_approval(hold)?;
    let refused_req = web
        .submit(
            &id,
            &format!("/inbox/{hold}/resolve"),
            &[("action", "exclude_path")],
        )
        .await?;
    expect_fragment(&refused_req, StatusCode::CONFLICT)?;

    // Replace hold so `hold` becomes Superseded (closed) -> 409.
    let _new_hold = record_hold(&web, "papers", "tok-3", "other_dir", true)?;
    let refused_closed = web
        .submit(
            &id,
            &format!("/inbox/{hold}/resolve"),
            &[("action", "exclude_path")],
        )
        .await?;
    expect_fragment(&refused_closed, StatusCode::CONFLICT)?;

    // Fill 500 rules on `notes` and try excluding a distinct 501st path -> 400 fragment.
    for idx in 0..MAX_EXCLUSION_RULES {
        web.index
            .add_exclusion("notes", &format!("rule-{idx:03}"))?;
    }
    let overflow_hold = record_hold(&web, "notes", "tok-4", "overflow_dir", true)?;
    let overflow = web
        .submit(
            &id,
            &format!("/inbox/{overflow_hold}/resolve"),
            &[("action", "exclude_path")],
        )
        .await?;
    expect_fragment(&overflow, StatusCode::BAD_REQUEST)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbox_exclude_resolve_wakes_live_daemon_and_completes_hold() -> TestResult {
    let web = Web::start_with_safety(
        quiet_config(),
        SafetyThresholds {
            max_batch_create_count: 5,
            ..SafetyThresholds::default()
        },
    )?;
    let vault_dir = web.vault("papers")?;
    std::fs::write(vault_dir.join("anchor.txt"), b"anchor")?;
    web.sync("papers").await?;

    let build_out = vault_dir.join("build_out");
    std::fs::create_dir_all(&build_out)?;
    for idx in 0..6 {
        std::fs::write(build_out.join(format!("f{idx:03}.dat")), b"x")?;
    }
    let id = web.login().await?;

    let lock = lock_daemon(web.state_dir(), LOCK_WAIT)?;
    let daemon = run_daemon_with_lock(Arc::clone(&web.daemon), &lock, web.shutdown.clone());
    let (stopped, checked) = tokio::join!(Box::pin(daemon), async {
        let result = async {
            let mut hold_id = None;
            eventually("daemon opens excludable hold", || {
                hold_id = web
                    .index
                    .list_issues(false)
                    .ok()
                    .and_then(|list| {
                        list.into_iter().find(|i| {
                            i.vault_id == "papers"
                                && i.kind == IssueKind::MassChangeHold
                                && i.excludable
                        })
                    })
                    .map(|i| i.issue_id);
                hold_id.is_some()
            })
            .await?;
            let hold_id = hold_id.ok_or("hold missing")?;

            let page = web
                .submit(
                    &id,
                    &format!("/inbox/{hold_id}/resolve"),
                    &[("action", "exclude_path")],
                )
                .await?;
            expect_fragment(&page, StatusCode::OK)?;

            eventually("daemon resolves hold to Completed", || {
                web.index
                    .get_issue(hold_id)
                    .ok()
                    .flatten()
                    .is_some_and(|i| i.resolution == Some(IssueResolution::Completed))
            })
            .await?;
            TestResult::Ok(())
        }
        .await;
        web.shutdown.cancel();
        result
    });
    checked?;
    stopped?;
    assert_eq!(web.index.list_exclusions("papers")?, vec!["/build_out"]);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 3. `/vaults` and `/remote-vaults` links, `no_default_filter` checkbox, and ID uniqueness

#[tokio::test]
async fn vaults_and_remote_vaults_expose_exclusions_links_and_no_default_filter_checkbox()
-> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    for name in ["papers", "remote_only", "default-filter", "exclusion-rules"] {
        web.put_manifest(name, &trash_manifest(Vec::new())).await?;
    }
    web.vault("default-filter")?;
    web.vault("exclusion-rules")?;
    let id = web.login().await?;

    let vaults_page = ok_page(&web, &id, "/vaults").await?;
    assert_unique_ids("/vaults", &vaults_page.html)?;
    assert!(
        attribute_values(&vaults_page.html, "href")
            .iter()
            .any(|href| href == "/vaults/papers/exclusions"),
        "missing /vaults/papers/exclusions link"
    );
    let connect_form =
        section(&vaults_page.html, "hx-post=\"/vaults\"", "</form>").ok_or("connect form")?;
    assert!(
        attribute_values(connect_form, "name").contains(&"no_default_filter".to_owned()),
        "missing no_default_filter checkbox on /vaults"
    );

    let remote_page = ok_page(&web, &id, "/remote-vaults").await?;
    assert_unique_ids("/remote-vaults", &remote_page.html)?;
    assert!(
        attribute_values(&remote_page.html, "href")
            .iter()
            .any(|href| href == "/vaults/papers/exclusions"),
        "missing /vaults/papers/exclusions link on /remote-vaults"
    );
    let remote_form = section(
        &remote_page.html,
        "hx-post=\"/remote-vaults/connect\"",
        "</form>",
    )
    .ok_or("remote connect form")?;
    assert!(
        attribute_values(remote_form, "name").contains(&"no_default_filter".to_owned()),
        "missing no_default_filter checkbox on /remote-vaults"
    );

    check_connect_checkbox_values(&web, &id).await?;
    Ok(())
}

async fn check_connect_checkbox_values(web: &Web, id: &str) -> TestResult {
    let dir_off = web.folder("dir-off")?;
    let dir_on = web.folder("dir-on")?;
    let dir_remote = web.folder("dir-remote")?;
    let dir_bad = web.folder("dir-bad")?;

    // `/vaults` with no_default_filter=true -> filter_preset == false and cache allows node_modules.
    let created_off = web
        .submit(
            id,
            "/vaults",
            &[
                ("vault_id", "off_vault"),
                ("local_path", path_text(&dir_off)?),
                ("no_default_filter", "true"),
            ],
        )
        .await?;
    expect_fragment(&created_off, StatusCode::CREATED)?;
    assert!(
        !web.index
            .get_vault("off_vault")?
            .ok_or("off_vault")?
            .filter_preset
    );
    assert_eq!(
        filter_decision(web, "off_vault", "", "node_modules", true),
        FilterDecision::Allow
    );

    // `/vaults` with no_default_filter=false -> filter_preset == true and cache ignores node_modules.
    let created_on = web
        .submit(
            id,
            "/vaults",
            &[
                ("vault_id", "on_vault"),
                ("local_path", path_text(&dir_on)?),
                ("no_default_filter", "false"),
            ],
        )
        .await?;
    expect_fragment(&created_on, StatusCode::CREATED)?;
    assert!(
        web.index
            .get_vault("on_vault")?
            .ok_or("on_vault")?
            .filter_preset
    );
    assert!(matches!(
        filter_decision(web, "on_vault", "", "node_modules", true),
        FilterDecision::Ignore(_)
    ));

    // `/remote-vaults/connect` with no_default_filter=on -> filter_preset == false.
    let connected_remote = web
        .submit(
            id,
            "/remote-vaults/connect",
            &[
                ("vault_id", "remote_only"),
                ("local_path", path_text(&dir_remote)?),
                ("no_default_filter", "on"),
            ],
        )
        .await?;
    expect_fragment(&connected_remote, StatusCode::OK)?;
    assert!(
        !web.index
            .get_vault("remote_only")?
            .ok_or("remote_only")?
            .filter_preset
    );

    // Invalid checkbox value -> 400 fragment.
    let bad = web
        .submit(
            id,
            "/vaults",
            &[
                ("vault_id", "bad_vault"),
                ("local_path", path_text(&dir_bad)?),
                ("no_default_filter", "bogus"),
            ],
        )
        .await?;
    expect_fragment(&bad, StatusCode::BAD_REQUEST)?;
    assert!(web.index.get_vault("bad_vault")?.is_none());
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 4. `/vaults/{vault_id}/exclusions` add, remove, default-filter fragments & live sync wake

#[tokio::test]
async fn exclusions_forms_round_trip_special_rules_invalidate_hashes_and_reject_bad_inputs()
-> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    web.index.apply_batch(
        "papers",
        &[
            IndexMutation::Upsert(synced_entry("project", "build_out")),
            IndexMutation::Upsert(synced_entry("", "keep.txt")),
        ],
        None,
    )?;
    let id = web.login().await?;

    // Add normalized rule + special characters rule (with spaces, &, =, quotes, <>, ?, #, +, %, Hangul).
    let added = web
        .submit(
            &id,
            "/vaults/papers/exclusions/add",
            &[("pattern", "/project/build_out")],
        )
        .await?;
    expect_fragment(&added, StatusCode::OK)?;
    assert!(added.html.contains("id=\"exclusion-rules\""));
    assert_eq!(
        web.index.list_exclusions("papers")?,
        vec!["project/build_out"]
    );
    assert!(matches!(
        filter_decision(&web, "papers", "project", "build_out", false),
        FilterDecision::Ignore(_)
    ));

    let added_special = web
        .submit(
            &id,
            "/vaults/papers/exclusions/add",
            &[("pattern", SPECIAL_RULE)],
        )
        .await?;
    expect_fragment(&added_special, StatusCode::OK)?;
    assert!(
        !added_special.html.contains("<e>"),
        "rule text must be HTML-escaped"
    );
    assert!(html_unescape(&added_special.html).contains(SPECIAL_RULE));
    let hidden_patterns = input_values(&added_special.html, "pattern");
    assert!(
        hidden_patterns.contains(&SPECIAL_RULE.to_owned()),
        "hidden input must preserve exact rule: {hidden_patterns:?}"
    );

    // Round-trip removal using the exact extracted hidden input value.
    let removed_special = web
        .submit(
            &id,
            "/vaults/papers/exclusions/remove",
            &[("pattern", SPECIAL_RULE)],
        )
        .await?;
    expect_fragment(&removed_special, StatusCode::OK)?;
    assert_eq!(
        web.index.list_exclusions("papers")?,
        vec!["project/build_out"]
    );

    // Removing `project/build_out` invalidates its local_hash and restores Allow in cache.
    let removed_norm = web
        .submit(
            &id,
            "/vaults/papers/exclusions/remove",
            &[("pattern", "project/build_out")],
        )
        .await?;
    expect_fragment(&removed_norm, StatusCode::OK)?;
    assert_eq!(web.index.list_exclusions("papers")?, Vec::<String>::new());
    assert_eq!(
        filter_decision(&web, "papers", "project", "build_out", false),
        FilterDecision::Allow
    );
    let entry = web
        .index
        .get_entry("papers", "project", "build_out")?
        .ok_or("entry")?;
    assert_eq!(entry.local_hash, None, "rejoined entry hash invalidated");

    check_default_filter_and_exclusion_errors(&web, &id).await?;
    Ok(())
}

async fn check_default_filter_and_exclusion_errors(web: &Web, id: &str) -> TestResult {
    // Toggle default filter off -> on: #default-filter fragment flips hidden input & cache transitions.
    let off = web
        .submit(
            id,
            "/vaults/papers/exclusions/default-filter",
            &[("use_default_filter", "false")],
        )
        .await?;
    expect_fragment(&off, StatusCode::OK)?;
    assert!(off.html.contains("id=\"default-filter\""));
    assert_eq!(input_values(&off.html, "use_default_filter"), ["true"]);
    assert_eq!(
        filter_decision(web, "papers", "", "node_modules", true),
        FilterDecision::Allow
    );
    let keep = web
        .index
        .get_entry("papers", "", "keep.txt")?
        .ok_or("keep")?;
    assert_eq!(
        keep.local_hash, None,
        "turning off default filter invalidates hashes"
    );

    let on = web
        .submit(
            id,
            "/vaults/papers/exclusions/default-filter",
            &[("use_default_filter", "true")],
        )
        .await?;
    expect_fragment(&on, StatusCode::OK)?;
    assert_eq!(input_values(&on.html, "use_default_filter"), ["false"]);
    assert!(matches!(
        filter_decision(web, "papers", "", "node_modules", true),
        FilterDecision::Ignore(_)
    ));

    // Invalid inputs -> 400 fragments; missing vault -> 404 fragment.
    for bad in ["a//b", "**", "!foo", "/trailing/"] {
        let res = web
            .submit(id, "/vaults/papers/exclusions/add", &[("pattern", bad)])
            .await?;
        expect_fragment(&res, StatusCode::BAD_REQUEST)?;
    }
    let bad_toggle = web
        .submit(
            id,
            "/vaults/papers/exclusions/default-filter",
            &[("use_default_filter", "maybe")],
        )
        .await?;
    expect_fragment(&bad_toggle, StatusCode::BAD_REQUEST)?;

    let bad_pct = submit_raw(
        web,
        id,
        "/vaults/papers/exclusions/add",
        "application/x-www-form-urlencoded",
        "pattern=%ZZ".to_owned(),
    )
    .await?;
    expect_fragment(&bad_pct, StatusCode::BAD_REQUEST)?;

    let wrong_content_type = submit_raw(
        web,
        id,
        "/vaults/papers/exclusions/add",
        "application/json",
        r#"{"pattern":"*.log"}"#.to_owned(),
    )
    .await?;
    expect_fragment(&wrong_content_type, StatusCode::BAD_REQUEST)?;

    let dup_field = submit_raw(
        web,
        id,
        "/vaults/papers/exclusions/add",
        "application/x-www-form-urlencoded",
        "pattern=a&pattern=b".to_owned(),
    )
    .await?;
    expect_fragment(&dup_field, StatusCode::BAD_REQUEST)?;

    let ghost = web
        .submit(id, "/vaults/ghost/exclusions/add", &[("pattern", "*.log")])
        .await?;
    expect_fragment(&ghost, StatusCode::NOT_FOUND)?;

    check_exclusion_limit_fragment(web, id).await?;
    Ok(())
}

async fn check_exclusion_limit_fragment(web: &Web, id: &str) -> TestResult {
    // 500-rule limit: 501st distinct rule -> 400 fragment, duplicate existing rule -> 200 fragment.
    for idx in 0..MAX_EXCLUSION_RULES {
        web.index
            .add_exclusion("papers", &format!("rule-{idx:03}"))?;
    }
    let overflow = web
        .submit(
            id,
            "/vaults/papers/exclusions/add",
            &[("pattern", "rule-overflow")],
        )
        .await?;
    expect_fragment(&overflow, StatusCode::BAD_REQUEST)?;
    let dup_ok = web
        .submit(
            id,
            "/vaults/papers/exclusions/add",
            &[("pattern", "rule-000")],
        )
        .await?;
    expect_fragment(&dup_ok, StatusCode::OK)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_exclusion_from_screen_wakes_live_daemon_and_uploads_file() -> TestResult {
    let web = Web::start_with(quiet_config())?;
    let vault_dir = web.vault("papers")?;
    web.index.add_exclusion("papers", "/hidden.txt")?;
    std::fs::write(vault_dir.join("visible.txt"), b"visible")?;
    std::fs::write(vault_dir.join("hidden.txt"), b"now-synced")?;
    let id = web.login().await?;

    let lock = lock_daemon(web.state_dir(), LOCK_WAIT)?;
    let daemon = run_daemon_with_lock(Arc::clone(&web.daemon), &lock, web.shutdown.clone());
    let (stopped, checked) = tokio::join!(Box::pin(daemon), async {
        let result = async {
            eventually("initial round uploads visible.txt only", || {
                web.index
                    .get_entry("papers", "", "visible.txt")
                    .ok()
                    .flatten()
                    .is_some()
            })
            .await?;
            if web.index.get_entry("papers", "", "hidden.txt")?.is_some() {
                return Err("hidden.txt should be excluded initially".into());
            }

            let removed = web
                .submit(
                    &id,
                    "/vaults/papers/exclusions/remove",
                    &[("pattern", "/hidden.txt")],
                )
                .await?;
            expect_fragment(&removed, StatusCode::OK)?;

            eventually("woken daemon uploads hidden.txt", || {
                web.index
                    .get_entry("papers", "", "hidden.txt")
                    .ok()
                    .flatten()
                    .is_some()
            })
            .await?;
            TestResult::Ok(())
        }
        .await;
        web.shutdown.cancel();
        result
    });
    checked?;
    stopped?;
    Ok(())
}
