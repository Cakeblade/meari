//! Dashboard pages, session entry points, and embedded assets.

use std::sync::Arc;

use askama::Template;
use axum::extract::{Extension, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{Html, IntoResponse, Response};
use meari_core::api::{
    ApiErrorCode, ConnectVaultRequest, InboxAction, RemoteVaultDto, ResolveIssueRequest,
    VaultStatusDto,
};
use meari_core::builtin::ExclusionRule;
use meari_core::index::{InboxIssue, VaultState};
use serde::{Deserialize, Deserializer};

use crate::rules;
use crate::timestamp::format_utc_minute;

use super::browse_pages::format_size;
use super::errors::{self, ApiFailure};
use super::extract::{ScreenForm, ScreenPath, decode_percent};
use super::sessions::{SessionId, session_cookie};
use super::{WebState, inbox, vaults};

const HTMX: &[u8] = include_bytes!("../../assets/htmx.min.js");
const STYLESHEET: &[u8] = include_bytes!("../../assets/meari.css");

#[derive(Template)]
#[template(path = "home.html")]
struct HomePage {
    vaults: Vec<VaultStatusRow>,
    issues: Vec<IssueRow>,
}

#[derive(Template)]
#[template(path = "inbox.html")]
struct InboxPage {
    issues: Vec<IssueRow>,
}

#[derive(Template)]
#[template(path = "issue_row.html")]
struct IssueRowFragment {
    issue: IssueRow,
}

#[derive(Template)]
#[template(path = "vaults.html")]
struct VaultsPage {
    vaults: Vec<VaultStatusDto>,
}

#[derive(Template)]
#[template(path = "vault_row.html")]
struct VaultRowFragment {
    vault: VaultStatusDto,
}

#[derive(Template)]
#[template(path = "remote_vaults.html")]
struct RemoteVaultsPage<'a> {
    bucket: &'a str,
    endpoint: &'a str,
    vaults: Vec<RemoteVaultDto>,
}

#[derive(Template)]
#[template(path = "remote_vault_device.html")]
struct RemoteVaultDeviceFragment {
    vault_id: String,
    local_path: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ConnectVaultForm {
    vault_id: String,
    local_path: String,
    #[serde(default, deserialize_with = "deserialize_checkbox")]
    no_default_filter: bool,
}

impl From<ConnectVaultForm> for ConnectVaultRequest {
    fn from(form: ConnectVaultForm) -> Self {
        Self {
            vault_id: form.vault_id,
            local_path: form.local_path,
            use_default_filter: !form.no_default_filter,
        }
    }
}

fn deserialize_checkbox<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    match String::deserialize(deserializer)?.as_str() {
        "true" | "on" | "1" => Ok(true),
        "false" | "off" | "0" => Ok(false),
        other => Err(serde::de::Error::custom(format!(
            "invalid checkbox value: {other}"
        ))),
    }
}

#[derive(Template)]
#[template(path = "login_notice.html")]
struct LoginNotice {
    expired: bool,
}

pub(super) async fn home(State(state): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    let page = vaults::load_status(state)
        .await
        .map(|(status, issues)| HomePage {
            vaults: status
                .vaults
                .into_iter()
                .map(VaultStatusRow::from)
                .collect(),
            issues: issues.into_iter().map(IssueRow::from).collect(),
        });
    render_page(page, &headers)
}

pub(super) async fn inbox(State(state): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    let page = inbox::load_issues(state, true)
        .await
        .map(|issues| InboxPage {
            issues: issues.into_iter().map(IssueRow::from).collect(),
        });
    render_page(page, &headers)
}

pub(super) async fn resolve_issue(
    State(state): State<Arc<WebState>>,
    ScreenPath(issue_id): ScreenPath<i64>,
    ScreenForm(request): ScreenForm<ResolveIssueRequest>,
) -> Response {
    let fragment = resolve_issue_row(state, issue_id, request.action).await;
    errors::render_fragment(StatusCode::OK, fragment)
}

async fn resolve_issue_row(
    state: Arc<WebState>,
    issue_id: i64,
    action: InboxAction,
) -> Result<IssueRowFragment, ApiFailure> {
    inbox::resolve_issue(Arc::clone(&state), issue_id, action).await?;
    let issue = inbox::load_issue(state, issue_id).await?;
    let mut row = IssueRow::from(issue);
    if action == InboxAction::ExcludePath && row.status == "Open" {
        row.status = "Exclusion added; re-evaluating";
        row.actions.clear();
    }
    Ok(IssueRowFragment { issue: row })
}

pub(super) async fn vaults(State(state): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    let page = vaults::load_vaults(state)
        .await
        .map(|vaults| VaultsPage { vaults });
    render_page(page, &headers)
}

pub(super) async fn connect_vault(
    State(state): State<Arc<WebState>>,
    ScreenForm(form): ScreenForm<ConnectVaultForm>,
) -> Response {
    let fragment = vaults::connect_vault(state, form.into())
        .await
        .map(|vault| VaultRowFragment { vault });
    errors::render_fragment(StatusCode::CREATED, fragment)
}

pub(super) async fn disconnect_vault(
    State(state): State<Arc<WebState>>,
    ScreenPath(vault_id): ScreenPath<String>,
) -> Response {
    match vaults::disconnect_vault(&state, &vault_id).await {
        Ok(()) => Html("").into_response(),
        Err(error) => error.into_fragment(),
    }
}

pub(super) async fn remote_vaults(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
) -> Response {
    let remote = &state.context.daemon.remote;
    let page = vaults::load_remote_vaults(Arc::clone(&state))
        .await
        .map(|vaults| RemoteVaultsPage {
            bucket: remote.bucket(),
            endpoint: remote.endpoint(),
            vaults,
        });
    render_page(page, &headers)
}

pub(super) async fn connect_remote_vault(
    State(state): State<Arc<WebState>>,
    ScreenForm(form): ScreenForm<ConnectVaultForm>,
) -> Response {
    let fragment = vaults::connect_vault(state, form.into())
        .await
        .map(|vault| RemoteVaultDeviceFragment {
            vault_id: vault.vault_id,
            local_path: Some(vault.local_path),
        });
    errors::render_fragment(StatusCode::OK, fragment)
}

pub(super) fn render_page(
    page: Result<impl Template, ApiFailure>,
    headers: &HeaderMap,
) -> Response {
    match page.and_then(|page| errors::render(&page)) {
        Ok(html) => html.into_response(),
        Err(error) => error.into_html(headers),
    }
}

#[derive(Deserialize)]
struct LoginQuery {
    code: String,
}

pub(super) async fn login(
    State(state): State<Arc<WebState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if method != Method::GET {
        return errors::method_not_allowed(uri, headers).await;
    }
    let Some(code) = login_code(&uri) else {
        return expired_login();
    };

    match state
        .sessions()
        .and_then(|mut sessions| sessions.login(&code, &state.cookie_name))
    {
        Ok(Some(cookie)) => (
            StatusCode::SEE_OTHER,
            [
                (header::LOCATION, HeaderValue::from_static("/")),
                (header::SET_COOKIE, cookie),
            ],
        )
            .into_response(),
        Ok(None) => expired_login(),
        Err(error) => errors::for_path(uri.path(), &headers, error),
    }
}

pub(super) async fn logout(
    State(state): State<Arc<WebState>>,
    Extension(session): Extension<SessionId>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    match end_session(&state, &session) {
        Ok(cookie) => (
            StatusCode::OK,
            [(header::SET_COOKIE, cookie)],
            [("hx-redirect", "/")],
        )
            .into_response(),
        Err(error) => errors::for_path(uri.path(), &headers, error),
    }
}

pub(super) async fn htmx() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        HTMX,
    )
}

pub(super) async fn stylesheet() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        STYLESHEET,
    )
}

pub(super) fn login_notice() -> Response {
    render_login_notice(StatusCode::UNAUTHORIZED, false)
}

fn expired_login() -> Response {
    render_login_notice(StatusCode::FORBIDDEN, true)
}

fn render_login_notice(status: StatusCode, expired: bool) -> Response {
    match errors::render(&LoginNotice { expired }) {
        Ok(html) => (status, html).into_response(),
        Err(error) => error.into_html(&HeaderMap::new()),
    }
}

fn login_code(uri: &Uri) -> Option<String> {
    decode_percent(uri.query()?)?;
    let Query(LoginQuery { code }) = Query::try_from_uri(uri).ok()?;
    (!code.is_empty()).then_some(code)
}

fn end_session(state: &WebState, session: &SessionId) -> Result<HeaderValue, ApiErrorCode> {
    let cookie = session_cookie(&state.cookie_name, None)?;
    state.sessions()?.logout(session);
    Ok(cookie)
}

struct VaultStatusRow {
    vault_id: String,
    state: &'static str,
    last_synced: String,
    last_error: String,
    watch_error: String,
}

impl From<VaultStatusDto> for VaultStatusRow {
    fn from(vault: VaultStatusDto) -> Self {
        Self {
            vault_id: vault.vault_id,
            state: match vault.state {
                VaultState::Hold => "hold",
                VaultState::Syncing => "syncing",
                VaultState::Synced => "synced",
            },
            last_synced: vault
                .last_synced_at_ms
                .map_or_else(|| "never".to_owned(), format_utc_minute),
            last_error: display_text(vault.last_error.unwrap_or_default()),
            watch_error: display_text(vault.watch_error.unwrap_or_default()),
        }
    }
}

struct IssueRow {
    id: i64,
    vault_id: String,
    kind: &'static str,
    target_path: String,
    detail_msg: String,
    created_at: String,
    status: &'static str,
    actions: Vec<IssueForm>,
}

impl From<InboxIssue> for IssueRow {
    fn from(issue: InboxIssue) -> Self {
        let actions = rules::available_actions(&issue)
            .into_iter()
            .filter_map(|action| IssueForm::for_action(action, &issue))
            .collect();
        let status = match issue.resolution {
            Some(resolution) => rules::resolution_name(resolution),
            None if issue.approval_requested => "Approval requested",
            None => "Open",
        };
        Self {
            id: issue.issue_id,
            vault_id: issue.vault_id,
            kind: rules::kind_name(issue.kind),
            target_path: display_text(issue.target_path),
            detail_msg: display_text(issue.detail_msg),
            created_at: format_utc_minute(issue.created_at_ms),
            status,
            actions,
        }
    }
}

struct IssueForm {
    value: &'static str,
    label: &'static str,
    confirm: Option<String>,
}

impl IssueForm {
    fn for_action(action: InboxAction, issue: &InboxIssue) -> Option<Self> {
        let (value, label, confirm) = match action {
            InboxAction::ApproveSync => ("approve_sync", "Approve sync", None),
            InboxAction::ApproveGc => ("approve_gc", "Empty trash", None),
            InboxAction::Acknowledge => ("acknowledge", "Acknowledge", None),
            InboxAction::ExcludePath => {
                let rule = ExclusionRule::from_exact_path(&issue.target_path).ok()?;
                let confirm = format!(
                    "Exclude \"{}\" and its descendants from syncing on this device? Existing files at the excluded path are kept. Other changes may sync.",
                    rule.as_str()
                );
                ("exclude_path", "Exclude path", Some(confirm))
            }
        };
        Some(Self {
            value,
            label,
            confirm,
        })
    }
}

fn display_text(text: String) -> String {
    if text.is_empty() {
        "-".to_owned()
    } else {
        text
    }
}
