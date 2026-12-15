use std::io::Write;
use std::path::PathBuf;

use crate::{CommandResult, Host};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(windows)]
use windows as platform;

#[cfg(any(windows, target_os = "linux"))]
use {
    crate::settings::{self, Source},
    crate::{output_error, paths, state},
    std::path::Path,
};

#[cfg(any(windows, target_os = "linux"))]
pub(super) async fn install(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let (state_dir, source) = state::resolve_dir_with_source(host, state_dir)?;
    let state_dir = state::require_resolved_dir(state_dir)?;
    path_text(&state_dir, "state directory")?;
    let exe = executable(host)?;
    let settings_ready = settings::has_install_settings(&state_dir).await?;

    let explicit_state_dir = !matches!(source, Source::Default);
    platform::install(host, state_dir, explicit_state_dir, exe, stdout).await?;
    if !settings_ready {
        writeln!(stdout, "run meari setup first").map_err(|error| output_error(&error))?;
    }
    Ok(())
}

#[cfg(any(windows, target_os = "linux"))]
pub(super) async fn uninstall(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let state_dir = state::resolve_dir(host, state_dir)?;
    if let Some(path) = &state_dir {
        path_text(path, "state directory")?;
    }
    platform::uninstall(host, state_dir, stdout).await
}

#[cfg(any(windows, target_os = "linux"))]
fn executable(host: &dyn Host) -> CommandResult<PathBuf> {
    let exe = host
        .current_exe()
        .map(paths::without_extended_prefix)
        .map_err(|error| format!("could not determine the meari executable path: {error}"))?;
    path_text(&exe, "executable")?;
    if !exe.is_absolute() {
        return Err(format!(
            "executable path must be absolute: {}",
            exe.display()
        ));
    }
    Ok(exe)
}

#[cfg(any(windows, target_os = "linux"))]
fn path_text<'a>(path: &'a Path, label: &str) -> CommandResult<&'a str> {
    let text = path
        .to_str()
        .ok_or_else(|| format!("{label} path must be valid UTF-8: {}", path.display()))?;
    if text.chars().any(char::is_control) || (cfg!(windows) && text.contains('"')) {
        return Err(format!(
            "{label} path contains an unsupported character: {}",
            text.escape_debug()
        ));
    }
    Ok(text)
}

#[cfg(any(windows, target_os = "linux"))]
fn report_replacement(stdout: &mut dyn Write, previous: Option<&str>) -> CommandResult<()> {
    if let Some(previous) = previous {
        writeln!(
            stdout,
            "replaced the previous autostart command: {previous}"
        )
        .map_err(|error| output_error(&error))?;
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux")))]
pub(super) use unsupported as install;
#[cfg(not(any(windows, target_os = "linux")))]
pub(super) use unsupported as uninstall;

#[cfg(not(any(windows, target_os = "linux")))]
pub(super) async fn unsupported(
    _host: &dyn Host,
    _state_dir: Option<PathBuf>,
    _stdout: &mut dyn Write,
) -> CommandResult<()> {
    std::future::ready(Err("not supported on this platform".to_owned())).await
}
