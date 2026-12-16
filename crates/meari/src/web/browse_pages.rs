//! Dashboard views of the local index and remote trash.

use std::sync::Arc;

use askama::Template;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use meari_core::api::{
    ApiErrorCode, DirListingResponse, RestoreItemResult, RestoreItemStatus, SearchResponse,
    TrashItemRef, TrashListResponse,
};
use meari_core::model::{SyncStatus, join_rel_path};

use crate::timestamp::format_utc_minute;

use super::WebState;
use super::browse::{DirParams, SearchParams, load_entries, load_search};
use super::chrome::{PageChrome, VaultHeader, load_chrome, load_vault_header};
use super::errors::{ApiFailure, render_fragment};
use super::extract::{ScreenForm, ScreenPath, ScreenQuery, decode_percent};
use super::pages::render_page;
use super::trash::{ListParams, MAX_RESTORE_ITEMS, load_trash, restore_items};

#[derive(Template)]
#[template(path = "browse.html")]
struct BrowsePage {
    chrome: PageChrome,
    vault_header: VaultHeader,
    listing: DirListingResponse,
    breadcrumbs: Vec<Breadcrumb>,
}

pub(super) struct Breadcrumb {
    pub name: String,
    pub dir: String,
}

#[derive(Template)]
#[template(path = "search.html")]
struct SearchPage {
    chrome: PageChrome,
    vault_header: VaultHeader,
    results: SearchResponse,
}

#[derive(Template)]
#[template(path = "trash.html")]
struct TrashPage {
    chrome: PageChrome,
    vault_header: VaultHeader,
    listing: TrashListResponse,
}

#[derive(Template)]
#[template(path = "restore_results.html")]
struct RestoreResults {
    results: Vec<RestoreItemResult>,
}

pub(super) async fn browse(
    State(state): State<Arc<WebState>>,
    ScreenPath(vault_id): ScreenPath<String>,
    ScreenQuery(params): ScreenQuery<DirParams>,
    headers: HeaderMap,
) -> Response {
    let page = async {
        let listing = load_entries(Arc::clone(&state), vault_id.clone(), params).await?;
        let (chrome, vault_header) = tokio::try_join!(
            load_chrome(&state, "vault", Some(&listing.vault_id)),
            load_vault_header(&state, &listing.vault_id, "files"),
        )?;
        Ok(BrowsePage {
            chrome,
            vault_header,
            breadcrumbs: breadcrumbs(&listing.current_dir),
            listing,
        })
    }
    .await;
    render_page(page, &headers)
}

pub(super) fn breadcrumbs(dir: &str) -> Vec<Breadcrumb> {
    let mut breadcrumbs = Vec::new();
    let mut path = String::new();
    for name in dir.split_terminator('/') {
        path = join_rel_path(&path, name);
        breadcrumbs.push(Breadcrumb {
            name: name.to_owned(),
            dir: path.clone(),
        });
    }
    breadcrumbs
}

pub(super) async fn search(
    State(state): State<Arc<WebState>>,
    ScreenPath(vault_id): ScreenPath<String>,
    ScreenQuery(params): ScreenQuery<SearchParams>,
    headers: HeaderMap,
) -> Response {
    let page = async {
        let results = load_search(Arc::clone(&state), vault_id.clone(), params).await?;
        let (chrome, vault_header) = tokio::try_join!(
            load_chrome(&state, "vault", Some(&results.vault_id)),
            load_vault_header(&state, &results.vault_id, "files"),
        )?;
        Ok(SearchPage {
            chrome,
            vault_header,
            results,
        })
    }
    .await;
    render_page(page, &headers)
}

pub(super) async fn trash(
    State(state): State<Arc<WebState>>,
    ScreenPath(vault_id): ScreenPath<String>,
    ScreenQuery(params): ScreenQuery<ListParams>,
    headers: HeaderMap,
) -> Response {
    let page = async {
        let listing = load_trash(&state, vault_id.clone(), params).await?;
        let (chrome, vault_header) = tokio::try_join!(
            load_chrome(&state, "vault", Some(&listing.vault_id)),
            load_vault_header(&state, &listing.vault_id, "trash"),
        )?;
        Ok(TrashPage {
            chrome,
            vault_header,
            listing,
        })
    }
    .await;
    render_page(page, &headers)
}

pub(super) async fn restore(
    State(state): State<Arc<WebState>>,
    ScreenPath(vault_id): ScreenPath<String>,
    ScreenForm(fields): ScreenForm<Vec<(String, String)>>,
) -> Response {
    let items = fields
        .into_iter()
        .filter(|(name, _)| name == "item")
        .take(MAX_RESTORE_ITEMS + 1)
        .map(|(_, token)| {
            parse_item_token(&token).ok_or_else(|| {
                ApiFailure::new(
                    ApiErrorCode::BadRequest,
                    "선택한 휴지통 항목의 토큰이 올바르지 않습니다.",
                )
            })
        })
        .collect::<Result<Vec<_>, _>>();
    let fragment = match items {
        Ok(items) => restore_items(state, vault_id, items)
            .await
            .map(|response| RestoreResults {
                results: response.results,
            }),
        Err(error) => Err(error),
    };
    render_fragment(StatusCode::OK, fragment)
}

fn parse_item_token(token: &str) -> Option<TrashItemRef> {
    let mut parts = token.split(':');
    let (Some(time), Some(parent), Some(name), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    Some(TrashItemRef {
        deleted_at_ms: time.parse().ok()?,
        original_parent: decode_percent(parent)?,
        original_name: decode_percent(name)?,
    })
}

fn restore_status(status: RestoreItemStatus) -> &'static str {
    match status {
        RestoreItemStatus::Restored => "복원됨",
        RestoreItemStatus::AlreadyPresent => "이미 있음",
        RestoreItemStatus::NotFound => "찾을 수 없음",
        RestoreItemStatus::RestorePathBlocked => "경로 막힘",
        RestoreItemStatus::BlobMissing => "데이터 없음",
    }
}

pub(super) fn entry_mode(is_dir: bool) -> &'static str {
    if is_dir { "[DIR]" } else { "[FILE]" }
}

pub(super) fn entry_status(status: SyncStatus) -> &'static str {
    match status {
        SyncStatus::Synced => "[SYNCED]",
        SyncStatus::Dirty => "[DIRTY]",
        SyncStatus::Conflict => "[CONFLICT]",
        SyncStatus::Blocked => "[BLOCKED]",
    }
}

pub(super) fn format_mtime(timestamp_ms: i64) -> String {
    // The DTO retains the millisecond containing a saturated nanosecond timestamp.
    if timestamp_ms <= i64::MIN.div_euclid(1_000_000)
        || timestamp_ms >= i64::MAX.div_euclid(1_000_000)
    {
        return "-".to_owned();
    }
    format_utc_minute(timestamp_ms)
}

pub(super) fn format_size(bytes: u64) -> String {
    let bytes = u128::from(bytes);
    for (unit, suffix) in [
        (1 << 40, "TB"),
        (1 << 30, "GB"),
        (1 << 20, "MB"),
        (1 << 10, "KB"),
    ] {
        if bytes >= unit {
            let tenths = (bytes * 10 + unit / 2) / unit;
            return format!("{}.{} {suffix}", tenths / 10, tenths % 10);
        }
    }
    format!("{bytes} B")
}
