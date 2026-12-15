mod files;
mod resolve;
mod setup;
mod show;
mod values;

#[cfg(any(windows, target_os = "linux"))]
use std::path::Path;

#[cfg(any(windows, target_os = "linux"))]
use crate::CommandResult;

#[cfg(test)]
pub(crate) use files::ConfigFile;
pub(crate) use files::read_config;
pub(crate) use resolve::{
    DaemonSettings, GcSettings, RemoteSettings, Source, nonempty_var, registration_remote,
};
pub(crate) use setup::run as setup;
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
