use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use meari_core::api::DEFAULT_HTTP_PORT;
use meari_core::index::RemoteIdentity;
use meari_core::names::{NameRules, check_name};
use meari_core::policy::SafetyThresholds;
use meari_storage::s3::{S3Config, SecretString};

use crate::args::{Daemon, GcTiming};
use crate::{CommandResult, Host, report};

use super::files::{ConfigFile, Credentials, read_config, read_credentials};
use super::values::{DurationValue, SizeValue, UnitValue, nonempty_text};

pub(crate) const ENDPOINT: &str = "MEARI_S3_ENDPOINT";
pub(crate) const BUCKET: &str = "MEARI_S3_BUCKET";
pub(crate) const REGION: &str = "MEARI_S3_REGION";
pub(crate) const ALLOW_HTTP: &str = "MEARI_S3_ALLOW_HTTP";
pub(crate) const ACCESS_KEY_ID: &str = "MEARI_S3_ACCESS_KEY_ID";
pub(crate) const SECRET_ACCESS_KEY: &str = "MEARI_S3_SECRET_ACCESS_KEY";
pub(crate) const DEVICE_NAME: &str = "MEARI_DEVICE_NAME";
pub(crate) const DEFAULT_REGION: &str = "auto";
pub(crate) const ENDPOINT_ERROR: &str = "must be an http:// or https:// URL with a host";
pub(crate) const OVERRIDABLE_ENV_VARS: [(&str, &str); 7] = [
    (DEVICE_NAME, "device_name"),
    (ENDPOINT, "remote.endpoint"),
    (BUCKET, "remote.bucket"),
    (REGION, "remote.region"),
    (ALLOW_HTTP, "remote.allow_http"),
    (ACCESS_KEY_ID, "credentials"),
    (SECRET_ACCESS_KEY, "credentials"),
];
const MISSING_ENDPOINT: &str = "remote.endpoint (MEARI_S3_ENDPOINT or config.toml)";
const MISSING_BUCKET: &str = "remote.bucket (MEARI_S3_BUCKET or config.toml)";
const MISSING_DEVICE: &str = "device_name (MEARI_DEVICE_NAME or config.toml)";
const MISSING_CREDENTIALS: &str =
    "access keys (MEARI_S3_ACCESS_KEY_ID and MEARI_S3_SECRET_ACCESS_KEY, or credentials)";

#[derive(Clone, Copy)]
pub(crate) enum Source {
    Argument,
    Environment(&'static str),
    File,
    Default,
    NotSet,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Argument => f.write_str("argument"),
            Self::Environment(name) => write!(f, "env {name}"),
            Self::File => f.write_str("file"),
            Self::Default => f.write_str("default"),
            Self::NotSet => f.write_str("not set"),
        }
    }
}

pub(crate) struct Resolved<T> {
    pub(crate) value: T,
    pub(crate) source: Source,
}

impl<T> Resolved<Option<T>> {
    fn select(
        argument: Option<T>,
        environment: Option<(T, &'static str)>,
        file: Option<T>,
    ) -> Self {
        let (value, source) = if let Some(value) = argument {
            (Some(value), Source::Argument)
        } else if let Some((value, name)) = environment {
            (Some(value), Source::Environment(name))
        } else if let Some(value) = file {
            (Some(value), Source::File)
        } else {
            (None, Source::NotSet)
        };
        Self { value, source }
    }

    fn or_default(self, default: impl FnOnce() -> T) -> Resolved<T> {
        match self.value {
            Some(value) => Resolved {
                value,
                source: self.source,
            },
            None => Resolved {
                value: default(),
                source: Source::Default,
            },
        }
    }
}

pub(crate) struct DaemonSettings {
    pub(crate) http_port: Resolved<u16>,
    pub(crate) poll_interval: Resolved<u64>,
    pub(crate) debounce: Resolved<u64>,
    pub(crate) log_file: Resolved<Option<PathBuf>>,
    pub(crate) log_max_size: Resolved<SizeValue>,
    pub(crate) trash_limit_entries: Resolved<u64>,
    pub(crate) trash_limit_size: Resolved<SizeValue>,
    pub(crate) gc_interval: Resolved<DurationValue>,
    pub(crate) gc: GcSettings,
    pub(crate) safety: SafetySettings,
}

impl DaemonSettings {
    pub(crate) fn resolve(
        state_dir: Option<&Path>,
        file: &ConfigFile,
        args: Option<&Daemon>,
    ) -> Self {
        let file_log = file.daemon.log_file.as_ref().map(|path| {
            let path = state_dir.map_or_else(|| path.clone(), |dir| dir.join(path));
            path.components().collect()
        });
        Self {
            http_port: Resolved::select(
                args.and_then(|args| args.http_port),
                None,
                file.daemon.http_port,
            )
            .or_default(|| DEFAULT_HTTP_PORT),
            poll_interval: Resolved::select(
                args.and_then(|args| args.poll_interval),
                None,
                file.daemon.poll_interval,
            )
            .or_default(|| 15),
            debounce: Resolved::select(
                args.and_then(|args| args.debounce),
                None,
                file.daemon.debounce,
            )
            .or_default(|| 2),
            log_file: Resolved::select(args.and_then(|args| args.log_file.clone()), None, file_log),
            log_max_size: Resolved::select(
                args.and_then(|args| args.log_max_size.clone()),
                None,
                file.daemon.log_max_size.clone(),
            )
            .or_default(|| UnitValue::new(10 << 20, "10MiB")),
            trash_limit_entries: Resolved::select(
                args.and_then(|args| args.trash_limit_entries),
                None,
                file.trash.limit_entries,
            )
            .or_default(|| 1_000),
            trash_limit_size: Resolved::select(
                args.and_then(|args| args.trash_limit_size.clone()),
                None,
                file.trash.limit_size.clone(),
            )
            .or_default(|| UnitValue::new(1 << 30, "1GiB")),
            gc_interval: Resolved::select(
                args.and_then(|args| args.gc_interval.clone()),
                None,
                file.gc.interval.clone(),
            )
            .or_default(|| UnitValue::new(Duration::from_hours(24), "24h")),
            gc: GcSettings::resolve(file, args.map(|args| &args.gc_timing)),
            safety: SafetySettings::resolve(file),
        }
    }
}

pub(crate) struct GcSettings {
    pub(crate) retention: Resolved<DurationValue>,
    pub(crate) grace: Resolved<DurationValue>,
}

impl GcSettings {
    pub(crate) fn resolve(file: &ConfigFile, args: Option<&GcTiming>) -> Self {
        Self {
            retention: Resolved::select(
                args.and_then(|args| args.trash_retention.clone()),
                None,
                file.trash.retention.clone(),
            )
            .or_default(|| UnitValue::new(Duration::from_hours(30 * 24), "30d")),
            grace: Resolved::select(
                args.and_then(|args| args.gc_grace.clone()),
                None,
                file.gc.grace.clone(),
            )
            .or_default(|| UnitValue::new(Duration::from_hours(7 * 24), "7d")),
        }
    }
}

pub(crate) struct SafetySettings {
    pub(crate) create_count: Resolved<usize>,
    pub(crate) upload_bytes: Resolved<SizeValue>,
    pub(crate) delete_count: Resolved<usize>,
}

impl SafetySettings {
    pub(crate) fn resolve(file: &ConfigFile) -> Self {
        let defaults = SafetyThresholds::default();
        Self {
            create_count: Resolved::select(None, None, file.safety.create_count)
                .or_default(|| defaults.max_batch_create_count),
            upload_bytes: Resolved::select(None, None, file.safety.upload_bytes.clone())
                .or_default(|| UnitValue::new(defaults.max_batch_upload_bytes, "2GiB")),
            delete_count: Resolved::select(None, None, file.safety.delete_count)
                .or_default(|| defaults.max_batch_delete_count),
        }
    }

    pub(crate) fn to_thresholds(&self) -> SafetyThresholds {
        SafetyThresholds {
            max_batch_create_count: self.create_count.value,
            max_batch_upload_bytes: self.upload_bytes.value.parsed,
            max_batch_delete_count: self.delete_count.value,
        }
    }
}

pub(crate) struct RemoteSettings {
    pub(super) device_name: Resolved<Option<String>>,
    pub(super) endpoint: Resolved<Option<String>>,
    pub(super) bucket: Resolved<Option<String>>,
    pub(super) region: Resolved<String>,
    pub(super) allow_http: Resolved<bool>,
    credentials: CredentialSettings,
}

enum CredentialSettings {
    Configured(Credentials, Source),
    Missing,
    Incomplete(&'static str),
}

impl CredentialSettings {
    fn source(&self) -> CommandResult<Source> {
        match self {
            Self::Configured(_, source) => Ok(*source),
            Self::Missing => Ok(Source::NotSet),
            Self::Incomplete(name) => Err(missing_settings(&[&missing_key_variable(name)])),
        }
    }
}

impl RemoteSettings {
    pub(crate) async fn load(host: &dyn Host, state_dir: Option<&Path>) -> CommandResult<Self> {
        let config = read_config(state_dir).await?.unwrap_or_default();
        Self::resolve(host, state_dir, config).await
    }

    pub(crate) async fn resolve(
        host: &dyn Host,
        state_dir: Option<&Path>,
        config: ConfigFile,
    ) -> CommandResult<Self> {
        Self::resolve_with_var(|name| host.var_os(name), state_dir, config).await
    }

    pub(crate) async fn resolve_with_var(
        var_os: impl Fn(&str) -> Option<OsString>,
        state_dir: Option<&Path>,
        config: ConfigFile,
    ) -> CommandResult<Self> {
        let device_name = resolve_text_with(&var_os, DEVICE_NAME, config.device_name)?;
        let endpoint = resolve_text_with(&var_os, ENDPOINT, config.remote.endpoint)?;
        let bucket = resolve_text_with(&var_os, BUCKET, config.remote.bucket)?;
        let region = resolve_text_with(&var_os, REGION, config.remote.region)?
            .or_default(|| DEFAULT_REGION.to_owned());
        let allow_http = Resolved::select(
            None,
            nonempty_var_with(&var_os, ALLOW_HTTP).map(|value| (value == "1", ALLOW_HTTP)),
            config.remote.allow_http,
        )
        .or_default(|| false);
        let credentials = resolve_credentials_with_var(&var_os, state_dir).await?;
        Ok(Self {
            device_name,
            endpoint,
            bucket,
            region,
            allow_http,
            credentials,
        })
    }

    pub(super) fn credentials_source(&self) -> CommandResult<Source> {
        self.credentials.source()
    }

    pub(crate) fn remote_settings(self) -> CommandResult<S3Config> {
        self.into_storage(false).map(|(store, _)| store)
    }

    pub(crate) fn sync_settings(self) -> CommandResult<(S3Config, String)> {
        let (store, device_name) = self.into_storage(true)?;
        let device_name = device_name.ok_or_else(|| missing_settings(&[MISSING_DEVICE]))?;
        validate_device_name(&device_name)
            .map_err(|reason| format!("invalid device name {device_name:?}: {reason}"))?;
        Ok((store, device_name))
    }

    pub(crate) fn daemon_settings(
        self,
        allow_setup: bool,
    ) -> CommandResult<Option<(S3Config, String)>> {
        if !allow_setup {
            return self.sync_settings().map(Some);
        }
        if let CredentialSettings::Incomplete(missing) = &self.credentials {
            return Err(missing_settings(&[&missing_key_variable(missing)]));
        }
        if let Some(device_name) = self.device_name.value.as_deref() {
            validate_device_name(device_name)
                .map_err(|reason| format!("invalid device name {device_name:?}: {reason}"))?;
        }
        if let Some(endpoint) = self.endpoint.value.as_deref() {
            if !valid_endpoint(endpoint) {
                return Err(format!(
                    "{ENDPOINT} or remote.endpoint in config.toml {ENDPOINT_ERROR}"
                ));
            }
            if !endpoint_allows_http(endpoint, self.allow_http.value) {
                return Err(
                    "could not open remote store: invalid or disallowed S3 endpoint".to_owned(),
                );
            }
        }
        if self.device_name.value.is_some()
            && self.endpoint.value.is_some()
            && self.bucket.value.is_some()
            && matches!(self.credentials, CredentialSettings::Configured(..))
        {
            self.sync_settings().map(Some)
        } else {
            Ok(None)
        }
    }

    fn into_storage(self, require_device: bool) -> CommandResult<(S3Config, Option<String>)> {
        let device_name = self.device_name.value;
        let missing_device = require_device && device_name.is_none();
        let config = match (
            self.endpoint.value,
            self.bucket.value,
            self.credentials,
            missing_device,
        ) {
            (
                Some(endpoint),
                Some(bucket),
                CredentialSettings::Configured(credentials, _),
                false,
            ) => S3Config {
                endpoint,
                bucket,
                region: self.region.value,
                allow_http: self.allow_http.value,
                access_key_id: credentials.access_key_id.expose().to_owned(),
                secret_access_key: credentials.secret_access_key,
            },
            (endpoint, bucket, credentials, missing_device) => {
                return Err(missing_storage(
                    endpoint.is_none(),
                    bucket.is_none(),
                    &credentials,
                    missing_device,
                ));
            }
        };
        Ok((config, device_name))
    }
}

fn missing_storage(
    endpoint: bool,
    bucket: bool,
    credentials: &CredentialSettings,
    device: bool,
) -> String {
    let credentials = match credentials {
        CredentialSettings::Configured(..) => None,
        CredentialSettings::Missing => Some(MISSING_CREDENTIALS.to_owned()),
        CredentialSettings::Incomplete(name) => Some(missing_key_variable(name)),
    };
    let missing: Vec<_> = [
        endpoint.then_some(MISSING_ENDPOINT),
        bucket.then_some(MISSING_BUCKET),
        credentials.as_deref(),
        device.then_some(MISSING_DEVICE),
    ]
    .into_iter()
    .flatten()
    .collect();
    missing_settings(&missing)
}

pub(crate) async fn registration_remote(
    host: &dyn Host,
    state_dir: &Path,
    endpoint: Option<String>,
    bucket: Option<String>,
) -> CommandResult<RemoteIdentity> {
    let config = read_config(Some(state_dir)).await?.unwrap_or_default();
    let endpoint = registration_value(
        host,
        endpoint,
        "--endpoint",
        ENDPOINT,
        config.remote.endpoint,
    )?;
    let bucket = registration_value(host, bucket, "--bucket", BUCKET, config.remote.bucket)?;
    let mut missing = Vec::new();
    if endpoint.value.is_none() {
        missing.push("remote.endpoint (--endpoint, MEARI_S3_ENDPOINT or config.toml)");
    }
    if bucket.value.is_none() {
        missing.push("remote.bucket (--bucket, MEARI_S3_BUCKET or config.toml)");
    }
    let (Some(endpoint), Some(bucket)) = (endpoint.value, bucket.value) else {
        return Err(missing_settings(&missing));
    };
    if !valid_endpoint(&endpoint) {
        return Err(format!(
            "--endpoint, {ENDPOINT} or remote.endpoint in config.toml {ENDPOINT_ERROR}"
        ));
    }
    Ok(RemoteIdentity::new(&endpoint, &bucket))
}

pub(crate) fn valid_endpoint(endpoint: &str) -> bool {
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        && !authority.is_empty()
        && !authority.contains('@')
        && !endpoint.contains('\\')
        && !endpoint
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        && reqwest::Url::parse(endpoint).is_ok_and(|url| url.has_host())
}

pub(crate) fn endpoint_allows_http(endpoint: &str, allow_http: bool) -> bool {
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return false;
    };
    if scheme.eq_ignore_ascii_case("https") {
        return true;
    }
    if !scheme.eq_ignore_ascii_case("http") {
        return false;
    }
    if allow_http {
        return true;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    ["127.0.0.1", "localhost", "[::1]"].iter().any(|host| {
        if authority.eq_ignore_ascii_case(host) {
            return true;
        }
        let Some((name, port)) = authority.rsplit_once(':') else {
            return false;
        };
        name.eq_ignore_ascii_case(host) && port.parse::<u16>().is_ok()
    })
}

pub(crate) fn validate_device_name(device_name: &str) -> CommandResult<()> {
    check_name(device_name, NameRules::Windows).map_err(report::name_problem)
}

pub(crate) fn active_env_overrides(
    var_os: impl Fn(&str) -> Option<OsString>,
) -> Vec<(&'static str, &'static str)> {
    OVERRIDABLE_ENV_VARS
        .into_iter()
        .filter(|(name, _)| nonempty_var_with(&var_os, name).is_some())
        .collect()
}

fn registration_value(
    host: &dyn Host,
    argument: Option<String>,
    flag: &str,
    variable: &'static str,
    file: Option<String>,
) -> CommandResult<Resolved<Option<String>>> {
    if let Some(argument) = argument {
        let argument = nonempty_text(&argument).map_err(|reason| format!("{flag} {reason}"))?;
        return Ok(Resolved::select(Some(argument.to_owned()), None, file));
    }
    let environment = text_var(host, variable)?.and_then(|value| {
        nonempty_text(&value)
            .ok()
            .map(|value| (value.to_owned(), variable))
    });
    Ok(Resolved::select(None, environment, file))
}

fn resolve_text_with(
    var_os: &impl Fn(&str) -> Option<OsString>,
    variable: &'static str,
    file: Option<String>,
) -> CommandResult<Resolved<Option<String>>> {
    let environment = text_var_with(var_os, variable)?.map(|value| (value, variable));
    Ok(Resolved::select(None, environment, file))
}

async fn resolve_credentials_with_var(
    var_os: &impl Fn(&str) -> Option<OsString>,
    state_dir: Option<&Path>,
) -> CommandResult<CredentialSettings> {
    let env_credentials = match (
        nonempty_var_with(var_os, ACCESS_KEY_ID),
        nonempty_var_with(var_os, SECRET_ACCESS_KEY),
    ) {
        (Some(access_key_id), Some(secret_access_key)) => Some(CredentialSettings::Configured(
            Credentials {
                access_key_id: SecretString::new(env_text(access_key_id, ACCESS_KEY_ID)?),
                secret_access_key: SecretString::new(env_text(
                    secret_access_key,
                    SECRET_ACCESS_KEY,
                )?),
            },
            Source::Environment(ACCESS_KEY_ID),
        )),
        (None, Some(_)) => Some(CredentialSettings::Incomplete(ACCESS_KEY_ID)),
        (Some(_), None) => Some(CredentialSettings::Incomplete(SECRET_ACCESS_KEY)),
        (None, None) => None,
    };
    match env_credentials {
        Some(settings) => Ok(settings),
        None => Ok(read_credentials(state_dir)
            .await?
            .map_or(CredentialSettings::Missing, |credentials| {
                CredentialSettings::Configured(credentials, Source::File)
            })),
    }
}

fn missing_key_variable(name: &str) -> String {
    format!(
        "{name} (set both {ACCESS_KEY_ID} and {SECRET_ACCESS_KEY}, or unset both to use credentials)"
    )
}

fn missing_settings(names: &[&str]) -> String {
    format!(
        "missing settings: {}; run meari setup or run 'meari daemon --allow-setup' to configure in the dashboard",
        names.join(", ")
    )
}

fn text_var(host: &dyn Host, name: &str) -> CommandResult<Option<String>> {
    text_var_with(&|key| host.var_os(key), name)
}

fn text_var_with(
    var_os: &impl Fn(&str) -> Option<OsString>,
    name: &str,
) -> CommandResult<Option<String>> {
    nonempty_var_with(var_os, name)
        .map(|value| env_text(value, name))
        .transpose()
}

fn env_text(value: OsString, name: &str) -> CommandResult<String> {
    value
        .into_string()
        .map_err(|_| format!("{name} must be valid UTF-8"))
}

pub(crate) fn nonempty_var(host: &dyn Host, name: &str) -> Option<OsString> {
    nonempty_var_with(&|key| host.var_os(key), name)
}

pub(crate) fn nonempty_var_with(
    var_os: &impl Fn(&str) -> Option<OsString>,
    name: &str,
) -> Option<OsString> {
    var_os(name).filter(|value| !value.is_empty())
}
