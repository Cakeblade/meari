use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};

use meari_core::index::{RemoteIdentity, StateIndex};
use meari_core::storage::StorageError;
use meari_engine::lock::daemon_running;
use meari_storage::s3::{S3Config, SecretString};

use crate::args::Setup;
use crate::{CommandResult, Host, output_error, state};

use super::files::{
    CONFIG_FILE, CREDENTIALS_FILE, ConfigFile, Credentials, read_config_document, read_credentials,
};
use super::resolve::{
    DEFAULT_REGION, ENDPOINT_ERROR, active_env_overrides, valid_endpoint, validate_device_name,
};
use super::values::nonempty_text;

mod config;
mod save;

pub(crate) use config::{expected as expected_config, render as render_config};
pub(crate) use save::write as write_settings_files;

pub(crate) struct VaultMismatch {
    pub(crate) vault_id: String,
    pub(crate) detail: String,
}

pub(crate) enum VaultCheckError {
    StatePath(String),
    Index(String),
}

impl From<VaultCheckError> for String {
    fn from(error: VaultCheckError) -> Self {
        match error {
            VaultCheckError::StatePath(message) | VaultCheckError::Index(message) => message,
        }
    }
}

pub(crate) async fn run(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    args: Setup,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let state_dir = state::required_dir(host, state_dir)?;
    let (current, original) = read_config_document(Some(&state_dir)).await?.map_or_else(
        || (ConfigFile::default(), None),
        |(file, text)| (file, Some(text)),
    );
    let credentials = read_credentials(Some(&state_dir)).await?;
    let (device_name, remote) = select_input(host, &args, &current, credentials.as_ref())?;

    let config_path = state_dir.join(CONFIG_FILE);
    let identity = RemoteIdentity::new(&remote.endpoint, &remote.bucket);
    let expected = config::expected(current, device_name, &remote);
    let config_text = tokio::task::spawn_blocking(move || {
        config::render(&config_path, original.as_deref(), &expected)
    })
    .await
    .map_err(|error| format!("could not prepare configuration: {error}"))??;

    if !args.no_check {
        check_connection(host, &remote, credentials.as_ref()).await?;
    }
    let credentials_text = credentials_document(&remote)?;
    let save_dir = state_dir.clone();
    let notices = tokio::task::spawn_blocking(move || {
        let notices = read_notices(&save_dir, &identity)?;
        save::write(&save_dir, &credentials_text, &config_text)?;
        Ok::<_, String>(notices)
    })
    .await
    .map_err(|error| format!("could not save settings: {error}"))??;
    write_notices(host, stdout, &state_dir, &notices).map_err(|error| output_error(&error))
}

fn select_input(
    host: &dyn Host,
    args: &Setup,
    current: &ConfigFile,
    credentials: Option<&Credentials>,
) -> CommandResult<(String, S3Config)> {
    let terminal = host.stdin_is_terminal();
    let device_name = select_text(
        host,
        terminal,
        args.device_name.as_deref(),
        current.device_name.as_deref(),
        "Device name",
        "--device-name",
    )?;
    validate_device_name(&device_name)
        .map_err(|reason| format!("invalid --device-name: {reason}"))?;
    let endpoint = select_text(
        host,
        terminal,
        args.endpoint.as_deref(),
        current.remote.endpoint.as_deref(),
        "Endpoint",
        "--endpoint",
    )?;
    if !valid_endpoint(&endpoint) {
        return Err(format!("--endpoint {ENDPOINT_ERROR}"));
    }
    let bucket = select_text(
        host,
        terminal,
        args.bucket.as_deref(),
        current.remote.bucket.as_deref(),
        "Bucket",
        "--bucket",
    )?;
    let access_key_id = select_text(
        host,
        terminal,
        args.access_key_id.as_deref(),
        credentials.map(|pair| pair.access_key_id.expose()),
        "Access key ID",
        "--access-key-id",
    )?;
    let region = required_text(
        args.region
            .as_deref()
            .or(current.remote.region.as_deref())
            .unwrap_or(DEFAULT_REGION),
        "--region",
    )?;
    let allow_http = args.allow_http || current.remote.allow_http.unwrap_or_default();
    let secret_access_key = select_secret(host, terminal, credentials, &access_key_id)?;
    Ok((
        device_name,
        S3Config {
            endpoint,
            bucket,
            access_key_id,
            region,
            allow_http,
            secret_access_key,
        },
    ))
}

fn select_text(
    host: &dyn Host,
    terminal: bool,
    argument: Option<&str>,
    current: Option<&str>,
    label: &str,
    flag: &str,
) -> CommandResult<String> {
    if let Some(value) = argument {
        return required_text(value, flag);
    }
    if !terminal {
        let value = current.ok_or_else(|| format!("missing {flag}"))?;
        return required_text(value, flag);
    }

    let prompt = match current {
        Some(value) => format!("{label} [{value}]: "),
        None => format!("{label}: "),
    };
    let line = host
        .prompt_line(&prompt)
        .map_err(|error| format!("could not read {label}: {error}"))?
        .ok_or_else(|| "setup cancelled".to_owned())?;
    let value = line.trim();
    if value.is_empty() {
        return required_text(current.unwrap_or_default(), flag);
    }
    Ok(value.to_owned())
}

fn required_text(value: &str, flag: &str) -> CommandResult<String> {
    nonempty_text(value)
        .map(str::to_owned)
        .map_err(|reason| format!("{flag} {reason}"))
}

fn select_secret(
    host: &dyn Host,
    terminal: bool,
    current: Option<&Credentials>,
    access_key_id: &str,
) -> CommandResult<SecretString> {
    let missing = || "a secret access key is required on standard input".to_owned();
    let line = if terminal {
        host.prompt_secret("Secret access key: ")
    } else {
        host.read_stdin_line()
    }
    .map_err(|_| "could not read the secret access key from standard input".to_owned())?
    .ok_or_else(|| {
        if terminal {
            "setup cancelled".to_owned()
        } else {
            missing()
        }
    })?;

    let secret = without_line_ending(&line);
    if !secret.is_empty() {
        return Ok(SecretString::new(secret.to_owned()));
    }
    if terminal
        && let Some(current) = current
        && current.access_key_id.expose() == access_key_id
        && !current.secret_access_key.expose().is_empty()
    {
        return Ok(SecretString::new(
            current.secret_access_key.expose().to_owned(),
        ));
    }
    Err(missing())
}

fn without_line_ending(line: &str) -> &str {
    line.strip_suffix('\n')
        .map_or(line, |line| line.strip_suffix('\r').unwrap_or(line))
}

async fn check_connection(
    host: &dyn Host,
    remote: &S3Config,
    current: Option<&Credentials>,
) -> CommandResult<()> {
    let store = host
        .open_store(S3Config {
            endpoint: remote.endpoint.clone(),
            bucket: remote.bucket.clone(),
            region: remote.region.clone(),
            allow_http: remote.allow_http,
            access_key_id: remote.access_key_id.clone(),
            secret_access_key: SecretString::new(remote.secret_access_key.expose().to_owned()),
        })
        .map_err(|error| connection_error("open the remote store", &error, remote, current))?;
    store
        .list("vaults/")
        .await
        .map_err(|error| connection_error("list vaults/", &error, remote, current))?;
    Ok(())
}

pub(crate) fn connection_error(
    operation: &str,
    error: &StorageError,
    remote: &S3Config,
    current: Option<&Credentials>,
) -> String {
    let mut reason = error.to_string();
    let mut keys = [
        remote.access_key_id.as_str(),
        remote.secret_access_key.expose(),
        current.map_or("", |pair| pair.access_key_id.expose()),
        current.map_or("", |pair| pair.secret_access_key.expose()),
    ];
    keys.sort_unstable_by_key(|key| std::cmp::Reverse(key.len()));
    for key in keys.into_iter().filter(|key| !key.is_empty()) {
        reason = reason.replace(key, "[redacted]");
    }
    format!("could not {operation}: {reason}")
}

pub(crate) fn credentials_document(remote: &S3Config) -> CommandResult<String> {
    let key = toml_string(&remote.access_key_id)?;
    let secret = toml_string(remote.secret_access_key.expose())?;
    Ok(format!(
        "access_key_id = {key}\nsecret_access_key = {secret}\n"
    ))
}

fn toml_string(value: &str) -> CommandResult<String> {
    let mut quoted = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            '\u{0}'..='\u{1f}' | '\u{7f}' => {
                write!(quoted, "\\u{:04X}", u32::from(ch))
                    .map_err(|_| "could not encode a TOML string".to_owned())?;
            }
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    Ok(quoted)
}

struct Notices {
    daemon_running: bool,
    mismatched: Vec<String>,
}

pub(crate) fn check_registered_vaults(
    state_dir: &Path,
    index: &dyn StateIndex,
    remote: &RemoteIdentity,
) -> Result<Vec<VaultMismatch>, VaultCheckError> {
    let vaults = index
        .list_vaults()
        .map_err(|error| VaultCheckError::Index(error.to_string()))?;
    let mut mismatched = Vec::new();
    for record in vaults {
        crate::paths::state_outside_vault(state_dir, Path::new(&record.local_path))
            .map_err(VaultCheckError::StatePath)?;
        if record.remote != *remote {
            mismatched.push(VaultMismatch {
                vault_id: record.vault_id,
                detail: state::remote_mismatch(&record.remote, remote),
            });
        }
    }
    Ok(mismatched)
}

fn read_notices(state_dir: &Path, remote: &RemoteIdentity) -> CommandResult<Notices> {
    let daemon_running = daemon_running(state_dir)
        .map_err(|error| format!("could not check daemon status: {error}"))?;
    let mut mismatched = Vec::new();
    if let Some(index) = state::open_existing(state_dir)? {
        for mismatch in check_registered_vaults(state_dir, &index, remote)? {
            mismatched.push(format!(
                "warning: vault {}: {}",
                mismatch.vault_id, mismatch.detail
            ));
        }
    }
    Ok(Notices {
        daemon_running,
        mismatched,
    })
}

fn write_notices(
    host: &dyn Host,
    stdout: &mut dyn Write,
    state_dir: &Path,
    notices: &Notices,
) -> std::io::Result<()> {
    for name in [CONFIG_FILE, CREDENTIALS_FILE] {
        writeln!(stdout, "saved {}", state_dir.join(name).display())?;
    }
    if notices.daemon_running {
        writeln!(stdout, "restart the daemon to apply the new settings")?;
    }
    for warning in &notices.mismatched {
        writeln!(stdout, "{warning}")?;
    }
    for (name, setting) in active_env_overrides(|key| host.var_os(key)) {
        writeln!(
            stdout,
            "{name} takes precedence over the file value for {setting}; run meari config to see effective settings"
        )?;
    }
    Ok(())
}
