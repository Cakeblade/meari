//! Web `/settings` page, connection verification, and one-time daemon activation.

use std::sync::Arc;
use std::time::Duration;

use askama::Template;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use meari_core::api::ApiErrorCode;
use meari_core::index::RemoteIdentity;
use meari_core::model::parse_manifest_object_key;
use meari_storage::s3::{S3Config, SecretString};
use serde::Deserialize;
use zeroize::Zeroizing;

use crate::settings::bundle::{
    BundlePayload, decrypt_bundle, encrypt_bundle, generate_passphrase, parse_bundle_input,
};
use crate::settings::{
    self, CONFIG_FILE, ConfigFile, Credentials, DEFAULT_REGION, RemoteSettings, VaultCheckError,
};

use super::WebState;
use super::chrome::{PageChrome, load_chrome, setup_chrome};
use super::errors::{self, ApiFailure, render_fragment};
use super::extract::ScreenForm;
use super::pages::render_page;

const CONNECTION_TEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsPage {
    chrome: PageChrome,
    setup_mode: bool,
    device_name: String,
    endpoint: String,
    bucket: String,
    region: String,
    access_key_id: String,
    has_saved_secret: bool,
    env_overrides: Vec<EnvOverride>,
}

struct EnvOverride {
    name: &'static str,
    setting: &'static str,
}

#[derive(Template)]
#[template(path = "settings_feedback.html")]
struct SettingsFeedbackFragment {
    message: String,
    warnings: Vec<String>,
}

#[derive(Template)]
#[template(path = "settings_export_result.html")]
struct SettingsExportResultFragment {
    passphrase: Zeroizing<String>,
    bundle: String,
    warnings: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct SettingsForm {
    #[serde(default)]
    device_name: String,
    #[serde(default)]
    endpoint: String,
    #[serde(default)]
    bucket: String,
    #[serde(default)]
    region: String,
    #[serde(default)]
    access_key_id: String,
    #[serde(default)]
    secret_access_key: String,
}

#[derive(Deserialize)]
pub(super) struct ImportForm {
    #[serde(default)]
    device_name: String,
    #[serde(default)]
    bundle: String,
    #[serde(default)]
    passphrase: String,
}

struct ValidatedSettings {
    device_name: String,
    remote: S3Config,
    current_config: ConfigFile,
    original_config: Option<String>,
    current_credentials: Option<Credentials>,
}

pub(super) async fn page(State(state): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    let page = build_settings_page(state).await;
    render_page(page, &headers)
}

async fn build_settings_page(state: Arc<WebState>) -> Result<SettingsPage, ApiFailure> {
    let state_dir = state.context.state_dir.clone();
    let config_doc = settings::read_config_document(Some(&state_dir))
        .await
        .map_err(|error| ApiFailure::new(ApiErrorCode::Internal, error))?;
    let credentials = settings::read_credentials(Some(&state_dir))
        .await
        .map_err(|error| ApiFailure::new(ApiErrorCode::Internal, error))?;

    let config = config_doc.map_or_else(ConfigFile::default, |(file, _)| file);
    let setup_mode = state.daemon()?.is_none();
    let chrome = if setup_mode {
        setup_chrome(&state)
    } else {
        load_chrome(&state, "settings", None).await?
    };

    let env_overrides = settings::active_env_overrides(|name| state.context.settings.var_os(name))
        .into_iter()
        .map(|(name, setting)| EnvOverride { name, setting })
        .collect();

    Ok(SettingsPage {
        chrome,
        setup_mode,
        device_name: config.device_name.unwrap_or_default(),
        endpoint: config.remote.endpoint.unwrap_or_default(),
        bucket: config.remote.bucket.unwrap_or_default(),
        region: config
            .remote
            .region
            .unwrap_or_else(|| DEFAULT_REGION.to_owned()),
        access_key_id: credentials
            .as_ref()
            .map_or_else(String::new, |pair| pair.access_key_id.expose().to_owned()),
        has_saved_secret: credentials
            .as_ref()
            .is_some_and(|pair| !pair.secret_access_key.expose().is_empty()),
        env_overrides,
    })
}

pub(super) async fn test(
    State(state): State<Arc<WebState>>,
    ScreenForm(form): ScreenForm<SettingsForm>,
) -> Response {
    let fragment = run_test(state, form).await;
    render_fragment(StatusCode::OK, fragment)
}

async fn run_test(
    state: Arc<WebState>,
    form: SettingsForm,
) -> Result<SettingsFeedbackFragment, ApiFailure> {
    let _permit = acquire_settings(&state).await?;
    let validated = validate_and_load(&state, form).await?;
    let _has_remote_vaults = check_connection(
        &state,
        &validated.remote,
        validated.current_credentials.as_ref(),
    )
    .await?;
    Ok(SettingsFeedbackFragment {
        message: "연결 확인 완료 — 버킷에 정상적으로 접근할 수 있습니다.".to_owned(),
        warnings: Vec::new(),
    })
}

pub(super) async fn save(
    State(state): State<Arc<WebState>>,
    ScreenForm(form): ScreenForm<SettingsForm>,
) -> Response {
    render_save_response(run_save(state, form).await)
}

pub(super) async fn export(State(state): State<Arc<WebState>>) -> Response {
    let fragment = run_export(state).await;
    render_fragment(StatusCode::OK, fragment)
}

pub(super) async fn import(
    State(state): State<Arc<WebState>>,
    ScreenForm(form): ScreenForm<ImportForm>,
) -> Response {
    render_save_response(run_import(state, form).await)
}

fn render_save_response(
    result: Result<(Option<&'static str>, SettingsFeedbackFragment), ApiFailure>,
) -> Response {
    match result {
        Ok((Some(redirect), fragment)) => match errors::render(&fragment) {
            Ok(html) => (StatusCode::OK, [("hx-redirect", redirect)], html).into_response(),
            Err(error) => error.into_fragment(),
        },
        Ok((None, fragment)) => match errors::render(&fragment) {
            Ok(html) => (StatusCode::OK, html).into_response(),
            Err(error) => error.into_fragment(),
        },
        Err(error) => error.into_fragment(),
    }
}

async fn run_save(
    state: Arc<WebState>,
    form: SettingsForm,
) -> Result<(Option<&'static str>, SettingsFeedbackFragment), ApiFailure> {
    let _permit = acquire_settings(&state).await?;
    let validated = validate_and_load(&state, form).await?;
    let has_remote_vaults = check_connection(
        &state,
        &validated.remote,
        validated.current_credentials.as_ref(),
    )
    .await?;

    persist_and_activate(
        &state,
        validated.device_name,
        validated.remote,
        validated.current_config,
        validated.original_config,
        has_remote_vaults,
    )
    .await
}

async fn run_export(state: Arc<WebState>) -> Result<SettingsExportResultFragment, ApiFailure> {
    let _permit = acquire_settings(&state).await?;
    let state_dir = state.context.state_dir.clone();
    let config = settings::read_config(Some(&state_dir))
        .await
        .map_err(|error| ApiFailure::new(ApiErrorCode::BadRequest, error))?
        .unwrap_or_default();
    let credentials = settings::read_credentials(Some(&state_dir))
        .await
        .map_err(|error| ApiFailure::new(ApiErrorCode::BadRequest, error))?;

    let missing_file_error = || {
        ApiFailure::new(
            ApiErrorCode::BadRequest,
            "저장된 원격 설정 파일이 없어 연결 코드를 만들 수 없습니다. 먼저 연결 설정을 저장하세요.",
        )
    };
    let endpoint = config
        .remote
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(missing_file_error)?
        .to_owned();
    let bucket = config
        .remote
        .bucket
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(missing_file_error)?
        .to_owned();
    let region = config
        .remote
        .region
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_REGION)
        .to_owned();
    let credentials = credentials.ok_or_else(missing_file_error)?;
    let access_key_id = credentials.access_key_id.expose().trim().to_owned();
    let secret_access_key = credentials.secret_access_key.expose().to_owned();
    if access_key_id.is_empty() || secret_access_key.is_empty() {
        return Err(missing_file_error());
    }

    let payload = BundlePayload {
        endpoint,
        bucket,
        region,
        access_key_id,
        secret_access_key,
    };
    let (bundle, passphrase) = tokio::task::spawn_blocking(move || {
        let passphrase = generate_passphrase()?;
        let bundle = encrypt_bundle(&payload, &passphrase)?;
        Ok::<_, settings::bundle::BundleError>((bundle, passphrase))
    })
    .await
    .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The pairing export task failed."))?
    .map_err(|_| {
        ApiFailure::new(
            ApiErrorCode::Internal,
            "연결 코드를 암호화하는 중 오류가 발생했습니다.",
        )
    })?;

    let warnings = settings::active_env_overrides(|name| state.context.settings.var_os(name))
        .into_iter()
        .filter(|(name, _)| name.starts_with("MEARI_S3_"))
        .map(|(name, setting)| {
            format!(
                "환경변수 {name}가 {setting}의 파일 설정을 덮어쓰고 있습니다. 연결 코드에는 파일에 저장된 설정만 포함됩니다."
            )
        })
        .collect();

    Ok(SettingsExportResultFragment {
        passphrase,
        bundle,
        warnings,
    })
}

async fn run_import(
    state: Arc<WebState>,
    form: ImportForm,
) -> Result<(Option<&'static str>, SettingsFeedbackFragment), ApiFailure> {
    let _permit = acquire_settings(&state).await?;
    let device_name = validate_device_name_input(&form.device_name)?;
    let parsed =
        parse_bundle_input(&form.bundle, &form.passphrase).map_err(|_| invalid_pairing_error())?;

    let payload = tokio::task::spawn_blocking(move || decrypt_bundle(parsed))
        .await
        .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The pairing import task failed."))?
        .map_err(|_| invalid_pairing_error())?;

    let state_dir = state.context.state_dir.clone();
    let config_doc = settings::read_config_document(Some(&state_dir))
        .await
        .map_err(|error| ApiFailure::new(ApiErrorCode::BadRequest, error))?;
    let current_credentials = settings::read_credentials(Some(&state_dir))
        .await
        .map_err(|error| ApiFailure::new(ApiErrorCode::BadRequest, error))?;

    let (current_config, original_config) = config_doc.map_or_else(
        || (ConfigFile::default(), None),
        |(file, text)| (file, Some(text)),
    );
    let allow_http = current_config.remote.allow_http.unwrap_or(false);
    let raw_secret = payload.secret_access_key.trim_matches(['\r', '\n']);
    if raw_secret.is_empty() {
        return Err(ApiFailure::new(
            ApiErrorCode::BadRequest,
            "연결 코드에 Secret Access Key가 포함되어 있지 않습니다.",
        ));
    }
    let remote = validate_remote_fields(
        state.context.port,
        &payload.endpoint,
        &payload.bucket,
        &payload.region,
        &payload.access_key_id,
        SecretString::new(raw_secret.to_owned()),
        allow_http,
    )?;
    drop(payload);

    let has_remote_vaults = check_connection(&state, &remote, current_credentials.as_ref()).await?;

    persist_and_activate(
        &state,
        device_name,
        remote,
        current_config,
        original_config,
        has_remote_vaults,
    )
    .await
}

fn invalid_pairing_error() -> ApiFailure {
    ApiFailure::new(
        ApiErrorCode::BadRequest,
        "연결 코드 또는 확인 키가 올바르지 않습니다. 코드와 확인 키를 다시 확인하세요.",
    )
}

async fn persist_and_activate(
    state: &Arc<WebState>,
    device_name: String,
    remote: S3Config,
    current_config: ConfigFile,
    original_config: Option<String>,
    has_remote_vaults: bool,
) -> Result<(Option<&'static str>, SettingsFeedbackFragment), ApiFailure> {
    let credentials_text = settings::credentials_document(&remote)
        .map_err(|error| ApiFailure::new(ApiErrorCode::BadRequest, error))?;
    let state_dir = state.context.state_dir.clone();
    let config_path = state_dir.join(CONFIG_FILE);
    let identity = RemoteIdentity::new(&remote.endpoint, &remote.bucket);
    let expected = settings::expected_config(current_config, device_name, &remote);

    let save_state = Arc::clone(state);
    let save_dir = state_dir.clone();
    let mismatches = tokio::task::spawn_blocking(move || {
        let config_text =
            settings::render_config(&config_path, original_config.as_deref(), &expected)
                .map_err(|error| ApiFailure::new(ApiErrorCode::BadRequest, error))?;
        let mismatches = settings::check_registered_vaults(
            &save_dir,
            save_state.context.index.as_ref(),
            &identity,
        )
        .map_err(|error| match error {
            VaultCheckError::StatePath(message) => {
                ApiFailure::new(ApiErrorCode::BadRequest, message)
            }
            VaultCheckError::Index(message) => ApiFailure::new(ApiErrorCode::Internal, message),
        })?;
        if save_state.context.shutdown.is_cancelled() {
            return Err(ApiFailure::new(
                ApiErrorCode::Unavailable,
                "데몬이 종료 중이라 설정 저장을 취소했습니다.",
            ));
        }
        settings::write_settings_files(&save_dir, &credentials_text, &config_text)
            .map_err(|error| ApiFailure::new(ApiErrorCode::Internal, error))?;
        Ok::<_, ApiFailure>(mismatches)
    })
    .await
    .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The settings save task failed."))??;

    let pending_activation = state
        .context
        .activator
        .lock()
        .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The activator lock is poisoned."))?
        .is_some();

    if pending_activation {
        let redirect_to = activate_daemon(state, &remote, has_remote_vaults).await?;
        return Ok((
            Some(redirect_to),
            SettingsFeedbackFragment {
                message: "설정을 저장하고 동기화 데몬을 시작했습니다.".to_owned(),
                warnings: Vec::new(),
            },
        ));
    }

    let mut warnings: Vec<String> =
        settings::active_env_overrides(|name| state.context.settings.var_os(name))
            .into_iter()
            .map(|(name, setting)| {
                format!("환경변수 {name}가 {setting}의 파일 설정보다 우선 적용됩니다.")
            })
            .collect();
    for mismatch in mismatches {
        warnings.push(format!(
            "볼트 '{}'의 등록된 원격 설정({})이 새 설정과 다릅니다.",
            mismatch.vault_id, mismatch.detail
        ));
    }
    Ok((
        None,
        SettingsFeedbackFragment {
            message: "설정을 저장했습니다. 변경된 원격·기기 설정을 적용하려면 데몬을 재시작하세요."
                .to_owned(),
            warnings,
        },
    ))
}

async fn activate_daemon(
    state: &Arc<WebState>,
    tested_remote: &S3Config,
    has_remote_vaults: bool,
) -> Result<&'static str, ApiFailure> {
    let state_dir = state.context.state_dir.clone();
    let saved_config = settings::read_config(Some(&state_dir))
        .await
        .map_err(|error| ApiFailure::new(ApiErrorCode::Internal, error))?
        .unwrap_or_default();
    let effective = RemoteSettings::resolve_with_var(
        |name| state.context.settings.var_os(name),
        Some(&state_dir),
        saved_config,
    )
    .await
    .map_err(|error| ApiFailure::new(ApiErrorCode::BadRequest, error))?;
    let (effective_s3, effective_device_name) = effective
        .sync_settings()
        .map_err(|error| ApiFailure::new(ApiErrorCode::BadRequest, error))?;
    let redirect_to = if same_s3_config(&effective_s3, tested_remote) && has_remote_vaults {
        "/remote-vaults"
    } else {
        "/vaults"
    };
    let effective_remote = RemoteIdentity::new(&effective_s3.endpoint, &effective_s3.bucket);
    let store = state
        .context
        .settings
        .open_store(effective_s3)
        .map_err(|error| {
            ApiFailure::new(
                ApiErrorCode::BadRequest,
                format!("could not open remote store: {error}"),
            )
        })?;

    let db_dir = state_dir.clone();
    let daemon_index =
        tokio::task::spawn_blocking(move || crate::daemon::open_state_database(&db_dir))
            .await
            .map_err(|_| {
                ApiFailure::new(
                    ApiErrorCode::Internal,
                    "The daemon state initialization task failed.",
                )
            })?
            .map_err(|error| ApiFailure::new(ApiErrorCode::Internal, error))?;

    let activator = state
        .context
        .activator
        .lock()
        .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The activator lock is poisoned."))?
        .take();
    let Some(activator) = activator else {
        return Ok(redirect_to);
    };

    let daemon = crate::daemon::build_daemon_context(
        state_dir,
        Arc::new(daemon_index),
        store,
        effective_remote,
        effective_device_name,
        activator.config,
        activator.safety_limits,
    );
    {
        let mut slot = state.context.daemon.lock().map_err(|_| {
            ApiFailure::new(
                ApiErrorCode::Internal,
                "The daemon runtime state lock is poisoned.",
            )
        })?;
        *slot = Some(Arc::clone(&daemon));
    }
    if activator.sender.send(daemon).is_err() {
        tracing::debug!("daemon activator receiver closed before activation completed");
    }
    Ok(redirect_to)
}

fn same_s3_config(left: &S3Config, right: &S3Config) -> bool {
    RemoteIdentity::new(&left.endpoint, &left.bucket)
        == RemoteIdentity::new(&right.endpoint, &right.bucket)
        && left.region == right.region
        && left.allow_http == right.allow_http
        && left.access_key_id == right.access_key_id
        && left.secret_access_key.expose() == right.secret_access_key.expose()
}

async fn validate_and_load(
    state: &WebState,
    form: SettingsForm,
) -> Result<ValidatedSettings, ApiFailure> {
    let state_dir = state.context.state_dir.clone();
    let config_doc = settings::read_config_document(Some(&state_dir))
        .await
        .map_err(|error| ApiFailure::new(ApiErrorCode::BadRequest, error))?;
    let current_credentials = settings::read_credentials(Some(&state_dir))
        .await
        .map_err(|error| ApiFailure::new(ApiErrorCode::BadRequest, error))?;

    let (current_config, original_config) = config_doc.map_or_else(
        || (ConfigFile::default(), None),
        |(file, text)| (file, Some(text)),
    );
    let (device_name, remote) = validate_fields(
        state.context.port,
        &form,
        &current_config,
        current_credentials.as_ref(),
    )?;

    Ok(ValidatedSettings {
        device_name,
        remote,
        current_config,
        original_config,
        current_credentials,
    })
}

fn validate_fields(
    port: u16,
    form: &SettingsForm,
    current_config: &ConfigFile,
    current_credentials: Option<&Credentials>,
) -> Result<(String, S3Config), ApiFailure> {
    let device_name = validate_device_name_input(&form.device_name)?;
    let allow_http = current_config.remote.allow_http.unwrap_or(false);
    let endpoint = form.endpoint.trim();
    let access_key_id = form.access_key_id.trim();

    let raw_secret = form.secret_access_key.trim_matches(['\r', '\n']);
    let secret_access_key = if !raw_secret.is_empty() {
        SecretString::new(raw_secret.to_owned())
    } else if let (Some(creds), Some(saved_endpoint)) = (
        current_credentials,
        current_config.remote.endpoint.as_deref(),
    ) && !creds.secret_access_key.expose().is_empty()
        && creds.access_key_id.expose() == access_key_id
        && saved_endpoint.trim() == endpoint
    {
        SecretString::new(creds.secret_access_key.expose().to_owned())
    } else {
        return Err(ApiFailure::new(
            ApiErrorCode::BadRequest,
            "엔드포인트나 Access Key ID가 변경되었거나 저장된 Secret Access Key가 없습니다. 새 Secret Access Key를 입력하세요.",
        ));
    };

    let remote = validate_remote_fields(
        port,
        endpoint,
        &form.bucket,
        &form.region,
        access_key_id,
        secret_access_key,
        allow_http,
    )?;
    Ok((device_name, remote))
}

fn validate_device_name_input(raw: &str) -> Result<String, ApiFailure> {
    let device_name = raw.trim().to_owned();
    if device_name.is_empty() {
        return Err(ApiFailure::new(
            ApiErrorCode::BadRequest,
            "기기 이름을 입력하세요.",
        ));
    }
    settings::validate_device_name(&device_name).map_err(|reason| {
        ApiFailure::new(
            ApiErrorCode::BadRequest,
            format!("기기 이름이 올바르지 않습니다: {reason}"),
        )
    })?;
    Ok(device_name)
}

fn validate_remote_fields(
    port: u16,
    raw_endpoint: &str,
    raw_bucket: &str,
    raw_region: &str,
    raw_access_key_id: &str,
    secret_access_key: SecretString,
    allow_http: bool,
) -> Result<S3Config, ApiFailure> {
    let endpoint = raw_endpoint.trim().to_owned();
    if endpoint.is_empty() || !settings::valid_endpoint(&endpoint) {
        return Err(ApiFailure::new(
            ApiErrorCode::BadRequest,
            "엔드포인트는 호스트가 포함된 http:// 또는 https:// URL이어야 합니다.",
        ));
    }
    if is_self_loopback(&endpoint, port) {
        return Err(ApiFailure::new(
            ApiErrorCode::BadRequest,
            "데몬 자신의 로컬 웹 주소를 원격 엔드포인트로 지정할 수 없습니다.",
        ));
    }
    if has_r2_bucket_path(&endpoint) {
        return Err(ApiFailure::new(
            ApiErrorCode::BadRequest,
            "Cloudflare R2 엔드포인트 끝에는 버킷 이름을 붙이지 말고 https://<계정ID>.r2.cloudflarestorage.com 형식만 입력하세요.",
        ));
    }

    let bucket = raw_bucket.trim().to_owned();
    if bucket.is_empty() {
        return Err(ApiFailure::new(
            ApiErrorCode::BadRequest,
            "버킷 이름을 입력하세요.",
        ));
    }
    let region_trimmed = raw_region.trim();
    let region = if region_trimmed.is_empty() {
        DEFAULT_REGION.to_owned()
    } else {
        region_trimmed.to_owned()
    };

    let access_key_id = raw_access_key_id.trim().to_owned();
    if access_key_id.is_empty() {
        return Err(ApiFailure::new(
            ApiErrorCode::BadRequest,
            "Access Key ID를 입력하세요.",
        ));
    }

    if !settings::endpoint_allows_http(&endpoint, allow_http) {
        return Err(ApiFailure::new(
            ApiErrorCode::BadRequest,
            "평문 http:// 엔드포인트는 루프백 주소이거나 설정 파일에서 허용된 경우에만 사용할 수 있습니다.",
        ));
    }

    Ok(S3Config {
        endpoint,
        bucket,
        region,
        allow_http,
        access_key_id,
        secret_access_key,
    })
}

async fn check_connection(
    state: &WebState,
    remote: &S3Config,
    current_credentials: Option<&Credentials>,
) -> Result<bool, ApiFailure> {
    let config = S3Config {
        endpoint: remote.endpoint.clone(),
        bucket: remote.bucket.clone(),
        region: remote.region.clone(),
        allow_http: remote.allow_http,
        access_key_id: remote.access_key_id.clone(),
        secret_access_key: SecretString::new(remote.secret_access_key.expose().to_owned()),
    };
    let store = state.context.settings.open_store(config).map_err(|error| {
        ApiFailure::new(
            ApiErrorCode::BadRequest,
            settings::connection_error(
                "open the remote store",
                &error,
                remote,
                current_credentials,
            ),
        )
    })?;

    tokio::select! {
        biased;
        () = state.context.shutdown.cancelled() => {
            Err(ApiFailure::new(
                ApiErrorCode::Unavailable,
                "데몬이 종료 중이라 연결 확인을 취소했습니다.",
            ))
        }
        result = tokio::time::timeout(CONNECTION_TEST_TIMEOUT, store.list("vaults/")) => {
            match result {
                Ok(Ok(objects)) => Ok(objects
                    .iter()
                    .any(|obj| parse_manifest_object_key(&obj.key).is_some())),
                Ok(Err(error)) => Err(ApiFailure::new(
                    ApiErrorCode::BadRequest,
                    settings::connection_error("list vaults/", &error, remote, current_credentials),
                )),
                Err(_) => Err(ApiFailure::new(
                    ApiErrorCode::BadRequest,
                    "원격 저장소 연결 확인 시간이 초과되었습니다 (15초).",
                )),
            }
        }
    }
}

async fn acquire_settings(
    state: &WebState,
) -> Result<tokio::sync::OwnedSemaphorePermit, ApiFailure> {
    tokio::select! {
        biased;
        () = state.context.shutdown.cancelled() => Err(ApiFailure::new(
            ApiErrorCode::Unavailable,
            "데몬이 종료 중입니다.",
        )),
        permit = Arc::clone(&state.settings_semaphore).acquire_owned() => permit.map_err(|_| {
            ApiFailure::new(
                ApiErrorCode::Internal,
                "The settings operation could not be started.",
            )
        }),
    }
}

fn is_self_loopback(endpoint: &str, port: u16) -> bool {
    let Some((_, rest)) = endpoint.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
    ]
    .iter()
    .any(|self_addr| authority.eq_ignore_ascii_case(self_addr))
}

fn has_r2_bucket_path(endpoint: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(endpoint) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    if !url.scheme().eq_ignore_ascii_case("https")
        || !host
            .to_ascii_lowercase()
            .ends_with(".r2.cloudflarestorage.com")
    {
        return false;
    }
    !url.path().trim_matches('/').is_empty()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use meari_core::api::{
        ApiError, ApiErrorCode, DaemonState, DaemonStatusResponse, SessionCodeResponse,
        TOKEN_HEADER,
    };
    use meari_core::builtin::DefaultPathFilter;
    use meari_core::index::{IssueInbox, RemoteIdentity, StateIndex};
    use meari_core::policy::SafetyThresholds;
    use meari_core::storage::{ObjectStore, StorageError};
    use meari_engine::daemon::runtime::{DaemonContext, RuntimeConfig};
    use meari_index::sqlite::SqliteStateIndex;
    use meari_storage::memory::InMemoryObjectStore;
    use tokio::sync::oneshot;
    use tokio_util::sync::CancellationToken;
    use tokio_util::task::TaskTracker;
    use tower::ServiceExt as _;

    use crate::daemon::build_daemon_context;
    use crate::web::{ApiToken, DaemonActivator, SettingsHost, WebContext, router};

    const TEST_PORT: u16 = 47_123;
    const TEST_HOST: &str = "127.0.0.1:47123";
    const TEST_ORIGIN: &str = "http://127.0.0.1:47123";
    const TEST_COOKIE: &str = "meari_session_47123";
    const TEST_TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const R2_ENDPOINT: &str = "https://acct123.r2.cloudflarestorage.com";
    const R2_BUCKET: &str = "meari-sync";
    const R2_KEY: &str = "r2-key-001";
    const R2_SECRET: &str = "super-secret-value-never-leaked";

    struct FakeSettingsHost {
        vars: HashMap<String, OsString>,
        store: Arc<InMemoryObjectStore>,
        fail_open_with_secret: bool,
    }

    impl SettingsHost for FakeSettingsHost {
        fn var_os(&self, name: &str) -> Option<OsString> {
            self.vars.get(name).cloned()
        }

        fn open_store(
            &self,
            config: super::S3Config,
        ) -> Result<Arc<dyn ObjectStore>, StorageError> {
            if self.fail_open_with_secret {
                return Err(StorageError::Unauthorized(format!(
                    "rejected key {} secret {}",
                    config.access_key_id,
                    config.secret_access_key.expose()
                )));
            }
            Ok(Arc::<InMemoryObjectStore>::clone(&self.store))
        }
    }

    fn setup_router(
        vars: HashMap<String, OsString>,
        fail_open_with_secret: bool,
    ) -> (
        Router,
        tempfile::TempDir,
        oneshot::Receiver<Arc<DaemonContext>>,
    ) {
        setup_router_with_safety(vars, fail_open_with_secret, SafetyThresholds::default())
    }

    fn setup_router_with_safety(
        vars: HashMap<String, OsString>,
        fail_open_with_secret: bool,
        safety_limits: SafetyThresholds,
    ) -> (
        Router,
        tempfile::TempDir,
        oneshot::Receiver<Arc<DaemonContext>>,
    ) {
        let root = tempfile::tempdir().expect("tempdir");
        let state_dir = root.path().join("state");
        std::fs::create_dir(&state_dir).expect("state dir");
        let index = Arc::new(SqliteStateIndex::open(state_dir.join("state.db")).expect("db"));
        let store = Arc::new(InMemoryObjectStore::new());
        let (tx, rx) = oneshot::channel();
        let ctx = WebContext {
            daemon: Mutex::new(None),
            state_dir,
            index: Arc::<SqliteStateIndex>::clone(&index) as Arc<dyn StateIndex>,
            inbox: index as Arc<dyn IssueInbox>,
            port: TEST_PORT,
            token: ApiToken::parse(TEST_TOKEN).expect("token"),
            shutdown: CancellationToken::new(),
            tasks: TaskTracker::new(),
            settings: Arc::new(FakeSettingsHost {
                vars,
                store,
                fail_open_with_secret,
            }),
            activator: Mutex::new(Some(DaemonActivator {
                config: RuntimeConfig::default(),
                safety_limits,
                sender: tx,
            })),
        };
        (router(ctx), root, rx)
    }

    fn active_router() -> (Router, tempfile::TempDir) {
        let root = tempfile::tempdir().expect("tempdir");
        let state_dir = root.path().join("state");
        std::fs::create_dir(&state_dir).expect("state dir");
        let daemon_index =
            Arc::new(SqliteStateIndex::open(state_dir.join("state.db")).expect("db"));
        let index = Arc::new(SqliteStateIndex::open(state_dir.join("state.db")).expect("db"));
        let store = Arc::new(InMemoryObjectStore::new());
        let daemon = build_daemon_context(
            state_dir.clone(),
            daemon_index,
            Arc::<InMemoryObjectStore>::clone(&store) as Arc<dyn ObjectStore>,
            RemoteIdentity::new(R2_ENDPOINT, R2_BUCKET),
            "existing-pc".to_owned(),
            RuntimeConfig::default(),
            SafetyThresholds::default(),
        );
        let _ = DefaultPathFilter;
        let ctx = WebContext {
            daemon: Mutex::new(Some(daemon)),
            state_dir,
            index: Arc::<SqliteStateIndex>::clone(&index) as Arc<dyn StateIndex>,
            inbox: index as Arc<dyn IssueInbox>,
            port: TEST_PORT,
            token: ApiToken::parse(TEST_TOKEN).expect("token"),
            shutdown: CancellationToken::new(),
            tasks: TaskTracker::new(),
            settings: Arc::new(FakeSettingsHost {
                vars: HashMap::new(),
                store,
                fail_open_with_secret: false,
            }),
            activator: Mutex::new(None),
        };
        (router(ctx), root)
    }

    async fn login(app: &Router) -> (String, String) {
        let code_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/session/code")
                    .header("host", TEST_HOST)
                    .header(TOKEN_HEADER, TEST_TOKEN)
                    .body(Body::empty())
                    .expect("code req"),
            )
            .await
            .expect("code resp");
        let bytes = to_bytes(code_resp.into_body(), usize::MAX)
            .await
            .expect("bytes");
        let code: SessionCodeResponse = serde_json::from_slice(&bytes).expect("json");
        let login_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/login?code={}", code.code))
                    .header("host", TEST_HOST)
                    .body(Body::empty())
                    .expect("login req"),
            )
            .await
            .expect("login resp");
        assert_eq!(login_resp.status(), StatusCode::SEE_OTHER);
        let location = login_resp
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .expect("location")
            .to_owned();
        let cookie = login_resp
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next())
            .and_then(|p| p.strip_prefix(&format!("{TEST_COOKIE}=")))
            .expect("cookie")
            .to_owned();
        (location, cookie)
    }

    fn encoded_form(device: &str, endpoint: &str, key: &str, secret: &str) -> String {
        format!(
            "device_name={device}&endpoint={}&bucket={R2_BUCKET}&region=auto&access_key_id={key}&secret_access_key={secret}",
            endpoint.replace(':', "%3A").replace('/', "%2F")
        )
    }

    async fn send_post(
        app: &Router,
        uri: &str,
        cookie: &str,
        body: String,
    ) -> axum::response::Response {
        app.clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("host", TEST_HOST)
                    .header("origin", TEST_ORIGIN)
                    .header("hx-request", "true")
                    .header("cookie", format!("{TEST_COOKIE}={cookie}"))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .expect("post req"),
            )
            .await
            .expect("post resp")
    }

    async fn read_body(resp: axum::response::Response) -> String {
        String::from_utf8(
            to_bytes(resp.into_body(), usize::MAX)
                .await
                .expect("bytes")
                .to_vec(),
        )
        .expect("utf8")
    }

    #[tokio::test]
    async fn setup_mode_isolation_redaction_and_activation_work() {
        let mut vars = HashMap::new();
        vars.insert("MEARI_DEVICE_NAME".to_owned(), OsString::from("env-device"));
        let (app, root, rx) = setup_router(vars, false);
        let state_dir = root.path().join("state");

        let status_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/status")
                    .header("host", TEST_HOST)
                    .header(TOKEN_HEADER, TEST_TOKEN)
                    .body(Body::empty())
                    .expect("status req"),
            )
            .await
            .expect("status resp");
        let status: DaemonStatusResponse =
            serde_json::from_str(&read_body(status_resp).await).expect("json");
        assert_eq!(status.daemon_state, DaemonState::SetupRequired);

        let vaults_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/vaults")
                    .header("host", TEST_HOST)
                    .header(TOKEN_HEADER, TEST_TOKEN)
                    .body(Body::empty())
                    .expect("vaults req"),
            )
            .await
            .expect("vaults resp");
        assert_eq!(vaults_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let err: ApiError = serde_json::from_str(&read_body(vaults_resp).await).expect("err");
        assert_eq!(err.error, ApiErrorCode::Unavailable);
        assert!(!err.message.to_ascii_lowercase().contains("shutting down"));

        let (location, cookie) = login(&app).await;
        assert_eq!(location, "/settings");

        let get_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/settings")
                    .header("host", TEST_HOST)
                    .header("cookie", format!("{TEST_COOKIE}={cookie}"))
                    .body(Body::empty())
                    .expect("get req"),
            )
            .await
            .expect("get resp");
        assert_eq!(get_resp.status(), StatusCode::OK);
        let html = read_body(get_resp).await;
        assert!(html.contains("MEARI_DEVICE_NAME"));
        assert!(!html.contains("allow_http"));
        assert!(html.contains("type=\"password\"") && html.contains("autocomplete=\"off\""));

        let body = encoded_form("form-pc", R2_ENDPOINT, R2_KEY, R2_SECRET);
        let save_resp = send_post(&app, "/settings", &cookie, body).await;
        assert_eq!(save_resp.status(), StatusCode::OK);
        assert_eq!(
            save_resp
                .headers()
                .get("hx-redirect")
                .and_then(|v| v.to_str().ok()),
            Some("/vaults")
        );
        assert!(state_dir.join("config.toml").is_file());
        assert!(state_dir.join("credentials").is_file());
        let activated = rx.await.expect("activated");
        assert_eq!(activated.device_name, "env-device");
    }

    #[tokio::test]
    async fn secret_redaction_loopback_and_active_reuse_rules_hold() {
        let (echo_app, _root, _rx) = setup_router(HashMap::new(), true);
        let (_, cookie) = login(&echo_app).await;

        for bad in [
            format!("http://127.0.0.1:{TEST_PORT}"),
            format!("https://acct123.r2.cloudflarestorage.com/{R2_BUCKET}"),
        ] {
            let body = encoded_form("pc-a", &bad, R2_KEY, R2_SECRET);
            let resp = send_post(&echo_app, "/settings/test", &cookie, body).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad}");
        }

        let fail_body = encoded_form("pc-a", R2_ENDPOINT, R2_KEY, R2_SECRET);
        let fail_resp = send_post(&echo_app, "/settings/test", &cookie, fail_body).await;
        assert_eq!(fail_resp.status(), StatusCode::BAD_REQUEST);
        let frag = read_body(fail_resp).await;
        assert!(!frag.contains(R2_SECRET) && !frag.contains(R2_KEY));
        assert!(frag.contains("[redacted]"));

        let (active_app, active_root) = active_router();
        let state_dir = active_root.path().join("state");
        std::fs::write(
            state_dir.join("config.toml"),
            format!("# keep\ndevice_name = \"existing-pc\"\n\n[remote]\nendpoint = \"{R2_ENDPOINT}\"\nbucket = \"{R2_BUCKET}\"\nallow_http = true\n"),
        )
        .expect("write cfg");
        let cred_path = state_dir.join("credentials");
        std::fs::write(
            &cred_path,
            format!("access_key_id = \"{R2_KEY}\"\nsecret_access_key = \"{R2_SECRET}\"\n"),
        )
        .expect("write cred");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&cred_path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod 600");
        }
        let (_, active_cookie) = login(&active_app).await;

        let changed_body = encoded_form(
            "existing-pc",
            "https://other.r2.cloudflarestorage.com",
            R2_KEY,
            "",
        );
        let changed_ep =
            send_post(&active_app, "/settings/test", &active_cookie, changed_body).await;
        assert_eq!(changed_ep.status(), StatusCode::BAD_REQUEST);

        let same_body = encoded_form("renamed-pc", R2_ENDPOINT, R2_KEY, "");
        let same_resp = send_post(&active_app, "/settings", &active_cookie, same_body).await;
        assert_eq!(same_resp.status(), StatusCode::OK);
        let cfg = std::fs::read_to_string(state_dir.join("config.toml")).expect("read cfg");
        assert!(cfg.contains("# keep") && cfg.contains("allow_http = true"));
    }

    #[tokio::test]
    async fn activation_forwards_custom_safety_limits_to_daemon_context() {
        let custom_limits = SafetyThresholds {
            max_batch_create_count: 17,
            max_batch_upload_bytes: 4_096,
            max_batch_delete_count: 5,
        };
        let (app, _root, rx) = setup_router_with_safety(HashMap::new(), false, custom_limits);
        let (_, cookie) = login(&app).await;
        let body = encoded_form("form-pc", R2_ENDPOINT, R2_KEY, R2_SECRET);
        let save_resp = send_post(&app, "/settings", &cookie, body).await;
        assert_eq!(save_resp.status(), StatusCode::OK);
        let activated = rx.await.expect("activated");
        assert_eq!(activated.safety_limits, custom_limits);
    }
}
