//! Contract tests for the dashboard's browse, search, and trash screens
//! (docs/modules/frontend/interface.md §4② 화면 오류, §9 화면; docs/plans/M4.md "M4-d 설계" and
//! its advisor review, d-01b): the FTP-style `Index of` listing, escaping and encoding of odd
//! names and of names that already look encoded, breadcrumbs that lead back, the search query
//! echoed safely, the trash page's item tokens, and errors as pages or fragments.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other HTTP layer tests share this setup")]
mod web_support;

use axum::http::StatusCode;

use web_support::{
    Page, TestResult, Web, attribute_values, check_fragment, check_frame, check_markup, file,
    folder, hash_of, html_unescape, input_values, item_token, pct, section, tags_with,
    trash_manifest, trashed,
};

/// A folder name with everything a page must escape or encode.
const ODD: &str = "a&b <c> \"d\" 'e' #f ?g %h +i j\nk 한글";
const SECOND: &str = "second #2";
const THIRD: &str = "third %3";
const SCRIPT: &str = "<script>alert(1)</script>.txt";
/// Names that look percent-encoded already; they must not be decoded twice.
const LOOKS_ENCODED: [&str; 3] = ["%41", "a%2Fb", "100%25"];

/// `papers` holds `2026/papers/draft.pdf`, `notes/`, `readme.txt`, `ODD/SECOND/THIRD` with
/// `SCRIPT` inside `ODD`, the `LOOKS_ENCODED` folders, and `far-future.bin` whose time cannot be
/// shown.
fn vault() -> TestResult<Web> {
    let web = Web::start()?;
    web.vault("papers")?;
    let mut entries = vec![
        folder("", "2026", 1_000_000_000),
        folder("", "notes", 2_000_000_000),
        folder("", ODD, 3_000_000_000),
        file("", "readme.txt", 0x0b, 10, 4_000_000_000),
        file("", "far-future.bin", 0x0f, 1, i64::MAX),
        folder("2026", "papers", 5_000_000_000),
        file(
            "2026/papers",
            "draft.pdf",
            0xa1,
            4_404_019,
            1_763_884_000_123_456_789,
        ),
        folder(ODD, SECOND, 6_000_000_000),
        file(ODD, SCRIPT, 0x5c, 18_840, 7_000_000_000),
        folder(&format!("{ODD}/{SECOND}"), THIRD, 8_000_000_000),
    ];
    for name in LOOKS_ENCODED {
        entries.push(folder("", name, 9_000_000_000));
    }
    web.upsert("papers", entries)?;
    Ok(web)
}

fn browse_uri(dir: &str) -> String {
    format!("/vaults/papers/browse?dir={}", pct(dir))
}

fn title_of(dir: &str) -> String {
    if dir.is_empty() {
        "Index of vault://papers/".to_owned()
    } else {
        format!("Index of vault://papers/{dir}/")
    }
}

async fn ok_page(web: &Web, id: &str, uri: &str) -> TestResult<Page> {
    let page = web.page(id, uri).await?;
    if page.status != StatusCode::OK {
        return Err(format!("{uri}: {} {}", page.status, page.html).into());
    }
    Ok(page)
}

/// The decoded title of an `Index of` page.
fn index_title(page: &Page) -> TestResult<String> {
    let heading = section(&page.html, "<h1>", "</h1>").ok_or("no <h1>")?;
    let inner = heading
        .strip_prefix("<h1>")
        .and_then(|rest| rest.strip_suffix("</h1>"))
        .ok_or("odd <h1>")?;
    Ok(html_unescape(inner))
}

// ---------------------------------------------------------------------------------------------
// Frame and listing (frontend §9①·②)

#[tokio::test]
async fn browse_search_and_trash_pages_share_the_frame() -> TestResult {
    let web = vault()?;
    let id = web.login().await?;
    for uri in [
        "/vaults/papers/browse",
        "/vaults/papers/browse?dir=2026%2Fpapers",
        "/vaults/papers/search?q=draft",
        "/vaults/papers/trash",
        "/vaults/papers/trash?dir=2026",
    ] {
        check_frame(uri, &ok_page(&web, &id, uri).await?)?;
    }
    Ok(())
}

#[tokio::test]
async fn index_of_lists_a_folder_like_an_ftp_listing() -> TestResult {
    let web = vault()?;
    let id = web.login().await?;

    let root = ok_page(&web, &id, "/vaults/papers/browse").await?;
    assert_eq!(index_title(&root)?, title_of(""));
    let empty_dir = ok_page(&web, &id, "/vaults/papers/browse?dir=").await?;
    assert_eq!(
        index_title(&empty_dir)?,
        title_of(""),
        "an empty dir is the root"
    );
    for column in ["MODE", "STATUS", "HASH", "SIZE", "MODIFIED", "NAME"] {
        assert!(root.html.contains(column), "column {column}");
    }
    assert!(root.html.contains("[DIR]") && root.html.contains("[FILE]"));
    assert!(root.html.contains("10 B"), "small sizes in bytes");
    assert!(
        root.html.contains("far-future.bin"),
        "a time out of range still lists"
    );
    // The breadcrumb links back to the root on every page; the listing table is what counts.
    let table = section(&root.html, "<table", "</table>").ok_or("no listing table")?;
    let links = attribute_values(table, "href");
    assert!(
        links.contains(&browse_uri("2026")),
        "folders link down: {links:?}"
    );
    assert!(!links.contains(&browse_uri("readme.txt")), "files do not");
    assert!(!links.contains(&browse_uri("")), "the root has no .. row");

    let papers = ok_page(&web, &id, &browse_uri("2026/papers")).await?;
    assert_eq!(index_title(&papers)?, title_of("2026/papers"));
    assert!(papers.html.contains("[SYNCED]"));
    assert!(papers.html.contains("a1a1a1a1"), "the short hash");
    assert!(papers.html.contains("4.2 MB"), "sizes in 1,024-byte units");
    assert!(papers.html.contains("2025-11-23 07:46"), "UTC minutes");
    let table = section(&papers.html, "<table", "</table>").ok_or("no listing table")?;
    let links = attribute_values(table, "href");
    assert!(
        links.contains(&browse_uri("2026")),
        "the .. row leads up: {links:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Escaping and encoding (frontend §9②)

#[tokio::test]
async fn odd_names_are_escaped_in_text_and_encoded_in_links() -> TestResult {
    let web = vault()?;
    let id = web.login().await?;

    let root = ok_page(&web, &id, "/vaults/papers/browse").await?;
    assert!(!root.html.contains("<c>"), "a name never appears as markup");
    assert!(
        html_unescape(&root.html).contains(ODD),
        "it appears escaped"
    );
    let links = attribute_values(&root.html, "href");
    assert!(
        links.contains(&browse_uri(ODD)),
        "the folder link carries the encoded name: {links:?}"
    );

    let odd = ok_page(&web, &id, &browse_uri(ODD)).await?;
    assert_eq!(index_title(&odd)?, title_of(ODD));
    assert!(!odd.html.contains("<script>alert"), "no script from a name");
    assert!(html_unescape(&odd.html).contains(SCRIPT));
    assert!(odd.html.contains("18.4 KB"));
    check_markup("odd folder", &odd.html)?;
    Ok(())
}

#[tokio::test]
async fn names_that_look_encoded_are_encoded_again() -> TestResult {
    let web = vault()?;
    let id = web.login().await?;
    let root = ok_page(&web, &id, "/vaults/papers/browse").await?;
    let links = attribute_values(&root.html, "href");
    for name in LOOKS_ENCODED {
        let link = browse_uri(name);
        assert!(links.contains(&link), "{name}: {link} in {links:?}");
        let followed = ok_page(&web, &id, &link).await?;
        assert_eq!(
            index_title(&followed)?,
            title_of(name),
            "{name} is not decoded twice"
        );
    }
    Ok(())
}

#[tokio::test]
async fn breadcrumbs_lead_back_to_every_folder_on_the_way() -> TestResult {
    let web = vault()?;
    let id = web.login().await?;
    let middle = format!("{ODD}/{SECOND}");
    let deepest = format!("{ODD}/{SECOND}/{THIRD}");
    let dirs = ["", ODD, middle.as_str(), deepest.as_str()];

    let page = ok_page(&web, &id, &browse_uri(&deepest)).await?;
    let crumbs =
        section(&page.html, "<nav class=\"breadcrumb\">", "</nav>").ok_or("no breadcrumb")?;
    let links = attribute_values(crumbs, "href");
    let expected: Vec<String> = dirs.iter().map(|dir| browse_uri(dir)).collect();
    assert_eq!(links, expected, "one link per component, root first");

    for (link, dir) in links.iter().zip(dirs) {
        let followed = ok_page(&web, &id, link).await?;
        assert_eq!(index_title(&followed)?, title_of(dir), "{link}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Search (frontend §9①)

#[tokio::test]
async fn search_shows_matches_with_links_to_their_folders() -> TestResult {
    let web = vault()?;
    let id = web.login().await?;

    let page = ok_page(&web, &id, "/vaults/papers/search?q=draft").await?;
    // The frame's logout form comes first; the search form is the one aimed at the search.
    let form_tag = tags_with(&page.html, "<form")
        .into_iter()
        .find(|tag| attribute_values(tag, "action") == ["/vaults/papers/search"])
        .ok_or("no search form")?;
    assert_eq!(attribute_values(form_tag, "method"), ["get"]);
    assert_eq!(
        input_values(&page.html, "q"),
        ["draft"],
        "the query stays in the field"
    );
    assert!(page.html.contains("draft.pdf"));
    let links = attribute_values(&page.html, "href");
    assert!(links.contains(&browse_uri("2026/papers")), "{links:?}");

    let odd = ok_page(
        &web,
        &id,
        &format!("/vaults/papers/search?q={}", pct("script")),
    )
    .await?;
    assert!(!odd.html.contains("<script>alert"));
    assert!(attribute_values(&odd.html, "href").contains(&browse_uri(ODD)));
    Ok(())
}

#[tokio::test]
async fn the_search_query_is_echoed_safely() -> TestResult {
    let web = vault()?;
    let id = web.login().await?;
    let query = "\"><script>alert(1)</script>'";

    let page = ok_page(
        &web,
        &id,
        &format!("/vaults/papers/search?q={}", pct(query)),
    )
    .await?;
    assert!(!page.html.contains("<script>alert"), "no reflected script");
    assert_eq!(
        input_values(&page.html, "q"),
        [query],
        "the field gets the query back"
    );
    check_markup("search", &page.html)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Trash (frontend §9①·②)

#[tokio::test]
async fn the_trash_page_offers_each_item_by_its_token() -> TestResult {
    let web = vault()?;
    web.put_manifest(
        "papers",
        &trash_manifest(vec![
            trashed("2026", "a.pdf", &hash_of(0x11), 100, 5_000),
            trashed(ODD, SCRIPT, &hash_of(0x22), 200, 7_000),
            trashed("", "root:+name.txt", &hash_of(0x33), 300, 6_000),
            trashed("%41", "100%25", &hash_of(0x44), 400, 4_000),
        ]),
    )
    .await?;
    let id = web.login().await?;

    let page = ok_page(&web, &id, "/vaults/papers/trash").await?;
    let forms = tags_with(&page.html, " hx-post=\"/vaults/papers/trash/restore\"");
    assert_eq!(forms.len(), 1, "one restore form");
    let form = forms.first().ok_or("restore form")?;
    assert_eq!(attribute_values(form, "hx-target"), ["#restore-results"]);
    assert_eq!(page.html.matches("id=\"restore-results\"").count(), 1);
    assert!(!page.html.contains("<script>alert"));
    for tag in tags_with(&page.html, " name=\"item\"") {
        assert!(tag.contains("type=\"checkbox\""), "{tag}");
    }
    assert_eq!(
        input_values(&page.html, "item"),
        [
            item_token(ODD, SCRIPT, 7_000),
            item_token("", "root:+name.txt", 6_000),
            item_token("2026", "a.pdf", 5_000),
            item_token("%41", "100%25", 4_000),
        ],
        "newest first, one checkbox each, every byte encoded"
    );
    Ok(())
}

#[tokio::test]
async fn the_trash_page_filters_by_dir_and_shows_the_dir_escaped() -> TestResult {
    let web = vault()?;
    web.put_manifest(
        "papers",
        &trash_manifest(vec![
            trashed("2026", "a.pdf", &hash_of(0x11), 100, 5_000),
            trashed(ODD, SCRIPT, &hash_of(0x22), 200, 7_000),
        ]),
    )
    .await?;
    let id = web.login().await?;

    let plain = ok_page(&web, &id, "/vaults/papers/trash?dir=2026").await?;
    assert_eq!(
        input_values(&plain.html, "item"),
        [item_token("2026", "a.pdf", 5_000)]
    );
    let odd = ok_page(&web, &id, &format!("/vaults/papers/trash?dir={}", pct(ODD))).await?;
    assert_eq!(
        input_values(&odd.html, "item"),
        [item_token(ODD, SCRIPT, 7_000)]
    );
    assert!(!odd.html.contains("<c>"), "the dir shows escaped");
    assert!(
        html_unescape(&odd.html).contains(ODD),
        "the dir appears escaped"
    );
    check_markup("trash under ODD", &odd.html)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Errors (frontend §4②)

#[tokio::test]
async fn browse_errors_are_pages_and_htmx_errors_are_fragments() -> TestResult {
    let web = vault()?;
    let id = web.login().await?;
    let cases = [
        ("/vaults/nope/browse", StatusCode::NOT_FOUND),
        ("/vaults/%3Cscript%3E/browse", StatusCode::NOT_FOUND),
        ("/vaults/papers/browse?dir=missing", StatusCode::NOT_FOUND),
        (
            "/vaults/papers/browse?dir=readme.txt",
            StatusCode::NOT_FOUND,
        ),
        (
            "/vaults/papers/browse?dir=2026%5Cpapers",
            StatusCode::BAD_REQUEST,
        ),
        ("/vaults/papers/browse?dir=%2F2026", StatusCode::BAD_REQUEST),
        ("/vaults/papers/browse?dir=a&dir=b", StatusCode::BAD_REQUEST),
        ("/vaults/papers/search?q=", StatusCode::BAD_REQUEST),
        (
            "/vaults/papers/search?q=a&limit=abc",
            StatusCode::BAD_REQUEST,
        ),
        ("/vaults/nope/search?q=a", StatusCode::NOT_FOUND),
        ("/vaults/nope/trash", StatusCode::NOT_FOUND),
        ("/vaults/papers/trash?dir=..", StatusCode::BAD_REQUEST),
    ];
    for (uri, status) in cases {
        let page = web.page(&id, uri).await?;
        assert_eq!(page.status, status, "{uri}: {}", page.html);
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
