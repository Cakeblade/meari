use std::ffi::OsString;

use meari_core::index::RemoteIdentity;
use meari_core::names::{NameRules, check_name, is_valid_vault_id};
use meari_storage::s3::{S3Config, SecretString};

use crate::{CommandResult, Host, report};

const ENDPOINT: &str = "MEARI_S3_ENDPOINT";
const BUCKET: &str = "MEARI_S3_BUCKET";
const ACCESS_KEY_ID: &str = "MEARI_S3_ACCESS_KEY_ID";
const SECRET_ACCESS_KEY: &str = "MEARI_S3_SECRET_ACCESS_KEY";
const DEVICE_NAME: &str = "MEARI_DEVICE_NAME";

pub(super) fn validate_vault_id(vault_id: &str) -> CommandResult<()> {
    if !is_valid_vault_id(vault_id) {
        return Err(format!(
            "invalid vault id {vault_id:?}: use 1 to 64 characters from a-z, 0-9, _ and -"
        ));
    }
    Ok(())
}

pub(super) fn registration_remote(
    host: &dyn Host,
    endpoint: Option<String>,
    bucket: Option<String>,
) -> CommandResult<RemoteIdentity> {
    let endpoint = flag_or_var(host, endpoint, "--endpoint", ENDPOINT)?;
    let bucket = flag_or_var(host, bucket, "--bucket", BUCKET)?;
    let mut missing = Vec::new();
    if endpoint.is_none() {
        missing.push("--endpoint or MEARI_S3_ENDPOINT");
    }
    if bucket.is_none() {
        missing.push("--bucket or MEARI_S3_BUCKET");
    }
    let (Some(endpoint), Some(bucket)) = (endpoint, bucket) else {
        return Err(missing_settings(&missing));
    };
    if !endpoint.split_once("://").is_some_and(|(scheme, rest)| {
        (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
            && rest
                .split(['/', '?', '#'])
                .next()
                .is_some_and(|authority| !authority.is_empty())
    }) {
        return Err(format!(
            "--endpoint or {ENDPOINT} must be an http:// or https:// URL with a host"
        ));
    }
    Ok(RemoteIdentity::new(&endpoint, &bucket))
}

/// A given flag wins and must not be blank; otherwise a blank variable counts as unset.
fn flag_or_var(
    host: &dyn Host,
    flag: Option<String>,
    flag_name: &str,
    var: &str,
) -> CommandResult<Option<String>> {
    if let Some(value) = flag {
        let value = value.trim();
        if value.is_empty() {
            return Err(format!("{flag_name} must not be empty"));
        }
        return Ok(Some(value.to_owned()));
    }
    Ok(text_var(host, var)?
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty()))
}

pub(super) fn sync_settings(host: &dyn Host) -> CommandResult<(S3Config, String)> {
    let device_name = text_var(host, DEVICE_NAME)?;
    let config = storage_settings(host, device_name.is_none())?;
    let device_name = device_name.ok_or_else(|| missing_settings(&[DEVICE_NAME]))?;
    check_name(&device_name, NameRules::Windows).map_err(|problem| {
        format!(
            "invalid device name {device_name:?}: {}",
            report::name_problem(problem)
        )
    })?;
    Ok((config, device_name))
}

pub(super) fn inspect_settings(host: &dyn Host) -> CommandResult<S3Config> {
    storage_settings(host, false)
}

fn storage_settings(host: &dyn Host, missing_device: bool) -> CommandResult<S3Config> {
    let endpoint = text_var(host, ENDPOINT)?;
    let bucket = text_var(host, BUCKET)?;
    let access_key_id = text_var(host, ACCESS_KEY_ID)?;
    let secret_access_key = text_var(host, SECRET_ACCESS_KEY)?.map(SecretString::new);
    let mut missing = Vec::new();
    for (name, is_missing) in [
        (ENDPOINT, endpoint.is_none()),
        (BUCKET, bucket.is_none()),
        (ACCESS_KEY_ID, access_key_id.is_none()),
        (SECRET_ACCESS_KEY, secret_access_key.is_none()),
        (DEVICE_NAME, missing_device),
    ] {
        if is_missing {
            missing.push(name);
        }
    }
    let (Some(endpoint), Some(bucket), Some(access_key_id), Some(secret_access_key), false) = (
        endpoint,
        bucket,
        access_key_id,
        secret_access_key,
        missing_device,
    ) else {
        return Err(missing_settings(&missing));
    };

    let region = text_var(host, "MEARI_S3_REGION")?.unwrap_or_else(|| "auto".to_owned());
    let allow_http = text_var(host, "MEARI_S3_ALLOW_HTTP")?.as_deref() == Some("1");
    Ok(S3Config {
        endpoint,
        region,
        bucket,
        access_key_id,
        secret_access_key,
        allow_http,
    })
}

fn missing_settings(names: &[&str]) -> String {
    format!("missing settings: {}", names.join(", "))
}

fn text_var(host: &dyn Host, name: &str) -> CommandResult<Option<String>> {
    nonempty_var(host, name)
        .map(|value| {
            value
                .into_string()
                .map_err(|_| format!("{name} must be valid UTF-8"))
        })
        .transpose()
}

pub(super) fn nonempty_var(host: &dyn Host, name: &str) -> Option<OsString> {
    host.var_os(name).filter(|value| !value.is_empty())
}
