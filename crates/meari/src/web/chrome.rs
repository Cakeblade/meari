//! Shared navigation chrome and vault header data for dashboard pages.

use std::path::Path;
use std::sync::Arc;

use meari_core::api::{ApiErrorCode, VaultStatusDto};
use meari_core::index::{VaultRecord, VaultState};
use meari_engine::lock::vault_locked;

use crate::timestamp::format_utc_minute;

use super::WebState;
use super::errors::ApiFailure;

/// Sidebar summary for a locally registered vault.
pub(super) struct SidebarVault {
    pub vault_id: String,
    pub state_code: &'static str,
    pub state_label: &'static str,
    pub is_hold: bool,
}

/// Shared sidebar navigation and notification state for full HTML pages.
pub(super) struct PageChrome {
    pub vaults: Vec<SidebarVault>,
    pub open_issues: usize,
    pub active_nav: &'static str,
    pub active_vault: String,
    pub show_issue_banner: bool,
    pub port: u16,
    pub bucket: String,
    pub setup_mode: bool,
}

/// Shared vault identity, sync state, and subtab state for vault-scoped pages.
pub(super) struct VaultHeader {
    pub vault_id: String,
    pub local_path: String,
    pub state_code: &'static str,
    pub state_label: &'static str,
    pub last_synced: String,
    pub last_error: Option<String>,
    pub watch_error: Option<String>,
    pub active_tab: &'static str,
}

pub(super) fn setup_chrome(state: &WebState) -> PageChrome {
    PageChrome {
        vaults: Vec::new(),
        open_issues: 0,
        active_nav: "settings",
        active_vault: String::new(),
        show_issue_banner: false,
        port: state.context.port,
        bucket: "미설정".to_owned(),
        setup_mode: true,
    }
}

/// Loads the sidebar vault list and open issue count for the page frame.
pub(super) async fn load_chrome(
    state: &Arc<WebState>,
    active_nav: &'static str,
    active_vault: Option<&str>,
) -> Result<PageChrome, ApiFailure> {
    let daemon = state.daemon()?;
    let Some(daemon) = daemon else {
        let mut chrome = setup_chrome(state);
        chrome.active_nav = active_nav;
        active_vault
            .unwrap_or_default()
            .clone_into(&mut chrome.active_vault);
        return Ok(chrome);
    };
    let state = Arc::clone(state);
    let active_vault = active_vault.unwrap_or_default().to_owned();
    tokio::task::spawn_blocking(move || {
        let vaults = state.context.index.list_vaults().map_err(|_| {
            ApiFailure::new(ApiErrorCode::Internal, "The vault list could not be read.")
        })?;
        let counts = state.context.inbox.issue_counts().map_err(|_| {
            ApiFailure::new(
                ApiErrorCode::Internal,
                "The issue counts could not be read.",
            )
        })?;
        let state_dir = &state.context.state_dir;
        let sidebar_vaults = vaults
            .into_iter()
            .map(|record| {
                let effective = resolve_vault_state(state_dir, &record)?;
                Ok(sidebar_vault(record.vault_id, effective))
            })
            .collect::<Result<Vec<_>, ApiFailure>>()?;
        Ok(PageChrome {
            vaults: sidebar_vaults,
            open_issues: counts.unresolved,
            active_nav,
            active_vault,
            show_issue_banner: active_nav != "inbox",
            port: state.context.port,
            bucket: daemon.remote.bucket().to_owned(),
            setup_mode: false,
        })
    })
    .await
    .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The page chrome task failed."))?
}

/// Builds `PageChrome` from an already-loaded status snapshot.
pub(super) fn chrome_from_status(
    state: &WebState,
    vaults: &[VaultStatusDto],
    open_issues: usize,
    active_nav: &'static str,
    active_vault: Option<&str>,
    show_issue_banner: bool,
) -> Result<PageChrome, ApiFailure> {
    let daemon = state.daemon()?;
    let (bucket, setup_mode) = match daemon {
        Some(daemon) => (daemon.remote.bucket().to_owned(), false),
        None => ("미설정".to_owned(), true),
    };
    Ok(PageChrome {
        vaults: vaults
            .iter()
            .map(|vault| sidebar_vault(vault.vault_id.clone(), vault.state))
            .collect(),
        open_issues,
        active_nav,
        active_vault: active_vault.unwrap_or_default().to_owned(),
        show_issue_banner,
        port: state.context.port,
        bucket,
        setup_mode,
    })
}

/// Builds a `VaultHeader` from a database `VaultRecord`.
pub(super) fn vault_header(record: &VaultRecord, active_tab: &'static str) -> VaultHeader {
    let (state_code, state_label) = state_presentation(record.state);
    VaultHeader {
        vault_id: record.vault_id.clone(),
        local_path: record.local_path.clone(),
        state_code,
        state_label,
        last_synced: format_last_synced(record.last_synced_at_ms),
        last_error: non_empty(record.last_error.clone()),
        watch_error: non_empty(record.watch_error.clone()),
        active_tab,
    }
}

/// Builds a `VaultHeader` from a `VaultStatusDto`.
pub(super) fn vault_header_from_dto(
    vault: &VaultStatusDto,
    active_tab: &'static str,
) -> VaultHeader {
    let (state_code, state_label) = state_presentation(vault.state);
    VaultHeader {
        vault_id: vault.vault_id.clone(),
        local_path: vault.local_path.clone(),
        state_code,
        state_label,
        last_synced: format_last_synced(vault.last_synced_at_ms),
        last_error: non_empty(vault.last_error.clone()),
        watch_error: non_empty(vault.watch_error.clone()),
        active_tab,
    }
}

/// Loads a vault's header metadata and effective lock state from the local index.
pub(super) async fn load_vault_header(
    state: &Arc<WebState>,
    vault_id: &str,
    active_tab: &'static str,
) -> Result<VaultHeader, ApiFailure> {
    let state = Arc::clone(state);
    let vault_id = vault_id.to_owned();
    tokio::task::spawn_blocking(move || {
        let record = state
            .context
            .index
            .get_vault(&vault_id)
            .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The vault could not be read."))?
            .ok_or_else(|| ApiFailure::new(ApiErrorCode::NotFound, "The vault was not found."))?;
        let mut header = vault_header(&record, active_tab);
        if record.state != VaultState::Hold
            && vault_locked(&state.context.state_dir, &record.vault_id).map_err(|_| {
                ApiFailure::new(
                    ApiErrorCode::Internal,
                    "The vault lock could not be checked.",
                )
            })?
        {
            let (state_code, state_label) = state_presentation(VaultState::Syncing);
            header.state_code = state_code;
            header.state_label = state_label;
        }
        Ok(header)
    })
    .await
    .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The vault header task failed."))?
}

fn resolve_vault_state(state_dir: &Path, record: &VaultRecord) -> Result<VaultState, ApiFailure> {
    if record.state == VaultState::Hold {
        Ok(VaultState::Hold)
    } else if vault_locked(state_dir, &record.vault_id).map_err(|_| {
        ApiFailure::new(
            ApiErrorCode::Internal,
            "The vault lock could not be checked.",
        )
    })? {
        Ok(VaultState::Syncing)
    } else {
        Ok(VaultState::Synced)
    }
}

fn sidebar_vault(vault_id: String, state: VaultState) -> SidebarVault {
    let (state_code, state_label) = state_presentation(state);
    SidebarVault {
        vault_id,
        state_code,
        state_label,
        is_hold: state == VaultState::Hold,
    }
}

fn state_presentation(state: VaultState) -> (&'static str, &'static str) {
    match state {
        VaultState::Synced => ("synced", "동기화됨"),
        VaultState::Syncing => ("syncing", "동기화 중"),
        VaultState::Hold => ("hold", "보류"),
    }
}

fn format_last_synced(timestamp_ms: Option<i64>) -> String {
    timestamp_ms.map_or_else(|| "없음".to_owned(), format_utc_minute)
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.is_empty())
}
