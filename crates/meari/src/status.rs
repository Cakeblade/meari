use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use meari_core::index::{IssueInbox as _, StateIndex as _, VaultRecord, VaultState};
use meari_engine::lock::{daemon_running, vault_locked};

use crate::{CommandResult, Host, output_error, state, timestamp};

struct VaultStatus {
    vault: VaultRecord,
    state: &'static str,
    open_issues: usize,
}

pub(super) async fn run(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let state_dir = state::required_dir(host, state_dir)?;
    let (running, vaults) = tokio::task::spawn_blocking(move || read_status(&state_dir))
        .await
        .map_err(|error| format!("could not read status: {error}"))??;
    let daemon_state = if running { "running" } else { "not running" };
    writeln!(stdout, "daemon: {daemon_state}").map_err(|error| output_error(&error))?;
    if vaults.is_empty() {
        return writeln!(stdout, "no vaults registered").map_err(|error| output_error(&error));
    }
    for status in &vaults {
        write_vault(stdout, status)?;
    }
    Ok(())
}

fn read_status(state_dir: &Path) -> CommandResult<(bool, Vec<VaultStatus>)> {
    let running = daemon_running(state_dir)
        .map_err(|error| format!("could not check daemon status: {error}"))?;
    let Some(index) = state::open_existing(state_dir)? else {
        return Ok((running, Vec::new()));
    };
    let vaults = index.list_vaults().map_err(|error| error.to_string())?;
    let mut issue_counts = HashMap::<String, usize>::new();
    for issue in index
        .list_issues(false)
        .map_err(|error| error.to_string())?
    {
        *issue_counts.entry(issue.vault_id).or_default() += 1;
    }

    let mut status = Vec::with_capacity(vaults.len());
    for vault in vaults {
        let state = vault_status(state_dir, &vault)?;
        let open_issues = issue_counts.get(&vault.vault_id).copied().unwrap_or(0);
        status.push(VaultStatus {
            vault,
            state,
            open_issues,
        });
    }
    Ok((running, status))
}

fn vault_status(state_dir: &Path, vault: &VaultRecord) -> CommandResult<&'static str> {
    let locked = vault_locked(state_dir, &vault.vault_id).map_err(|error| {
        format!(
            "could not check the lock for vault {}: {error}",
            vault.vault_id
        )
    })?;
    if locked {
        return Ok("syncing");
    }
    Ok(match vault.state {
        VaultState::Hold => "hold",
        VaultState::Synced | VaultState::Syncing => "synced",
    })
}

fn write_vault(stdout: &mut dyn Write, status: &VaultStatus) -> CommandResult<()> {
    let vault = &status.vault;
    let last_synced = vault
        .last_synced_at_ms
        .map(timestamp::format_utc)
        .transpose()?;
    let last_synced = last_synced.as_deref().unwrap_or("never");
    writeln!(
        stdout,
        "{}: {}\n  path: {}\n  last synced: {last_synced}",
        vault.vault_id, status.state, vault.local_path
    )
    .map_err(|error| output_error(&error))?;
    if let Some(error) = &vault.last_error {
        writeln!(stdout, "  last error: {error}").map_err(|error| output_error(&error))?;
    }
    if let Some(error) = &vault.watch_error {
        writeln!(stdout, "  watch error: {error}").map_err(|error| output_error(&error))?;
    }
    writeln!(stdout, "  open issues: {}", status.open_issues).map_err(|error| output_error(&error))
}
