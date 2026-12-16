//! Contract tests for the remote vault screen and disconnecting from the screen
//! (docs/modules/frontend/interface.md §9① 경로 표, §9② 표식, §9③ 금지 속성, §5②;
//! docs/plans/M6.md "M6-b 설계" b-02): the `/remote-vaults` page with a connect form for each
//! vault this device lacks, the connect fragment that replaces the row's device cell, and the
//! disconnect form on each `/vaults` row whose answer is an empty `200`. Requests go straight
//! into the router on real time; the disconnect tests run the daemon in-process.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other HTTP layer tests share this setup")]
mod web_support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use meari_core::index::StateIndex as _;
use meari_engine::daemon::runtime::{RuntimeConfig, run_daemon_with_lock};
use meari_engine::daemon::schedule::SchedulerConfig;
use meari_engine::lock::{LOCK_WAIT, lock_daemon};

use web_support::{
    Failure, Page, Point, TestResult, Web, attribute_values, check_fragment, check_frame,
    check_markup, daemon_remote, eventually, form_body, html_unescape, input_values, normalized,
    request, row, section, tags_with, trash_manifest, with_body, write,
};

const PAGE: &str = "/remote-vaults";
const CONNECT: &str = "/remote-vaults/connect";
const HOUR: Duration = Duration::from_secs(3_600);

fn path_text(path: &Path) -> TestResult<&str> {
    Ok(path.to_str().ok_or("non-UTF-8 path")?)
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
    check_fragment("a write answer", page)
}

/// The element that opens with `id="<id>"`, up to the next `</td>` (one table cell).
fn cell<'a>(html: &'a str, id: &str) -> Option<&'a str> {
    let marker = format!("id=\"{id}\"");
    let from = html.find(&marker)?;
    let start = html.get(..from)?.rfind('<')?;
    let after = html.get(start..)?;
    let to = after.find("</td>")? + "</td>".len();
    after.get(..to)
}

/// One start tag in `html` that posts to `post`.
fn form_tag<'a>(html: &'a str, post: &str) -> TestResult<&'a str> {
    let tags = tags_with(html, &format!(" hx-post=\"{post}\""));
    match tags.as_slice() {
        [tag] => Ok(tag),
        other => Err(format!("{} forms posting to {post}", other.len()).into()),
    }
}

fn expect_attribute(tag: &str, name: &str, value: &str) -> TestResult {
    let values = attribute_values(tag, name);
    if values != [value] {
        return Err(format!("{name} of {tag}: {values:?}, expected {value:?}").into());
    }
    Ok(())
}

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

/// Runs `body` next to the daemon of `web` once it has recorded a round of `papers` (its
/// supervisor then listens for removals), then shuts both down.
async fn with_daemon(web: &Web, body: impl AsyncFnOnce() -> TestResult) -> TestResult {
    let lock = lock_daemon(web.state_dir(), LOCK_WAIT)?;
    let daemon = run_daemon_with_lock(Arc::clone(&web.daemon), &lock, web.shutdown.clone());
    let (stopped, checked) = tokio::join!(Box::pin(daemon), async {
        let checked = async {
            eventually("the first round of papers is recorded", || {
                web.index
                    .get_vault("papers")
                    .ok()
                    .flatten()
                    .is_some_and(|vault| vault.last_synced_at_ms.is_some())
            })
            .await?;
            body().await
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
// The navigation (frontend §9②)

#[tokio::test]
async fn every_frame_page_links_the_remote_vaults() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let id = web.login().await?;
    // `check_frame` requires the `/remote-vaults` link from M6-b-02 on.
    for uri in [
        "/",
        "/inbox",
        "/vaults",
        PAGE,
        "/vaults/papers/browse",
        "/vaults/papers/trash",
    ] {
        let page = ok_page(&web, &id, uri).await?;
        check_frame(uri, &page)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The remote vault page (frontend §9①·②, §5②)

#[tokio::test]
async fn the_page_shows_the_bucket_and_a_row_per_remote_vault() -> TestResult {
    let web = Web::start()?;
    // A folder name with characters the page must escape.
    let papers = web.folder("a&b 'c'")?;
    web.register("papers", &papers, &daemon_remote())?;
    for vault in ["papers", "notes"] {
        web.put_manifest(vault, &trash_manifest(Vec::new())).await?;
    }
    let id = web.login().await?;

    let page = ok_page(&web, &id, PAGE).await?;
    let remote = daemon_remote();
    let text = html_unescape(&page.html);
    assert!(text.contains(remote.bucket()), "the bucket is shown");
    assert!(text.contains(remote.endpoint()), "the endpoint is shown");
    assert_eq!(page.html.matches("id=\"remotes\"").count(), 1);
    let rows = section(&page.html, "id=\"remotes\"", "</tbody>").ok_or("no remote rows")?;
    let notes_at = rows.find("id=\"remote-notes\"").ok_or("no notes row")?;
    let papers_at = rows.find("id=\"remote-papers\"").ok_or("no papers row")?;
    assert!(notes_at < papers_at, "rows are in vault id order");

    // Connected here: the folder and a link to browse it, no connect form.
    let connected = cell(rows, "device-papers").ok_or("no papers device cell")?;
    assert!(
        html_unescape(connected).contains(&normalized(&papers)?),
        "the folder is shown: {connected}"
    );
    assert!(
        !connected.contains("a&b"),
        "the folder is escaped: {connected}"
    );
    assert!(
        attribute_values(connected, "href")
            .iter()
            .any(|link| link == "/vaults/papers/browse"),
        "a browse link: {connected}"
    );
    assert!(tags_with(connected, "hx-post").is_empty(), "{connected}");

    // Not connected here: the connect form, aimed at its own cell.
    let other = cell(rows, "device-notes").ok_or("no notes device cell")?;
    let form = form_tag(other, CONNECT)?;
    expect_attribute(form, "hx-target", "#device-notes")?;
    expect_attribute(form, "hx-swap", "outerHTML")?;
    assert_eq!(input_values(other, "vault_id"), ["notes"], "{other}");
    assert!(
        !tags_with(other, " name=\"local_path\"").is_empty(),
        "a local path field: {other}"
    );
    let row_html = row(rows, "remote-notes").ok_or("no notes row")?;
    assert!(row_html.contains("id=\"device-notes\""));
    Ok(())
}

/// Element ids never collide with vault ids: a vault may be named like a container (frontend §9②,
/// M6-b-02). A collision would let a swap aimed at one vault hit another element.
#[tokio::test]
async fn element_ids_stay_unique_whatever_the_vault_ids() -> TestResult {
    let web = Web::start()?;
    let names = [
        "rows",
        "vaults",
        "remotes",
        "notes",
        "device-notes",
        "vault-rows",
    ];
    for vault in names {
        web.vault(vault)?;
        web.put_manifest(vault, &trash_manifest(Vec::new())).await?;
    }
    web.put_manifest("unlinked", &trash_manifest(Vec::new()))
        .await?;
    let id = web.login().await?;
    for uri in ["/vaults", PAGE] {
        let page = ok_page(&web, &id, uri).await?;
        let mut ids = attribute_values(&page.html, "id");
        let all = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), all, "{uri}: duplicate ids in {ids:?}");
    }
    Ok(())
}

#[tokio::test]
async fn an_empty_bucket_shows_the_page_without_rows() -> TestResult {
    let web = Web::start()?;
    let id = web.login().await?;
    let page = ok_page(&web, &id, PAGE).await?;
    check_frame(PAGE, &page)?;
    let rows = section(&page.html, "id=\"remotes\"", "</tbody>").ok_or("no remote rows")?;
    assert!(!rows.contains("<tr"), "no vault rows: {rows}");
    Ok(())
}

#[tokio::test]
async fn a_failed_listing_is_an_error_page_with_its_status() -> TestResult {
    let web = Web::start()?;
    let id = web.login().await?;
    for (failure, status) in [
        (Failure::Transient, StatusCode::SERVICE_UNAVAILABLE),
        (Failure::Unauthorized, StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        web.store.fail(Point::List, Some(failure))?;
        let page = web.page(&id, PAGE).await?;
        assert_eq!(page.status, status, "{failure:?}");
        assert!(page.is_document(), "{failure:?}: an error page");
        check_markup(PAGE, &page.html)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Connecting from the remote vault page (frontend §9①, §5②)

#[tokio::test]
async fn connecting_replaces_the_device_cell() -> TestResult {
    let web = Web::start()?;
    web.put_manifest("notes", &trash_manifest(Vec::new()))
        .await?;
    let folder = web.folder("Notes Folder")?;
    let id = web.login().await?;

    let page = web
        .submit(
            &id,
            CONNECT,
            &[("vault_id", "notes"), ("local_path", path_text(&folder)?)],
        )
        .await?;
    expect_fragment(&page, StatusCode::OK)?;
    assert!(
        page.html
            .trim_start()
            .starts_with("<td id=\"device-notes\""),
        "the fragment is the device cell: {}",
        page.html
    );
    assert!(
        attribute_values(&page.html, "href")
            .iter()
            .any(|link| link == "/vaults/notes/browse"),
        "a browse link: {}",
        page.html
    );
    assert!(tags_with(&page.html, "hx-post").is_empty(), "no form left");
    let record = web.index.get_vault("notes")?.ok_or("not registered")?;
    assert_eq!(record.remote, daemon_remote());
    assert_eq!(record.local_path, normalized(&folder)?);
    Ok(())
}

#[tokio::test]
async fn a_refused_connection_is_an_error_fragment() -> TestResult {
    let web = Web::start()?;
    let id = web.login().await?;
    let missing = web.root().join("missing");
    for form in [
        vec![("vault_id", "notes"), ("local_path", "relative")],
        vec![("vault_id", "notes"), ("local_path", path_text(&missing)?)],
        vec![
            ("vault_id", "Bad Id"),
            ("local_path", path_text(web.root())?),
        ],
    ] {
        let page = web.submit(&id, CONNECT, &form).await?;
        expect_fragment(&page, StatusCode::BAD_REQUEST)
            .map_err(|error| format!("{form:?}: {error}"))?;
    }
    assert!(web.index.list_vaults()?.is_empty(), "nothing is registered");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Disconnecting from the vault list (frontend §9①·②)

#[tokio::test]
async fn each_vault_row_has_a_disconnect_form() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    web.vault("notes")?;
    let id = web.login().await?;

    let page = ok_page(&web, &id, "/vaults").await?;
    let rows = section(&page.html, "id=\"vaults\"", "</tbody>").ok_or("no vault rows")?;
    for vault in ["papers", "notes"] {
        let row_html = row(rows, &format!("vault-{vault}")).ok_or("no vault row")?;
        let form = form_tag(row_html, &format!("/vaults/{vault}/disconnect"))?;
        expect_attribute(form, "hx-target", &format!("#vault-{vault}"))?;
        expect_attribute(form, "hx-swap", "outerHTML")?;
        expect_attribute(
            form,
            "hx-confirm",
            &format!(
                "{vault} 볼트의 이 기기 연결을 해제할까요? 로컬 폴더와 원격 데이터는 그대로 유지됩니다."
            ),
        )?;
        expect_attribute(form, "hx-disabled-elt", "find button")?;
    }
    Ok(())
}

#[tokio::test]
async fn disconnecting_answers_an_empty_200_and_forgets_the_vault() -> TestResult {
    let web = Web::start_with(quiet())?;
    web.vault("papers")?;
    web.vault("notes")?;
    let id = web.login().await?;
    with_daemon(&web, async || {
        let page = web.submit(&id, "/vaults/notes/disconnect", &[]).await?;
        assert_eq!(page.status, StatusCode::OK, "{}", page.html);
        assert!(
            page.content_type.starts_with("text/html"),
            "{}",
            page.content_type
        );
        assert!(
            page.html.trim().is_empty(),
            "an empty body removes the row: {}",
            page.html
        );
        assert!(web.index.get_vault("notes")?.is_none(), "forgotten");

        let unknown = web.submit(&id, "/vaults/unknown/disconnect", &[]).await?;
        expect_fragment(&unknown, StatusCode::NOT_FOUND)?;
        assert!(web.index.get_vault("papers")?.is_some(), "the other stays");
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// The write guard (frontend §2②, §2①)

#[tokio::test]
async fn both_writes_need_htmx_and_the_same_origin() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let folder = web.folder("notes")?;
    let id = web.login().await?;
    let connect = form_body(&[("vault_id", "notes"), ("local_path", path_text(&folder)?)]);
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
        for (uri, body) in [
            (CONNECT, connect.clone()),
            ("/vaults/papers/disconnect", String::new()),
        ] {
            let response = web.send(with_body("POST", uri, &headers, body)?).await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{uri}");
        }
    }
    for uri in [CONNECT, "/vaults/papers/disconnect"] {
        let response = web.send(request("GET", uri, &write(&id))?).await?;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "{uri}");
    }
    assert!(web.index.get_vault("notes")?.is_none(), "nothing connected");
    assert!(web.index.get_vault("papers")?.is_some(), "nothing removed");
    Ok(())
}

#[tokio::test]
async fn after_shutdown_both_writes_are_503_fragments() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    let folder = web.folder("notes")?;
    let id = web.login().await?;
    web.shutdown.cancel();

    let connect = web
        .submit(
            &id,
            CONNECT,
            &[("vault_id", "notes"), ("local_path", path_text(&folder)?)],
        )
        .await?;
    expect_fragment(&connect, StatusCode::SERVICE_UNAVAILABLE)?;
    let disconnect = web.submit(&id, "/vaults/papers/disconnect", &[]).await?;
    expect_fragment(&disconnect, StatusCode::SERVICE_UNAVAILABLE)?;
    assert!(web.index.get_vault("notes")?.is_none(), "nothing connected");
    assert!(web.index.get_vault("papers")?.is_some(), "nothing removed");
    Ok(())
}
