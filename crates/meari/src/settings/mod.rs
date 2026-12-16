pub(crate) mod bundle;
mod files;
mod resolve;
mod setup;
mod show;
mod values;

#[cfg(any(windows, target_os = "linux"))]
use std::path::Path;

#[cfg(any(windows, target_os = "linux"))]
use crate::CommandResult;

pub(crate) use files::{
    CONFIG_FILE, ConfigFile, Credentials, read_config, read_config_document, read_credentials,
};
pub(crate) use resolve::{
    DEFAULT_REGION, DaemonSettings, GcSettings, RemoteSettings, SafetySettings, Source,
    active_env_overrides, endpoint_allows_http, nonempty_var, registration_remote, valid_endpoint,
    validate_device_name,
};
pub(crate) use setup::{
    VaultCheckError, check_registered_vaults, connection_error, credentials_document,
    expected_config, render_config, run as setup, write_settings_files,
};
pub(crate) use show::show;
pub(crate) use values::{
    DurationValue, SizeValue, http_port, parse_duration, parse_gc_minute_duration,
    parse_log_max_size, parse_size,
};

#[cfg(any(windows, target_os = "linux"))]
pub(super) async fn has_install_settings(state_dir: &Path) -> CommandResult<bool> {
    let config = read_config(Some(state_dir)).await?.unwrap_or_default();
    let credentials = files::read_credentials(Some(state_dir)).await?;
    Ok(config.device_name.is_some()
        && config.remote.endpoint.is_some()
        && config.remote.bucket.is_some()
        && credentials.is_some())
}
