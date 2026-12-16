use std::fmt::Display;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::{CommandResult, Host, output_error, state};

use super::files::{CONFIG_FILE, CREDENTIALS_FILE, read_config};
use super::resolve::{DaemonSettings, RemoteSettings, Resolved, Source};

pub(crate) async fn show(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let (state_dir, source) = state::resolve_dir_with_source(host, state_dir)?;
    let dir = state_dir.as_deref();
    let config_path = dir.map(|dir| dir.join(CONFIG_FILE));
    let credentials_path = dir.map(|dir| dir.join(CREDENTIALS_FILE));
    let config = read_config(dir).await?;
    let config_found = config.is_some();
    let config = config.unwrap_or_default();
    let daemon = DaemonSettings::resolve(dir, &config, None);
    let remote = RemoteSettings::resolve(host, dir, config).await?;
    let credentials_source = remote.credentials_source()?;
    let credentials_found = match (credentials_source, credentials_path.as_ref()) {
        (Source::Environment(_), Some(path)) => {
            let path = path.clone();
            tokio::task::spawn_blocking(move || {
                path.try_exists()
                    .map_err(|error| format!("{}: {error}", path.display()))
            })
            .await
            .map_err(|error| format!("could not check {CREDENTIALS_FILE}: {error}"))??
        }
        (source, _) => matches!(source, Source::File),
    };

    let mut write = || -> io::Result<()> {
        line(stdout, "state_dir", path_value(dir), source)?;
        file_line(stdout, "config_file", config_path.as_deref(), config_found)?;
        file_line(
            stdout,
            "credentials_file",
            credentials_path.as_deref(),
            credentials_found,
        )?;
        optional_text(stdout, "device_name", &remote.device_name)?;
        optional_text(stdout, "remote.endpoint", &remote.endpoint)?;
        optional_text(stdout, "remote.bucket", &remote.bucket)?;
        line(
            stdout,
            "remote.region",
            one_line(&remote.region.value),
            remote.region.source,
        )?;
        setting(stdout, "remote.allow_http", &remote.allow_http)?;
        match credentials_source {
            Source::Environment(_) => line(stdout, "credentials", "set", "env")?,
            Source::File => line(stdout, "credentials", "set", Source::File)?,
            Source::Argument | Source::Default | Source::NotSet => {
                line(stdout, "credentials", "-", Source::NotSet)?;
            }
        }
        setting(stdout, "daemon.http_port", &daemon.http_port)?;
        setting(stdout, "daemon.poll_interval", &daemon.poll_interval)?;
        setting(stdout, "daemon.debounce", &daemon.debounce)?;
        line(
            stdout,
            "daemon.log_file",
            path_value(daemon.log_file.value.as_deref()),
            daemon.log_file.source,
        )?;
        setting(stdout, "daemon.log_max_size", &daemon.log_max_size)?;
        setting(stdout, "trash.retention", &daemon.gc.retention)?;
        setting(stdout, "trash.limit_entries", &daemon.trash_limit_entries)?;
        setting(stdout, "trash.limit_size", &daemon.trash_limit_size)?;
        setting(stdout, "gc.interval", &daemon.gc_interval)?;
        setting(stdout, "gc.grace", &daemon.gc.grace)?;
        setting(
            stdout,
            "safety.max_batch_create_count",
            &daemon.safety.create_count,
        )?;
        setting(
            stdout,
            "safety.max_batch_upload_bytes",
            &daemon.safety.upload_bytes,
        )?;
        setting(
            stdout,
            "safety.max_batch_delete_count",
            &daemon.safety.delete_count,
        )
    };
    write().map_err(|error| output_error(&error))
}

fn path_value(path: Option<&Path>) -> String {
    path.map_or_else(|| "-".to_owned(), |path| one_line(&path.to_string_lossy()))
}

fn one_line(value: &str) -> String {
    value.replace('\r', "\\r").replace('\n', "\\n")
}

fn file_line(out: &mut dyn Write, key: &str, path: Option<&Path>, found: bool) -> io::Result<()> {
    let status = if found { "found" } else { "not found" };
    line(out, key, path_value(path), status)
}

fn optional_text(
    out: &mut dyn Write,
    key: &str,
    value: &Resolved<Option<String>>,
) -> io::Result<()> {
    line(
        out,
        key,
        one_line(value.value.as_deref().unwrap_or("-")),
        value.source,
    )
}

fn setting(out: &mut dyn Write, key: &str, value: &Resolved<impl Display>) -> io::Result<()> {
    line(out, key, &value.value, value.source)
}

fn line(
    out: &mut dyn Write,
    key: &str,
    value: impl Display,
    source: impl Display,
) -> io::Result<()> {
    writeln!(out, "{key} = {value} ({source})")
}
