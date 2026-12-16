use meari_core::api::{APP_USER_MODEL_ID, DaemonState, DaemonStatusResponse, VaultStatusDto};

const TOOLTIP_LIMIT: usize = 127;
const VAULT_ERROR_LIMIT: usize = 2;

/// Visual state of the tray icon derived from daemon status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayState {
    /// No daemon is running or reachable.
    Offline,
    /// The daemon is running and idle with no open issues.
    Normal,
    /// The daemon is actively uploading or downloading blobs.
    Transferring,
    /// The daemon requires user attention due to unresolved issues.
    Attention,
}

/// Maps an optional daemon status response to a [`TrayState`].
pub fn tray_state(status: Option<&DaemonStatusResponse>) -> TrayState {
    match status.map(|status| status.daemon_state) {
        None => TrayState::Offline,
        Some(DaemonState::Idle) => TrayState::Normal,
        Some(DaemonState::Syncing) => TrayState::Transferring,
        Some(DaemonState::AttentionRequired | DaemonState::SetupRequired) => TrayState::Attention,
    }
}

/// Stateful view model tracking daemon status, start progress, and new issues.
#[derive(Debug, Default)]
pub struct TrayModel {
    status: Option<DaemonStatusResponse>,
    issue_baseline: Option<i64>,
    watching_start: bool,
    start_failure: Option<String>,
}

/// Snapshot of tray UI properties derived from [`TrayModel`].
#[derive(Debug)]
pub struct View {
    /// Current icon state.
    pub state: TrayState,
    /// Tooltip text truncated to fit Windows tray limits.
    pub tooltip: String,
    /// Whether opening the web dashboard is enabled.
    pub can_open: bool,
    /// Whether starting the daemon is enabled.
    pub can_start: bool,
    /// Whether stopping the daemon is enabled.
    pub can_stop: bool,
}

impl TrayModel {
    /// Creates an empty tray model with no daemon status.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a poll and returns the number of new issues since the previous response.
    pub fn on_status(&mut self, status: Option<DaemonStatusResponse>) -> Option<u64> {
        self.status = status;
        let status = self.status.as_ref()?;
        self.start_failure = None;

        let latest = status.latest_issue_id.unwrap_or_default();
        let baseline = self.issue_baseline.replace(latest)?;
        (latest > baseline).then(|| latest.abs_diff(baseline))
    }

    /// Marks that a daemon launch attempt is in progress.
    pub fn on_start_requested(&mut self) {
        self.watching_start = true;
    }

    /// Records completion of a daemon launch attempt and any error message.
    pub fn on_start_finished(&mut self, failure: Option<String>) {
        self.watching_start = false;
        self.start_failure = failure;
    }

    /// Computes the current [`View`] from the tracked model state.
    pub fn view(&self) -> View {
        let online = self.status.is_some();
        View {
            state: tray_state(self.status.as_ref()),
            tooltip: tooltip(self.status.as_ref(), self.start_failure.as_deref()),
            can_open: online,
            can_start: !online && !self.watching_start,
            can_stop: online,
        }
    }
}

fn tooltip(status: Option<&DaemonStatusResponse>, start_failure: Option<&str>) -> String {
    let Some(status) = status else {
        let Some(failure) = start_failure else {
            return "Meari: 데몬 꺼짐".to_owned();
        };
        let mut text = "Meari: 시작 실패: ".to_owned();
        let budget = TOOLTIP_LIMIT - text.encode_utf16().count();
        append_shortened(&mut text, failure.chars(), budget);
        return text;
    };

    let mut text = match status.daemon_state {
        DaemonState::SetupRequired => "Meari: 초기 설정 필요".to_owned(),
        DaemonState::Idle => "Meari: 정상 (대기 중)".to_owned(),
        DaemonState::Syncing => format!(
            "Meari: 동기화 중 ↑{} ↓{}",
            status.active_transfers.uploading, status.active_transfers.downloading,
        ),
        DaemonState::AttentionRequired => match status.unresolved_issue_count {
            0 => "Meari: 확인 필요".to_owned(),
            count => format!("Meari: 열린 이슈 {count}건"),
        },
    };
    append_vault_errors(&mut text, &status.vaults);
    text
}

fn append_vault_errors(text: &mut String, vaults: &[VaultStatusDto]) {
    let errors: Vec<_> = vaults
        .iter()
        .filter_map(|vault| {
            vault
                .last_error
                .as_deref()
                .or(vault.watch_error.as_deref())
                .map(|error| (vault.vault_id.as_str(), error))
        })
        .take(VAULT_ERROR_LIMIT + 1)
        .collect();
    let count = errors.len().min(VAULT_ERROR_LIMIT);
    let more = errors.len() > count;
    let marker = if more { "\n…" } else { "" };
    let mut remaining =
        TOOLTIP_LIMIT - text.encode_utf16().count() - count - marker.encode_utf16().count();
    let reserved = errors.get(1).map_or(0, |(id, error)| {
        id.encode_utf16()
            .chain(": ".encode_utf16())
            .chain(error.encode_utf16())
            .take(remaining / 2)
            .count()
    });
    let mut budget = remaining - reserved;
    for (id, error) in errors.into_iter().take(count) {
        text.push('\n');
        let line = id.chars().chain(": ".chars()).chain(error.chars());
        remaining -= append_shortened(text, line, budget);
        budget = remaining;
    }
    text.push_str(marker);
}

fn append_shortened(text: &mut String, chars: impl Iterator<Item = char>, budget: usize) -> usize {
    let mut used = 0;
    for character in chars {
        let width = character.len_utf16();
        if used + width > budget {
            break;
        }
        text.push(match character {
            '\r' | '\n' | '\0' => ' ',
            _ => character,
        });
        used += width;
    }
    used
}

/// Formats a notification title and body for newly detected issues.
pub fn new_issue_message(count: u64) -> (String, String) {
    (
        format!("Meari: 새 이슈 {count}건"),
        "대시보드를 열어 이슈를 확인하세요.".to_owned(),
    )
}

/// The app id for a notification, given the registered `DisplayName` (None when absent).
pub fn notification_app_id(display_name: Option<&str>) -> Option<&'static str> {
    if display_name?.trim().is_empty() {
        None
    } else {
        Some(APP_USER_MODEL_ID)
    }
}
