//! Contract tests for browsing and searching a vault's Base over the JSON API
//! (docs/modules/frontend/interface.md §6 공통, §6① 직속 디렉터리 목록, §6② 이름 검색;
//! docs/plans/M4.md "M4-c 설계", c-03). Index entries are written straight into the state
//! database; requests go straight into the router (`oneshot`).
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other HTTP layer tests share this setup")]
mod web_support;

use axum::http::StatusCode;
use meari_core::api::{ApiErrorCode, DirEntryDto, DirListingResponse, SearchResponse};
use meari_core::model::{EntryRecord, SyncStatus};

use web_support::{TestResult, Web, expect_error, expect_json, file, folder};

/// `papers` holds:
/// ```text
/// 2026/                 papers/ (figures/, draft.pdf)
/// notes/
/// sp ace/               (one.txt)
/// alpha.md
/// readme.txt            mtime -1.5 ms
/// ```
fn browse_vault() -> TestResult<Web> {
    let web = Web::start()?;
    web.vault("papers")?;
    web.upsert(
        "papers",
        vec![
            folder("", "2026", 1_000_000_000),
            folder("", "notes", 2_000_000_000),
            folder("", "sp ace", 3_000_000_000),
            file("", "alpha.md", 0x0a, 12, 4_000_000_000),
            file("", "readme.txt", 0x0b, 10, -1_500_000),
            folder("2026", "papers", 5_000_000_000),
            folder("2026/papers", "figures", 6_000_000_000),
            file(
                "2026/papers",
                "draft.pdf",
                0xa1,
                4_404_019,
                1_763_884_000_123_456_789,
            ),
            file("sp ace", "one.txt", 0x01, 1, 7_000_000_000),
        ],
    )?;
    Ok(web)
}

fn dir_item(name: &str, mtime_ms: i64) -> DirEntryDto {
    DirEntryDto {
        name: name.to_owned(),
        is_dir: true,
        status: SyncStatus::Synced,
        hash_short: None,
        size: 0,
        mtime_ms,
    }
}

fn file_item(name: &str, hash_short: &str, size: u64, mtime_ms: i64) -> DirEntryDto {
    DirEntryDto {
        name: name.to_owned(),
        is_dir: false,
        status: SyncStatus::Synced,
        hash_short: Some(hash_short.to_owned()),
        size,
        mtime_ms,
    }
}

async fn listing(web: &Web, uri: &str) -> TestResult<DirListingResponse> {
    expect_json(web.get(uri).await?, StatusCode::OK).await
}

// ---------------------------------------------------------------------------------------------
// Directory listing (frontend §6①)

#[tokio::test]
async fn the_root_lists_its_direct_children_folders_first() -> TestResult {
    let web = browse_vault()?;
    let expected = DirListingResponse {
        vault_id: "papers".to_owned(),
        current_dir: String::new(),
        parent_dir: None,
        items: vec![
            dir_item("2026", 1_000),
            dir_item("notes", 2_000),
            dir_item("sp ace", 3_000),
            file_item("alpha.md", "0a0a0a0a", 12, 4_000),
            file_item("readme.txt", "0b0b0b0b", 10, -2),
        ],
    };
    assert_eq!(
        listing(&web, "/api/v1/vaults/papers/entries").await?,
        expected,
        "a negative mtime rounds down (div_euclid)"
    );
    assert_eq!(
        listing(&web, "/api/v1/vaults/papers/entries?dir=").await?,
        expected,
        "an empty dir is the root"
    );
    Ok(())
}

#[tokio::test]
async fn a_folder_lists_its_children_with_its_parent() -> TestResult {
    let web = browse_vault()?;
    assert_eq!(
        listing(&web, "/api/v1/vaults/papers/entries?dir=2026").await?,
        DirListingResponse {
            vault_id: "papers".to_owned(),
            current_dir: "2026".to_owned(),
            parent_dir: Some(String::new()),
            items: vec![dir_item("papers", 5_000)],
        },
        "a top folder's parent is the root, \"\""
    );
    assert_eq!(
        listing(&web, "/api/v1/vaults/papers/entries?dir=2026/papers").await?,
        DirListingResponse {
            vault_id: "papers".to_owned(),
            current_dir: "2026/papers".to_owned(),
            parent_dir: Some("2026".to_owned()),
            items: vec![
                dir_item("figures", 6_000),
                file_item("draft.pdf", "a1a1a1a1", 4_404_019, 1_763_884_000_123),
            ],
        }
    );
    let spaced = listing(&web, "/api/v1/vaults/papers/entries?dir=sp%20ace").await?;
    assert_eq!(spaced.current_dir, "sp ace", "the query is percent-decoded");
    assert_eq!(spaced.items.len(), 1);
    let empty = listing(&web, "/api/v1/vaults/papers/entries?dir=notes").await?;
    assert!(empty.items.is_empty(), "an empty folder lists nothing");
    Ok(())
}

#[tokio::test]
async fn a_missing_folder_a_file_or_an_unknown_vault_is_404() -> TestResult {
    let web = browse_vault()?;
    for uri in [
        "/api/v1/vaults/papers/entries?dir=nope",
        "/api/v1/vaults/papers/entries?dir=2026/nope",
        "/api/v1/vaults/papers/entries?dir=alpha.md",
        "/api/v1/vaults/papers/entries?dir=2026/papers/draft.pdf",
        "/api/v1/vaults/notes/entries",
        // The vault id in a path is looked up, not checked against the id rules.
        "/api/v1/vaults/Bad.Id/entries",
    ] {
        expect_error(
            web.get(uri).await?,
            StatusCode::NOT_FOUND,
            ApiErrorCode::NotFound,
        )
        .await
        .map_err(|error| format!("{uri}: {error}"))?;
    }
    Ok(())
}

#[tokio::test]
async fn malformed_dirs_are_400() -> TestResult {
    let web = browse_vault()?;
    for dir in [
        "/2026",
        "2026/",
        "2026//papers",
        "./2026",
        "2026/.",
        "2026/..",
        "..",
        ".",
        "/",
        "2026%5Cpapers",
    ] {
        let uri = format!("/api/v1/vaults/papers/entries?dir={dir}");
        expect_error(
            web.get(&uri).await?,
            StatusCode::BAD_REQUEST,
            ApiErrorCode::BadRequest,
        )
        .await
        .map_err(|error| format!("{dir}: {error}"))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Name search (frontend §6②)

/// `papers` holds 60 files named `draft-NN.txt` under `docs`, one folder `drafts`, and 501
/// files named `bulk-NNN.dat` under `bulk`.
fn search_vault() -> TestResult<Web> {
    let web = Web::start()?;
    web.vault("papers")?;
    let mut entries: Vec<EntryRecord> = vec![
        folder("", "docs", 1_000_000_000),
        folder("", "drafts", 2_000_000_000),
        folder("", "bulk", 3_000_000_000),
    ];
    for index in 0..60_u8 {
        entries.push(file(
            "docs",
            &format!("draft-{index:02}.txt"),
            index,
            100 + u64::from(index),
            5_000_000_000,
        ));
    }
    for index in 0..501_u16 {
        entries.push(file(
            "bulk",
            &format!("bulk-{index:03}.dat"),
            0x77,
            1,
            6_000_000_000,
        ));
    }
    web.upsert("papers", entries)?;
    Ok(web)
}

async fn search(web: &Web, query: &str) -> TestResult<SearchResponse> {
    expect_json(
        web.get(&format!("/api/v1/vaults/papers/search?{query}"))
            .await?,
        StatusCode::OK,
    )
    .await
}

#[tokio::test]
async fn search_finds_names_and_says_when_it_cut_the_list() -> TestResult {
    let web = search_vault()?;

    let found = search(&web, "q=draft").await?;
    assert_eq!(found.vault_id, "papers");
    assert_eq!(found.query, "draft");
    assert_eq!(found.items.len(), 50, "the default limit is 50");
    assert!(found.truncated, "61 names match");

    let all = search(&web, "q=draft&limit=61").await?;
    assert_eq!(all.items.len(), 61);
    assert!(!all.truncated, "exactly the limit is not cut");
    let folder = all
        .items
        .iter()
        .find(|item| item.name == "drafts")
        .ok_or("the folder matches too")?;
    assert!(folder.is_dir);
    assert_eq!(folder.parent_dir, "");
    let draft = all
        .items
        .iter()
        .find(|item| item.name == "draft-07.txt")
        .ok_or("draft-07.txt matches")?;
    assert_eq!(draft.parent_dir, "docs");
    assert!(!draft.is_dir);
    assert_eq!(draft.size, 107);
    assert_eq!(draft.mtime_ms, 5_000);
    assert_eq!(draft.status, SyncStatus::Synced);

    let cut = search(&web, "q=draft&limit=60").await?;
    assert_eq!(cut.items.len(), 60);
    assert!(cut.truncated);
    Ok(())
}

#[tokio::test]
async fn search_trims_the_query_and_bounds_the_limit() -> TestResult {
    let web = search_vault()?;

    let trimmed = search(&web, "q=%20%20draft-07%20").await?;
    assert_eq!(
        trimmed.query, "draft-07",
        "the answer names the trimmed query"
    );
    assert_eq!(trimmed.items.len(), 1);

    let one = search(&web, "q=draft&limit=0").await?;
    assert_eq!(one.items.len(), 1, "limit 0 becomes 1");
    assert!(one.truncated);

    let capped = search(&web, "q=bulk&limit=1000").await?;
    assert_eq!(capped.items.len(), 500, "the server caps the limit at 500");
    assert!(capped.truncated, "502 names match");
    Ok(())
}

#[tokio::test]
async fn bad_searches_are_400_and_an_unknown_vault_is_404() -> TestResult {
    let web = search_vault()?;
    for query in [
        "",
        "q=",
        "q=%20%20",
        "q=draft&limit=abc",
        "q=draft&limit=-1",
    ] {
        let uri = format!("/api/v1/vaults/papers/search?{query}");
        expect_error(
            web.get(&uri).await?,
            StatusCode::BAD_REQUEST,
            ApiErrorCode::BadRequest,
        )
        .await
        .map_err(|error| format!("{query:?}: {error}"))?;
    }
    expect_error(
        web.get("/api/v1/vaults/notes/search?q=draft").await?,
        StatusCode::NOT_FOUND,
        ApiErrorCode::NotFound,
    )
    .await?;
    Ok(())
}
