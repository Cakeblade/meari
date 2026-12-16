//! Dashboard screens and HTMX fragments for per-vault exclusion rules.

use std::sync::Arc;

use askama::Template;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use meari_core::api::{DefaultFilterRequest, ExclusionPatternRequest, VaultExclusionsResponse};
use meari_core::builtin::MAX_EXCLUSION_RULES;

use super::WebState;
use super::errors::render_fragment;
use super::exclusions::{add_exclusion, load_exclusions, remove_exclusion, set_default_filter};
use super::extract::{ScreenForm, ScreenPath};
use super::pages::render_page;

#[derive(Template)]
#[template(path = "exclusions.html")]
struct ExclusionsPage {
    vault_id: String,
    use_default_filter: bool,
    rules: Vec<String>,
    max_rules: usize,
}

impl From<VaultExclusionsResponse> for ExclusionsPage {
    fn from(response: VaultExclusionsResponse) -> Self {
        Self {
            vault_id: response.vault_id,
            use_default_filter: response.use_default_filter,
            rules: response.rules,
            max_rules: MAX_EXCLUSION_RULES,
        }
    }
}

#[derive(Template)]
#[template(path = "exclusion_default_filter.html")]
struct DefaultFilterFragment {
    vault_id: String,
    use_default_filter: bool,
}

impl From<VaultExclusionsResponse> for DefaultFilterFragment {
    fn from(response: VaultExclusionsResponse) -> Self {
        Self {
            vault_id: response.vault_id,
            use_default_filter: response.use_default_filter,
        }
    }
}

#[derive(Template)]
#[template(path = "exclusion_rules.html")]
struct ExclusionRulesFragment {
    vault_id: String,
    rules: Vec<String>,
    max_rules: usize,
}

impl From<VaultExclusionsResponse> for ExclusionRulesFragment {
    fn from(response: VaultExclusionsResponse) -> Self {
        Self {
            vault_id: response.vault_id,
            rules: response.rules,
            max_rules: MAX_EXCLUSION_RULES,
        }
    }
}

pub(super) async fn exclusions(
    State(state): State<Arc<WebState>>,
    ScreenPath(vault_id): ScreenPath<String>,
    headers: HeaderMap,
) -> Response {
    let page = load_exclusions(state, vault_id)
        .await
        .map(ExclusionsPage::from);
    render_page(page, &headers)
}

pub(super) async fn add(
    State(state): State<Arc<WebState>>,
    ScreenPath(vault_id): ScreenPath<String>,
    ScreenForm(request): ScreenForm<ExclusionPatternRequest>,
) -> Response {
    let fragment = add_exclusion(state, vault_id, request.pattern)
        .await
        .map(ExclusionRulesFragment::from);
    render_fragment(StatusCode::OK, fragment)
}

pub(super) async fn remove(
    State(state): State<Arc<WebState>>,
    ScreenPath(vault_id): ScreenPath<String>,
    ScreenForm(request): ScreenForm<ExclusionPatternRequest>,
) -> Response {
    let fragment = remove_exclusion(state, vault_id, request.pattern)
        .await
        .map(ExclusionRulesFragment::from);
    render_fragment(StatusCode::OK, fragment)
}

pub(super) async fn default_filter(
    State(state): State<Arc<WebState>>,
    ScreenPath(vault_id): ScreenPath<String>,
    ScreenForm(request): ScreenForm<DefaultFilterRequest>,
) -> Response {
    let fragment = set_default_filter(state, vault_id, request.use_default_filter)
        .await
        .map(DefaultFilterFragment::from);
    render_fragment(StatusCode::OK, fragment)
}
