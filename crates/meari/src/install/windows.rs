use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use meari_core::api::APP_USER_MODEL_ID;

use crate::atomic_file::TemporaryFile;
use crate::{CommandResult, Host, RegistryValue, UserRegistry, output_error};

use super::{path_text, report_replacement};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const STARTUP_APPROVED: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const APP_NAME: &str = "Meari";
const ICON_NAME: &str = "meari.png";
const ICON_BYTES: &[u8] = include_bytes!("../../assets/meari-icon.png");

pub(super) async fn install(
    host: &dyn Host,
    state_dir: PathBuf,
    explicit_state_dir: bool,
    exe: PathBuf,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let registry = user_registry(host)?;
    let tray = exe.with_file_name("meari-tray.exe");
    let state_arg = explicit_state_dir.then_some(state_dir.as_path());
    let command = run_command(&tray, state_arg)?;
    let icon = state_dir.join(ICON_NAME);
    let icon_uri = path_text(&icon, "notification icon")?;
    let source_key = notification_key();
    let previous = registry
        .get(RUN, APP_NAME)
        .map_err(|error| error.to_string())?;
    let previous = registry_text(previous.as_ref());

    tokio::task::spawn_blocking(move || {
        check_tray(&tray)?;
        write_icon(&state_dir)
    })
    .await
    .map_err(|error| format!("could not prepare Windows startup files: {error}"))??;

    // The tray uses DisplayName to detect registration, so publish the icon first.
    // IconBackgroundColor = "0" keeps a transparent background behind the multicolor circle.
    set_string(registry, &source_key, "IconUri", icon_uri)?;
    set_string(registry, &source_key, "IconBackgroundColor", "0")?;
    set_string(registry, &source_key, "DisplayName", APP_NAME)?;
    set_string(registry, RUN, APP_NAME, &command)?;
    let disabled = startup_disabled(registry)?;
    if previous != Some(command.as_str()) {
        report_replacement(stdout, previous)?;
        write_install_output(stdout, &source_key, &icon, &command)
            .map_err(|error| output_error(&error))?;
    }
    if disabled {
        writeln!(
            stdout,
            "Meari is turned off in Windows Settings > Apps > Startup apps; turn it on there to start at logon"
        )
        .map_err(|error| output_error(&error))?;
    }
    Ok(())
}

fn user_registry(host: &dyn Host) -> CommandResult<&dyn UserRegistry> {
    host.user_registry()
        .ok_or_else(|| "the current user's Windows registry is unavailable".to_owned())
}

fn run_command(tray: &Path, state_arg: Option<&Path>) -> CommandResult<String> {
    let mut command = format!(
        "{} --start-daemon",
        quote_path(path_text(tray, "meari-tray")?)
    );
    if let Some(state_dir) = state_arg {
        command.push_str(" --state-dir ");
        command.push_str(&quote_path(path_text(state_dir, "state directory")?));
    }
    Ok(command)
}

fn quote_path(text: &str) -> String {
    let trailing = text.len() - text.trim_end_matches('\\').len();
    format!("\"{text}{}\"", "\\".repeat(trailing))
}

fn notification_key() -> String {
    format!(r"Software\Classes\AppUserModelId\{APP_USER_MODEL_ID}")
}

fn registry_text(value: Option<&RegistryValue>) -> Option<&str> {
    match value {
        Some(RegistryValue::String(text)) => Some(text),
        Some(RegistryValue::Binary(_)) | None => None,
    }
}

fn check_tray(tray: &Path) -> CommandResult<()> {
    match fs::metadata(tray) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(format!("meari-tray is not a file: {}", tray.display())),
        Err(error) => Err(format!(
            "could not find meari-tray at {}: {error}",
            tray.display()
        )),
    }
}

fn write_icon(state_dir: &Path) -> CommandResult<()> {
    let icon = state_dir.join(ICON_NAME);
    match fs::read(&icon) {
        Ok(bytes) if bytes == ICON_BYTES => return Ok(()),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not read {}: {error}", icon.display())),
    }
    fs::create_dir_all(state_dir)
        .map_err(|error| format!("could not create {}: {error}", state_dir.display()))?;
    TemporaryFile::stage(state_dir, ICON_NAME, ICON_BYTES)?.install(&icon)
}

fn set_string(registry: &dyn UserRegistry, key: &str, name: &str, text: &str) -> CommandResult<()> {
    registry
        .set(key, name, &RegistryValue::String(text.to_owned()))
        .map_err(|error| error.to_string())
}

fn startup_disabled(registry: &dyn UserRegistry) -> CommandResult<bool> {
    match registry.get(STARTUP_APPROVED, APP_NAME) {
        Ok(Some(RegistryValue::Binary(bytes))) => {
            Ok(bytes.first().is_some_and(|byte| byte & 1 != 0))
        }
        Ok(Some(RegistryValue::String(_)) | None) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

fn write_install_output(
    stdout: &mut dyn Write,
    source_key: &str,
    icon: &Path,
    command: &str,
) -> io::Result<()> {
    writeln!(stdout, "wrote {}", icon.display())?;
    writeln!(
        stdout,
        "set HKCU\\{source_key}\\IconUri = {}",
        icon.display()
    )?;
    writeln!(stdout, "set HKCU\\{source_key}\\DisplayName = {APP_NAME}")?;
    writeln!(stdout, "set HKCU\\{RUN}\\{APP_NAME} = {command}")?;
    writeln!(
        stdout,
        "starts at the next logon; to start it now run: {command}"
    )?;
    writeln!(
        stdout,
        "if you created the old \"Meari tray\" or \"Meari daemon\" scheduled tasks, remove them: Unregister-ScheduledTask -TaskName \"Meari tray\""
    )
}

pub(super) async fn uninstall(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let registry = user_registry(host)?;
    let source_key = notification_key();
    registry
        .delete_value(RUN, APP_NAME)
        .map_err(|error| error.to_string())?;
    registry
        .delete_value(STARTUP_APPROVED, APP_NAME)
        .map_err(|error| error.to_string())?;
    if let Some(icon) = registered_icon(registry, &source_key)? {
        remove_icon(icon).await?;
    }
    registry
        .delete_key(&source_key)
        .map_err(|error| error.to_string())?;
    if let Some(state_dir) = state_dir {
        remove_icon(state_dir.join(ICON_NAME)).await?;
    }
    writeln!(
        stdout,
        "To stop a running Meari daemon and tray, select Stop daemon and then Quit tray in the tray menu."
    )
    .map_err(|error| output_error(&error))
}

fn registered_icon(
    registry: &dyn UserRegistry,
    source_key: &str,
) -> CommandResult<Option<PathBuf>> {
    match registry.get(source_key, "IconUri") {
        Ok(value) => Ok(registry_text(value.as_ref())
            .map(PathBuf::from)
            .filter(|path| path.file_name().is_some_and(|name| name == ICON_NAME))),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

async fn remove_icon(path: PathBuf) -> CommandResult<()> {
    tokio::task::spawn_blocking(move || match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("could not remove {}: {error}", path.display())),
    })
    .await
    .map_err(|error| format!("could not remove the notification icon: {error}"))?
}
