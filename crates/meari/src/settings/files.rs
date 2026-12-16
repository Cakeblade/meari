use std::fmt;
use std::fs::File;
use std::io::{ErrorKind, Read as _};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

use meari_storage::s3::SecretString;
use serde::de::{self, DeserializeOwned, MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer};

use crate::CommandResult;

use super::values::{
    DURATION_ERROR, DURATION_OVERFLOW, DurationValue, GC_DURATION_ERROR, HTTP_PORT_ERROR,
    LOG_MAX_SIZE_ERROR, NONEMPTY_TEXT_ERROR, SIZE_ERROR, SIZE_OVERFLOW, SizeValue, http_port,
    nonempty_text, parse_duration, parse_gc_minute_duration, parse_log_max_size, parse_size,
};

pub(crate) const CONFIG_FILE: &str = "config.toml";
pub(crate) const CREDENTIALS_FILE: &str = "credentials";

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfigFile {
    #[serde(default, deserialize_with = "nonempty_string")]
    pub(crate) device_name: Option<String>,
    #[serde(default, deserialize_with = "table")]
    pub(crate) remote: RemoteFile,
    #[serde(default, deserialize_with = "table")]
    pub(super) daemon: DaemonFile,
    #[serde(default, deserialize_with = "table")]
    pub(super) trash: TrashFile,
    #[serde(default, deserialize_with = "table")]
    pub(super) gc: GcFile,
    #[serde(default, deserialize_with = "table")]
    pub(super) safety: SafetyFile,
}

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemoteFile {
    #[serde(default, deserialize_with = "nonempty_string")]
    pub(crate) endpoint: Option<String>,
    #[serde(default, deserialize_with = "nonempty_string")]
    pub(crate) bucket: Option<String>,
    #[serde(default, deserialize_with = "nonempty_string")]
    pub(crate) region: Option<String>,
    pub(crate) allow_http: Option<bool>,
}

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct DaemonFile {
    #[serde(default, deserialize_with = "port")]
    pub(super) http_port: Option<u16>,
    #[serde(default, deserialize_with = "positive_integer")]
    pub(super) poll_interval: Option<u64>,
    #[serde(default, deserialize_with = "positive_integer")]
    pub(super) debounce: Option<u64>,
    #[serde(default, deserialize_with = "log_path")]
    pub(super) log_file: Option<PathBuf>,
    #[serde(default, deserialize_with = "log_max_size")]
    pub(super) log_max_size: Option<SizeValue>,
}

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct TrashFile {
    #[serde(default, deserialize_with = "duration")]
    pub(super) retention: Option<DurationValue>,
    #[serde(default, deserialize_with = "positive_integer")]
    pub(super) limit_entries: Option<u64>,
    #[serde(default, deserialize_with = "size")]
    pub(super) limit_size: Option<SizeValue>,
}

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct GcFile {
    #[serde(default, deserialize_with = "minute_duration")]
    pub(super) interval: Option<DurationValue>,
    #[serde(default, deserialize_with = "minute_duration")]
    pub(super) grace: Option<DurationValue>,
}

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct SafetyFile {
    #[serde(
        default,
        rename = "max_batch_create_count",
        deserialize_with = "positive_usize"
    )]
    pub(super) create_count: Option<usize>,
    #[serde(default, rename = "max_batch_upload_bytes", deserialize_with = "size")]
    pub(super) upload_bytes: Option<SizeValue>,
    #[serde(
        default,
        rename = "max_batch_delete_count",
        deserialize_with = "positive_usize"
    )]
    pub(super) delete_count: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Credentials {
    #[serde(deserialize_with = "secret")]
    pub(crate) access_key_id: SecretString,
    #[serde(deserialize_with = "secret")]
    pub(crate) secret_access_key: SecretString,
}

pub(crate) async fn read_config(state_dir: Option<&Path>) -> CommandResult<Option<ConfigFile>> {
    Ok(read_config_document(state_dir)
        .await?
        .map(|(config, _)| config))
}

pub(crate) async fn read_config_document(
    state_dir: Option<&Path>,
) -> CommandResult<Option<(ConfigFile, String)>> {
    read_file(state_dir, CONFIG_FILE).await
}

pub(crate) async fn read_credentials(
    state_dir: Option<&Path>,
) -> CommandResult<Option<Credentials>> {
    Ok(read_file(state_dir, CREDENTIALS_FILE)
        .await?
        .map(|(credentials, _)| credentials))
}

async fn read_file<T: DeserializeOwned + Send + 'static>(
    state_dir: Option<&Path>,
    name: &'static str,
) -> CommandResult<Option<(T, String)>> {
    let Some(path) = state_dir.map(|dir| dir.join(name)) else {
        return Ok(None);
    };
    tokio::task::spawn_blocking(move || {
        let error_at_path = |reason| format!("{}: {reason}", path.display());
        let opened = File::open(&path);
        #[cfg(unix)]
        if name == CREDENTIALS_FILE {
            crate::paths::check_private_file_permissions(&path, &opened)
                .map_err(|error| error_at_path(error.to_string()))?;
        }
        let mut file = match opened {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error_at_path(error.to_string())),
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|error| error_at_path(error.to_string()))?;
        if bytes.starts_with(b"\xef\xbb\xbf") {
            return Err(error_at_path(
                "save it without a byte order mark".to_owned(),
            ));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| error_at_path("file must be valid UTF-8".to_owned()))?;
        let parsed = parse_toml(&path, &text)?;
        Ok(Some((parsed, text)))
    })
    .await
    .map_err(|error| format!("could not read {name}: {error}"))?
}

pub(super) fn parse_toml<T: DeserializeOwned>(path: &Path, text: &str) -> CommandResult<T> {
    toml::from_str(text).map_err(|error| toml_error(path, text, &error))
}

pub(super) fn toml_error(path: &Path, text: &str, error: &toml::de::Error) -> String {
    let start = error.span().map_or(0, |span| span.start);
    let line = text
        .as_bytes()
        .get(..start)
        .unwrap_or_default()
        .split(|&byte| byte == b'\n')
        .count();
    // Serde's type and unknown-field errors can quote user input, including secrets.
    let reason = match error.message() {
        HTTP_PORT_ERROR
        | LOG_MAX_SIZE_ERROR
        | GC_DURATION_ERROR
        | DURATION_ERROR
        | DURATION_OVERFLOW
        | SIZE_ERROR
        | SIZE_OVERFLOW
        | NONEMPTY_TEXT_ERROR
        | POSITIVE_INTEGER_ERROR
        | "missing field `access_key_id`"
        | "missing field `secret_access_key`" => error.message(),
        message
            if message.starts_with("unknown field ")
                || message.starts_with("unexpected keys in table:") =>
        {
            "unknown setting"
        }
        message if message.starts_with("invalid type: ") => "invalid setting type",
        message if message.starts_with("duplicate key") => "duplicate setting",
        _ => "invalid TOML or setting value",
    };
    format!("{}:{line}: {reason}", path.display())
}

fn table<'de, D: Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<T, D::Error> {
    struct Table<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for Table<T> {
        type Value = T;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a settings table")
        }

        fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(Table(PhantomData))
}

fn nonempty_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let value = String::deserialize(deserializer)?;
    nonempty_text(&value).map_err(de::Error::custom)?;
    Ok(Some(value))
}

fn log_path<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<PathBuf>, D::Error> {
    nonempty_string(deserializer).map(|value| value.map(PathBuf::from))
}

fn secret<'de, D: Deserializer<'de>>(deserializer: D) -> Result<SecretString, D::Error> {
    String::deserialize(deserializer).map(SecretString::new)
}

fn port<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u16>, D::Error> {
    let value = u16::deserialize(deserializer)?;
    http_port(&value.to_string())
        .map(Some)
        .map_err(de::Error::custom)
}

const POSITIVE_INTEGER_ERROR: &str = "use an integer of at least 1";

fn positive_integer<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    let value = u64::deserialize(deserializer)?;
    if value == 0 {
        return Err(de::Error::custom(POSITIVE_INTEGER_ERROR));
    }
    Ok(Some(value))
}

fn positive_usize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<usize>, D::Error> {
    let value = usize::deserialize(deserializer)?;
    if value == 0 {
        return Err(de::Error::custom(POSITIVE_INTEGER_ERROR));
    }
    Ok(Some(value))
}

fn log_max_size<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<SizeValue>, D::Error> {
    parse_log_max_size(&String::deserialize(deserializer)?)
        .map(Some)
        .map_err(de::Error::custom)
}

fn size<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<SizeValue>, D::Error> {
    parse_size(&String::deserialize(deserializer)?)
        .map(Some)
        .map_err(de::Error::custom)
}

fn duration<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<DurationValue>, D::Error> {
    parse_duration(&String::deserialize(deserializer)?)
        .map(Some)
        .map_err(de::Error::custom)
}

fn minute_duration<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<DurationValue>, D::Error> {
    parse_gc_minute_duration(&String::deserialize(deserializer)?)
        .map(Some)
        .map_err(de::Error::custom)
}
