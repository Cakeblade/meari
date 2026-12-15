use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use crate::atomic_file::TemporaryFile;
use crate::settings::nonempty_var;
use crate::{CommandResult, Host, output_error, state};

use super::{path_text, report_replacement};

const UNIT_NAME: &str = "meari.service";
const MARKER: &str = "# Written by meari install; meari uninstall removes this file.";
const UNIT_MODE: u32 = 0o644;

pub(super) async fn install(
    host: &dyn Host,
    state_dir: PathBuf,
    explicit_state_dir: bool,
    exe: PathBuf,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let state_arg = explicit_state_dir.then_some(state_dir.as_path());
    let command = exec_start(&exe, state_arg)?;
    let unit = unit_path(host)?;
    let path = unit.clone();
    let text = unit_text(&command);
    let previous = tokio::task::spawn_blocking(move || install_unit(&path, &state_dir, &text))
        .await
        .map_err(|error| format!("could not install the systemd unit: {error}"))??;
    let previous_text = previous
        .as_ref()
        .map(|unit| String::from_utf8_lossy(&unit.bytes));
    let previous = previous_text.as_deref().and_then(|text| {
        text.lines()
            .find_map(|line| line.strip_prefix("ExecStart="))
    });
    if previous == Some(command.as_str()) {
        return Ok(());
    }
    report_replacement(stdout, previous)?;
    writeln!(stdout, "wrote {}", unit.display()).map_err(|error| output_error(&error))?;
    writeln!(
        stdout,
        "systemctl --user daemon-reload\n\
         systemctl --user enable --now meari\n\
         journalctl --user -u meari -f\n\
         optional: loginctl enable-linger \"$USER\""
    )
    .map_err(|error| output_error(&error))
}

fn exec_start(exe: &Path, state_arg: Option<&Path>) -> CommandResult<String> {
    let exe = path_text(exe, "executable")?;
    if exe.contains('$') {
        return Err(format!(
            "the systemd executable path cannot contain '$': {exe}"
        ));
    }
    let mut command = quote_path(exe);
    if let Some(state_dir) = state_arg {
        command.push_str(" --state-dir ");
        command.push_str(&quote_path(path_text(state_dir, "state directory")?));
    }
    command.push_str(" daemon");
    Ok(command)
}

fn quote_path(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    format!("\"{escaped}\"")
}

fn unit_path(host: &dyn Host) -> CommandResult<PathBuf> {
    let config = state::absolute_var(host, "XDG_CONFIG_HOME")
        .or_else(|| nonempty_var(host, "HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or_else(|| "could not determine the systemd user unit directory; set HOME or an absolute XDG_CONFIG_HOME".to_owned())?;
    Ok(config.join("systemd").join("user").join(UNIT_NAME))
}

fn unit_text(command: &str) -> String {
    format!(
        "{MARKER}\n\
         [Unit]\n\
         Description=Meari sync daemon\n\
         After=network-online.target\n\
         \n\
         [Service]\n\
         # glibc returns memory to the OS after rounds (usage.md §6)\n\
         Environment=MALLOC_ARENA_MAX=2\n\
         Environment=MALLOC_MMAP_THRESHOLD_=131072\n\
         Environment=MALLOC_TRIM_THRESHOLD_=131072\n\
         ExecStart={command}\n\
         Restart=on-failure\n\
         RestartSec=30\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

fn install_unit(unit: &Path, state_dir: &Path, text: &str) -> CommandResult<Option<ExistingUnit>> {
    let previous = read_unit(unit)?;
    create_directory(state_dir)?;
    if previous
        .as_ref()
        .is_some_and(|unit| unit.bytes == text.as_bytes() && unit.mode == UNIT_MODE)
    {
        return Ok(previous);
    }
    let dir = unit
        .parent()
        .ok_or_else(|| format!("no parent directory for {}", unit.display()))?;
    create_directory(dir)?;
    let staged = TemporaryFile::stage(dir, UNIT_NAME, text.as_bytes(), UNIT_MODE)?;
    // The file needs its final mode even under a restrictive umask.
    staged.set_mode(UNIT_MODE)?;
    staged.install(unit)?;
    Ok(previous)
}

struct ExistingUnit {
    bytes: Vec<u8>,
    mode: u32,
}

fn read_unit(unit: &Path) -> CommandResult<Option<ExistingUnit>> {
    let metadata = match fs::symlink_metadata(unit) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("could not access {}: {error}", unit.display())),
    };
    if !metadata.is_file() {
        return Err(format!(
            "not a regular systemd unit file: {}",
            unit.display()
        ));
    }
    let bytes =
        fs::read(unit).map_err(|error| format!("could not read {}: {error}", unit.display()))?;
    let first_line = bytes
        .split(|byte| *byte == b'\n')
        .next()
        .unwrap_or_default();
    if first_line.strip_suffix(b"\r").unwrap_or(first_line) != MARKER.as_bytes() {
        return Err(format!(
            "systemd unit was not written by meari install: {}",
            unit.display()
        ));
    }
    Ok(Some(ExistingUnit {
        bytes,
        mode: metadata.permissions().mode() & 0o7777,
    }))
}

fn create_directory(path: &Path) -> CommandResult<()> {
    fs::create_dir_all(path)
        .map_err(|error| format!("could not create {}: {error}", path.display()))
}

pub(super) async fn uninstall(
    host: &dyn Host,
    _state_dir: Option<PathBuf>,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let unit = unit_path(host)?;
    let path = unit.clone();
    let managed = tokio::task::spawn_blocking(move || read_unit(&path))
        .await
        .map_err(|error| format!("could not inspect the systemd unit: {error}"))??
        .is_some();
    writeln!(
        stdout,
        "To stop and disable the service, run: systemctl --user disable --now meari"
    )
    .map_err(|error| output_error(&error))?;
    if managed {
        tokio::task::spawn_blocking(move || remove_unit(&unit))
            .await
            .map_err(|error| format!("could not uninstall the systemd unit: {error}"))??;
    }
    writeln!(stdout, "systemctl --user daemon-reload").map_err(|error| output_error(&error))
}

fn remove_unit(unit: &Path) -> CommandResult<()> {
    if read_unit(unit)?.is_none() {
        return Ok(());
    }
    match fs::remove_file(unit) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("could not remove {}: {error}", unit.display())),
    }
}
