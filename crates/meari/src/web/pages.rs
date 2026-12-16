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
use meari_core::index::{InboxIssue, IssueKind, IssueResolution, VaultState};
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
    if action == InboxAction::ExcludePath && row.status == "열림" {
        row.status = "제외 규칙 추가됨 · 재평가 중";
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
                VaultState::Hold => "보류",
                VaultState::Syncing => "동기화 중",
                VaultState::Synced => "동기화됨",
            },
            last_synced: vault
                .last_synced_at_ms
                .map_or_else(|| "없음".to_owned(), format_utc_minute),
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
            Some(resolution) => issue_resolution_label(resolution),
            None if issue.approval_requested => "결재 요청됨",
            None => "열림",
        };
        Self {
            id: issue.issue_id,
            vault_id: issue.vault_id,
            kind: issue_kind_label(issue.kind),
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
            InboxAction::ApproveSync => ("approve_sync", "동기화 승인", None),
            InboxAction::ApproveGc => ("approve_gc", "휴지통 비우기", None),
            InboxAction::Acknowledge => ("acknowledge", "확인", None),
            InboxAction::ExcludePath => {
                let rule = ExclusionRule::from_exact_path(&issue.target_path).ok()?;
                let confirm = format!(
                    "\"{}\" 및 하위 항목을 이 기기의 동기화에서 제외할까요? 제외된 경로의 기존 파일은 유지되며, 다른 변경 사항은 계속 동기화될 수 있습니다.",
                    rule.as_str()
                );
                ("exclude_path", "경로 제외", Some(confirm))
            }
        };
        Some(Self {
            value,
            label,
            confirm,
        })
    }
}

fn issue_kind_label(kind: IssueKind) -> &'static str {
    match kind {
        IssueKind::Conflict => "충돌",
        IssueKind::Blocked => "차단됨",
        IssueKind::MassChangeHold => "보류",
        IssueKind::TrashThreshold => "휴지통 한도",
    }
}

fn issue_resolution_label(resolution: IssueResolution) -> &'static str {
    match resolution {
        IssueResolution::Acknowledged => "확인됨",
        IssueResolution::Completed => "완료됨",
        IssueResolution::Superseded => "대체됨",
    }
}

fn display_text(text: String) -> String {
    if text.is_empty() {
        "-".to_owned()
    } else {
        text
    }
}
