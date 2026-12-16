//! Contract tests for Stage 2 (`ui-02`): `--allow-setup` setup-only daemon mode,
//! unified `/settings` R2 onboarding and reconfiguration, security guards, and 1-time
//! hot activation (`docs/modules/frontend/interface.md`, `docs/modules/daemon/interface.md`).
//! Written by the lead; workers must not edit this file.

#[expect(dead_code, reason = "shared with the other CLI contract tests")]
mod cli_support;
#[expect(dead_code, reason = "shared with the other HTTP contract tests")]
mod web_support;

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use meari::{EXIT_ERROR, EXIT_OK};
use meari_core::api::{
    ApiErrorCode, DISCOVERY_FILE, DaemonState, DaemonStatusResponse, HttpDiscovery,
    SessionCodeResponse, TOKEN_FILE, TOKEN_HEADER,
};
use meari_core::index::{RemoteIdentity, StateIndex as _};
use meari_engine::daemon::runtime::RuntimeConfig;
use meari_engine::lock::daemon_running;
use meari_storage::memory::InMemoryObjectStore;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

use cli_support::{
    Device, TestResult as CliTestResult, eventually as cli_eventually, remote_files,
};
use web_support::{
    Failure, HOST, PORT, Point, SetupWeb, TestResult, Web, api, attribute_values, check_fragment,
    check_frame, expect_error, form_body, header_value, json, read_page, request, section,
    session as session_headers, with_body, write as write_headers,
};

fn htmx_get_headers(id: &str) -> Vec<(&'static str, String)> {
    let mut headers = session_headers(id);
    headers.push(("hx-request", "true".to_owned()));
    headers
}

fn form_post_headers(id: &str) -> Vec<(&'static str, String)> {
    let mut headers = write_headers(id);
    headers.push((
        "content-type",
        "application/x-www-form-urlencoded".to_owned(),
    ));
    headers
}

const R2_ENDPOINT: &str = "https://acct123.r2.cloudflarestorage.com";
const R2_BUCKET: &str = "meari-sync";
const R2_KEY: &str = "r2-access-key-001";
const R2_SECRET: &str = "super-secret-value-never-leaked-in-html";

fn settings_form(
    device_name: &str,
    endpoint: &str,
    bucket: &str,
    region: &str,
    access_key_id: &str,
    secret_access_key: &str,
) -> String {
    form_body(&[
        ("device_name", device_name),
        ("endpoint", endpoint),
        ("bucket", bucket),
        ("region", region),
        ("access_key_id", access_key_id),
        ("secret_access_key", secret_access_key),
    ])
}

fn write_existing_settings(
    state_dir: &Path,
    endpoint: &str,
    bucket: &str,
    allow_http: bool,
) -> TestResult {
    let config = format!(
        "# user comment kept across saves\ndevice_name = \"existing-pc\"\n\n[remote]\nendpoint = \"{endpoint}\"\nbucket = \"{bucket}\"\nregion = \"auto\"\nallow_http = {allow_http}\n"
    );
    let credentials =
        format!("access_key_id = \"{R2_KEY}\"\nsecret_access_key = \"{R2_SECRET}\"\n");
    std::fs::write(state_dir.join("config.toml"), config)?;
    let cred_path = state_dir.join("credentials");
    std::fs::write(&cred_path, credentials)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&cred_path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Setup-only HTTP isolation, status, and security guards

#[tokio::test]
async fn setup_mode_status_and_isolation_enforce_auth_order_and_preserve_issue_baseline()
-> TestResult {
    let web = SetupWeb::start()?;
    // Seed a historical issue so latest_issue_id is non-zero before activation.
    let vault_dir = tempfile::tempdir()?;
    let remote = RemoteIdentity::new(R2_ENDPOINT, R2_BUCKET);
    web.index
        .register_vault("papers", &vault_dir.path().to_string_lossy(), &remote)?;
    web.index.record_round(
        "papers",
        &meari_core::index::RoundRecord::Completed {
            at_ms: 1_000,
            conflict_copies: vec![meari_core::index::ConflictCopyRecord {
                copy_path: "a (pc).txt".to_owned(),
                detail: "conflict".to_owned(),
            }],
            trash: None,
            blocked: None,
        },
    )?;

    // Unauthenticated API requests MUST still return 401, never 503.
    let unauth = web
        .send(request("GET", "/api/v1/vaults", &[("host", HOST)])?)
        .await?;
    expect_error(unauth, StatusCode::UNAUTHORIZED, ApiErrorCode::Unauthorized).await?;

    // Authenticated GET /api/v1/status reports SetupRequired with real latest_issue_id.
    let status_resp = web.get("/api/v1/status").await?;
    assert_eq!(status_resp.status(), StatusCode::OK);
    let body: DaemonStatusResponse = json(status_resp).await?;
    assert_eq!(body.daemon_state, DaemonState::SetupRequired);
    assert_eq!(body.unresolved_issue_count, 0);
    assert_eq!(body.vaults, []);
    assert!(
        body.latest_issue_id.is_some_and(|id| id >= 1),
        "latest_issue_id must reflect state.db so tray baseline does not re-notify: {body:?}"
    );

    // Sync-dependent API routes return 503 Unavailable with a non-shutdown message.
    for (method, path) in [
        ("GET", "/api/v1/vaults"),
        ("GET", "/api/v1/inbox"),
        ("GET", "/api/v1/remote-vaults"),
    ] {
        let response = web.send(request(method, path, &api())?).await?;
        let err = expect_error(
            response,
            StatusCode::SERVICE_UNAVAILABLE,
            ApiErrorCode::Unavailable,
        )
        .await?;
        assert!(
            !err.message.to_ascii_lowercase().contains("shutting down"),
            "setup-only 503 must not claim daemon is shutting down: {}",
            err.message
        );
    }

    // Login in setup-only mode redirects to /settings.
    let session = web.login().await?;

    // Sync-dependent GET screens redirect to /settings (303 for normal, HX-Redirect for HTMX).
    for path in ["/", "/inbox", "/vaults", "/remote-vaults"] {
        let normal = web
            .send(request("GET", path, &session_headers(&session))?)
            .await?;
        assert_eq!(normal.status(), StatusCode::SEE_OTHER, "GET {path}");
        assert_eq!(
            header_value(normal.headers(), "location"),
            Some("/settings")
        );

        let htmx = web
            .send(request("GET", path, &htmx_get_headers(&session))?)
            .await?;
        assert_eq!(htmx.status(), StatusCode::OK, "HTMX GET {path}");
        assert_eq!(
            header_value(htmx.headers(), "hx-redirect"),
            Some("/settings")
        );
    }

    // Sync-dependent POST screens return 503 HTML fragment.
    let post = web
        .send(with_body(
            "POST",
            "/vaults",
            &form_post_headers(&session),
            form_body(&[("vault_id", "papers"), ("local_path", "/tmp")]),
        )?)
        .await?;
    assert_eq!(post.status(), StatusCode::SERVICE_UNAVAILABLE);
    let frag = read_page(post).await?;
    check_fragment("setup-only POST /vaults", &frag)?;

    // GET /settings passes the full page frame check and includes password autocomplete=off.
    let settings_page = read_page(
        web.send(request("GET", "/settings", &session_headers(&session))?)
            .await?,
    )
    .await?;
    assert_eq!(settings_page.status, StatusCode::OK);
    check_frame("GET /settings", &settings_page)?;
    assert!(
        settings_page.html.contains("type=\"password\"")
            && settings_page.html.contains("autocomplete=\"off\""),
        "secret input must be password with autocomplete=off"
    );
    assert!(
        !settings_page.html.contains("allow_http"),
        "web UI must not expose allow_http toggle"
    );

    // HEAD /settings is refused (405).
    let head = web
        .send(request("HEAD", "/settings", &session_headers(&session))?)
        .await?;
    assert_eq!(head.status(), StatusCode::METHOD_NOT_ALLOWED);
    Ok(())
}

#[tokio::test]
async fn settings_security_guards_redaction_and_self_loopback_refusal() -> TestResult {
    let web = SetupWeb::start_with_env(HashMap::new(), true)?;
    let session = web.login().await?;

    // Missing Origin or HX-Request on POST /settings/test is 403.
    let no_origin = web
        .send(with_body(
            "POST",
            "/settings/test",
            &htmx_get_headers(&session),
            settings_form("pc-a", R2_ENDPOINT, R2_BUCKET, "auto", R2_KEY, R2_SECRET),
        )?)
        .await?;
    assert_eq!(no_origin.status(), StatusCode::FORBIDDEN);

    // Self-loopback endpoints are rejected with 400.
    for bad_endpoint in [
        format!("http://127.0.0.1:{PORT}"),
        format!("http://localhost:{PORT}"),
        format!("http://[::1]:{PORT}"),
        format!("https://acct123.r2.cloudflarestorage.com/{R2_BUCKET}"),
    ] {
        let resp = web
            .send(with_body(
                "POST",
                "/settings/test",
                &form_post_headers(&session),
                settings_form("pc-a", &bad_endpoint, R2_BUCKET, "auto", R2_KEY, R2_SECRET),
            )?)
            .await?;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad_endpoint}");
        let frag = read_page(resp).await?;
        check_fragment("bad endpoint fragment", &frag)?;
        assert!(!frag.html.contains(R2_SECRET), "secret leaked");
    }

    // Store failure echoes credentials; handler MUST redact both key and secret and write no files.
    let fail = web
        .send(with_body(
            "POST",
            "/settings/test",
            &form_post_headers(&session),
            settings_form("pc-a", R2_ENDPOINT, R2_BUCKET, "auto", R2_KEY, R2_SECRET),
        )?)
        .await?;
    assert_eq!(fail.status(), StatusCode::BAD_REQUEST);
    let frag = read_page(fail).await?;
    check_fragment("redacted test error", &frag)?;
    assert!(
        !frag.html.contains(R2_SECRET),
        "secret leaked: {}",
        frag.html
    );
    assert!(
        !frag.html.contains(R2_KEY),
        "access key leaked: {}",
        frag.html
    );
    assert!(
        frag.html.contains("[redacted]"),
        "expected redaction marker: {}",
        frag.html
    );
    assert!(!web.state_dir.join("config.toml").exists());
    assert!(!web.state_dir.join("credentials").exists());
    Ok(())
}

#[tokio::test]
async fn setup_save_activates_once_and_re_resolves_env_vars() -> TestResult {
    let mut vars = HashMap::new();
    vars.insert("MEARI_DEVICE_NAME".to_owned(), OsString::from("env-device"));
    let web = SetupWeb::start_with_env(vars, false)?;
    let session = web.login().await?;

    // GET /settings warns about MEARI_DEVICE_NAME override.
    let get = read_page(
        web.send(request("GET", "/settings", &session_headers(&session))?)
            .await?,
    )
    .await?;
    assert!(
        get.html.contains("MEARI_DEVICE_NAME"),
        "env override banner missing"
    );

    // POST /settings saves files, activates daemon with effective settings, and sends HX-Redirect: /vaults.
    let saved = web
        .send(with_body(
            "POST",
            "/settings",
            &form_post_headers(&session),
            settings_form("form-pc", R2_ENDPOINT, R2_BUCKET, "auto", R2_KEY, R2_SECRET),
        )?)
        .await?;
    assert_eq!(saved.status(), StatusCode::OK);
    assert_eq!(
        header_value(saved.headers(), "hx-redirect"),
        Some("/vaults")
    );
    let frag = read_page(saved).await?;
    check_fragment("setup save fragment", &frag)?;
    assert!(!frag.html.contains(R2_SECRET));

    // Files were written (0o600 on Unix).
    let cfg = std::fs::read_to_string(web.state_dir.join("config.toml"))?;
    assert!(cfg.contains("device_name = \"form-pc\""));
    assert!(cfg.contains(R2_ENDPOINT));
    let cred = std::fs::read_to_string(web.state_dir.join("credentials"))?;
    assert!(cred.contains(R2_KEY));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(web.state_dir.join("credentials"))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Activated DaemonContext used effective settings (env MEARI_DEVICE_NAME wins over file).
    let daemon = web.receive_activated().await?;
    assert_eq!(daemon.device_name, "env-device");
    assert_eq!(daemon.remote, RemoteIdentity::new(R2_ENDPOINT, R2_BUCKET));

    // Status immediately reports Idle (not SetupRequired) on the same router & session.
    let status: DaemonStatusResponse = json(web.get("/api/v1/status").await?).await?;
    assert_eq!(status.daemon_state, DaemonState::Idle);
    Ok(())
}

#[tokio::test]
async fn active_reconfigure_secret_reuse_and_inline_toml_guard() -> TestResult {
    let web = Web::start()?;
    write_existing_settings(web.state_dir(), R2_ENDPOINT, R2_BUCKET, true)?;
    let session = web.login().await?;

    // GET /settings shows existing non-secret values, never the secret.
    let get = read_page(
        web.send(request("GET", "/settings", &session_headers(&session))?)
            .await?,
    )
    .await?;
    assert_eq!(get.status, StatusCode::OK);
    check_frame("active GET /settings", &get)?;
    assert!(get.html.contains("existing-pc"));
    assert!(get.html.contains(R2_ENDPOINT));
    assert!(get.html.contains(R2_KEY));
    assert!(
        !get.html.contains(R2_SECRET),
        "secret MUST never appear in GET /settings"
    );

    // Blank secret with CHANGED endpoint is refused (400) — prevents SigV4 leak.
    let changed_endpoint = web
        .send(with_body(
            "POST",
            "/settings/test",
            &form_post_headers(&session),
            settings_form(
                "existing-pc",
                "https://other.r2.cloudflarestorage.com",
                R2_BUCKET,
                "auto",
                R2_KEY,
                "",
            ),
        )?)
        .await?;
    assert_eq!(changed_endpoint.status(), StatusCode::BAD_REQUEST);

    // Blank secret with CHANGED access_key_id is refused (400).
    let changed_key = web
        .send(with_body(
            "POST",
            "/settings",
            &form_post_headers(&session),
            settings_form(
                "existing-pc",
                R2_ENDPOINT,
                R2_BUCKET,
                "auto",
                "other-key",
                "",
            ),
        )?)
        .await?;
    assert_eq!(changed_key.status(), StatusCode::BAD_REQUEST);

    // Blank secret with UNCHANGED endpoint + access_key_id succeeds, preserves comments & allow_http,
    // does NOT send HX-Redirect, and keeps running DaemonContext.remote unchanged.
    let same_key = web
        .send(with_body(
            "POST",
            "/settings",
            &form_post_headers(&session),
            settings_form("renamed-pc", R2_ENDPOINT, "new-bucket", "auto", R2_KEY, ""),
        )?)
        .await?;
    assert_eq!(same_key.status(), StatusCode::OK);
    assert_eq!(header_value(same_key.headers(), "hx-redirect"), None);
    let frag = read_page(same_key).await?;
    check_fragment("active save fragment", &frag)?;
    assert!(
        frag.html.contains("재시작"),
        "expected restart notice: {}",
        frag.html
    );

    let updated = std::fs::read_to_string(web.state_dir().join("config.toml"))?;
    assert!(updated.contains("# user comment kept across saves"));
    assert!(updated.contains("device_name = \"renamed-pc\""));
    assert!(updated.contains("bucket = \"new-bucket\""));
    assert!(
        updated.contains("allow_http = true"),
        "existing allow_http must be preserved"
    );
    assert_eq!(
        web.daemon.remote,
        web_support::daemon_remote(),
        "running DaemonContext must not change on active reconfigure"
    );
    Ok(())
}

#[tokio::test]
async fn active_settings_rejects_inline_toml_and_transient_storage_errors() -> TestResult {
    let web = Web::start()?;
    let session = web.login().await?;

    // Inline TOML table in config.toml returns 400 (not 500) on save.
    std::fs::write(
        web.state_dir().join("config.toml"),
        "device_name = \"x\"\nremote = { endpoint = \"https://acct123.r2.cloudflarestorage.com\" }\n",
    )?;
    let inline_err = web
        .send(with_body(
            "POST",
            "/settings",
            &form_post_headers(&session),
            settings_form("x", R2_ENDPOINT, R2_BUCKET, "auto", R2_KEY, R2_SECRET),
        )?)
        .await?;
    assert_eq!(inline_err.status(), StatusCode::BAD_REQUEST);

    // Storage connection failure on POST /settings/test returns 400 and does not overwrite files.
    web.store.fail(Point::List, Some(Failure::Transient))?;
    let conn_fail = web
        .send(with_body(
            "POST",
            "/settings/test",
            &form_post_headers(&session),
            settings_form("x", R2_ENDPOINT, R2_BUCKET, "auto", R2_KEY, R2_SECRET),
        )?)
        .await?;
    assert_eq!(conn_fail.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// CLI `meari daemon --allow-setup` fail-fast boundaries and live end-to-end hot activation

#[tokio::test]
async fn allow_setup_still_refuses_corrupt_or_incomplete_settings() -> CliTestResult {
    let store = Arc::new(InMemoryObjectStore::new());

    // Default `meari daemon` without --allow-setup still fails when settings are missing.
    let empty = Device::new("pc-a", &store)?;
    let cleared = [
        ("MEARI_S3_ENDPOINT", None),
        ("MEARI_S3_BUCKET", None),
        ("MEARI_S3_ACCESS_KEY_ID", None),
        ("MEARI_S3_SECRET_ACCESS_KEY", None),
        ("MEARI_DEVICE_NAME", None),
    ];
    let default_fail = empty.run_with(&cleared, &["daemon"]).await?;
    assert_eq!(default_fail.code, EXIT_ERROR);
    assert!(
        default_fail.stderr.contains("--allow-setup"),
        "missing settings hint should mention --allow-setup: {}",
        default_fail.stderr
    );

    // Incomplete env credential pair (access key without secret) MUST fail even with --allow-setup.
    let incomplete = empty
        .run_with(
            &[
                ("MEARI_S3_ENDPOINT", None),
                ("MEARI_S3_BUCKET", None),
                ("MEARI_S3_ACCESS_KEY_ID", Some("only-id")),
                ("MEARI_S3_SECRET_ACCESS_KEY", None),
                ("MEARI_DEVICE_NAME", None),
            ],
            &["daemon", "--allow-setup", "--http-port", "0"],
        )
        .await?;
    assert_eq!(incomplete.code, EXIT_ERROR, "{incomplete:?}");

    // Invalid device_name MUST fail even with --allow-setup.
    let bad_device = empty
        .run_with(
            &[
                ("MEARI_S3_ENDPOINT", None),
                ("MEARI_S3_BUCKET", None),
                ("MEARI_S3_ACCESS_KEY_ID", None),
                ("MEARI_S3_SECRET_ACCESS_KEY", None),
                ("MEARI_DEVICE_NAME", Some("bad/device")),
            ],
            &["daemon", "--allow-setup", "--http-port", "0"],
        )
        .await?;
    assert_eq!(bad_device.code, EXIT_ERROR, "{bad_device:?}");

    // Non-loopback plain HTTP endpoint without allow_http MUST fail even with --allow-setup.
    let bad_http = empty
        .run_with(
            &[
                ("MEARI_S3_ENDPOINT", Some("http://storage.example.com")),
                ("MEARI_S3_BUCKET", None),
                ("MEARI_S3_ACCESS_KEY_ID", None),
                ("MEARI_S3_SECRET_ACCESS_KEY", None),
                ("MEARI_DEVICE_NAME", None),
            ],
            &["daemon", "--allow-setup", "--http-port", "0"],
        )
        .await?;
    assert_eq!(bad_http.code, EXIT_ERROR, "{bad_http:?}");

    // Broken config.toml MUST fail even with --allow-setup.
    std::fs::create_dir_all(empty.state_dir())?;
    std::fs::write(empty.state_dir().join("config.toml"), "not = [valid toml")?;
    let corrupt = empty
        .run_with(&cleared, &["daemon", "--allow-setup", "--http-port", "0"])
        .await?;
    assert_eq!(corrupt.code, EXIT_ERROR, "{corrupt:?}");
    std::fs::remove_file(empty.state_dir().join("config.toml"))?;

    // On Unix, world-readable credentials MUST fail even with --allow-setup.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let cred = empty.state_dir().join("credentials");
        std::fs::write(&cred, "access_key_id = \"a\"\nsecret_access_key = \"b\"\n")?;
        std::fs::set_permissions(&cred, std::fs::Permissions::from_mode(0o644))?;
        let wide = empty
            .run_with(&cleared, &["daemon", "--allow-setup", "--http-port", "0"])
            .await?;
        assert_eq!(wide.code, EXIT_ERROR, "{wide:?}");
    }
    Ok(())
}

async fn raw_http(port: u16, request: &str) -> CliTestResult<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    stream.write_all(request.as_bytes()).await?;
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = std::str::from_utf8(buf.get(..pos).unwrap_or_default())?;
            let body_start = pos + 4;
            let content_len = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            if buf.len() >= body_start + content_len {
                let total = body_start + content_len;
                return Ok(String::from_utf8(
                    buf.get(..total).unwrap_or_default().to_vec(),
                )?);
            }
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(String::from_utf8(buf)?);
        }
        buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
    }
}

fn http_body(raw: &str) -> &str {
    raw.split_once("\r\n\r\n").map_or("", |(_, body)| body)
}

async fn login_setup_session(port: u16, token: &str) -> CliTestResult<String> {
    let code_raw = raw_http(
        port,
        &format!(
            "POST /api/v1/session/code HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{TOKEN_HEADER}: {token}\r\nContent-Length: 0\r\n\r\n"
        ),
    )
    .await?;
    let session_code: SessionCodeResponse = serde_json::from_str(http_body(&code_raw))?;
    let login_raw = raw_http(
        port,
        &format!(
            "GET /login?code={} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n",
            session_code.code
        ),
    )
    .await?;
    assert!(login_raw.starts_with("HTTP/1.1 303"), "{login_raw}");
    let cookie_prefix = format!("meari_session_{port}=");
    login_raw
        .lines()
        .find_map(|line| {
            if line.to_ascii_lowercase().starts_with("set-cookie:") {
                line.split_once(&cookie_prefix)
                    .and_then(|(_, rest)| rest.split(';').next())
                    .map(str::to_owned)
            } else {
                None
            }
        })
        .ok_or_else(|| "missing session cookie".into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allow_setup_daemon_activates_live_and_syncs_vault_then_cleans_up() -> CliTestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    device.write("hello.txt", b"from-setup-daemon")?;

    let cleared = [
        ("MEARI_S3_ENDPOINT", None),
        ("MEARI_S3_BUCKET", None),
        ("MEARI_S3_ACCESS_KEY_ID", None),
        ("MEARI_S3_SECRET_ACCESS_KEY", None),
        ("MEARI_DEVICE_NAME", None),
    ];
    let stop = CancellationToken::new();
    let daemon = device.run_with_until(
        &cleared,
        &[
            "daemon",
            "--allow-setup",
            "--http-port",
            "0",
            "--debounce",
            "1",
        ],
        stop.clone(),
    );

    let state_dir = device.state_dir().to_path_buf();
    let vault_dir = device.vault_dir().to_path_buf();
    let store_check = Arc::clone(&store);
    let driver = async move {
        let stop_on_exit = stop.clone();
        let result: CliTestResult = async {
            let wait = Duration::from_secs(15);
            cli_eventually("http.json appears", wait, || async {
                Ok(state_dir.join(DISCOVERY_FILE).is_file())
            })
            .await?;
            let discovery: HttpDiscovery =
                serde_json::from_slice(&std::fs::read(state_dir.join(DISCOVERY_FILE))?)?;
            let token = std::fs::read_to_string(state_dir.join(TOKEN_FILE))?
                .trim()
                .to_owned();
            let port = discovery.port;

            let status_raw = raw_http(
                port,
                &format!(
                    "GET /api/v1/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{TOKEN_HEADER}: {token}\r\n\r\n"
                ),
            )
            .await?;
            let status: DaemonStatusResponse = serde_json::from_str(http_body(&status_raw))?;
            assert_eq!(status.daemon_state, DaemonState::SetupRequired);

            let session = login_setup_session(port, &token).await?;
            let body = settings_form("pc-live", R2_ENDPOINT, R2_BUCKET, "auto", R2_KEY, R2_SECRET);
            let save_raw = raw_http(
                port,
                &format!(
                    "POST /settings HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nHX-Request: true\r\nCookie: meari_session_{port}={session}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ),
            )
            .await?;
            assert!(save_raw.starts_with("HTTP/1.1 200"), "{save_raw}");
            assert!(
                save_raw
                    .to_ascii_lowercase()
                    .contains("hx-redirect: /vaults"),
                "{save_raw}"
            );

            let connect_json = serde_json::json!({
                "vault_id": "papers",
                "local_path": vault_dir.to_string_lossy(),
                "use_default_filter": true
            })
            .to_string();
            let connect_raw = raw_http(
                port,
                &format!(
                    "POST /api/v1/vaults HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{TOKEN_HEADER}: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{connect_json}",
                    connect_json.len()
                ),
            )
            .await?;
            assert!(connect_raw.starts_with("HTTP/1.1 201"), "{connect_raw}");

            cli_eventually("activated daemon syncs vault", wait, || async {
                Ok(remote_files(&store_check, "papers")
                    .await?
                    .contains("hello.txt"))
            })
            .await?;
            Ok(())
        }
        .await;
        stop_on_exit.cancel();
        result
    };

    let (output, checked) = tokio::join!(daemon, driver);
    let output = output?;
    checked?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    assert!(!device.state_dir().join(DISCOVERY_FILE).exists());
    assert!(!daemon_running(device.state_dir())?);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allow_setup_daemon_shuts_down_cleanly_without_activation() -> CliTestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    let cleared = [
        ("MEARI_S3_ENDPOINT", None),
        ("MEARI_S3_BUCKET", None),
        ("MEARI_S3_ACCESS_KEY_ID", None),
        ("MEARI_S3_SECRET_ACCESS_KEY", None),
        ("MEARI_DEVICE_NAME", None),
    ];
    let stop = CancellationToken::new();
    let daemon = device.run_with_until(
        &cleared,
        &["daemon", "--allow-setup", "--http-port", "0"],
        stop.clone(),
    );
    let state_dir = device.state_dir().to_path_buf();
    let driver = async move {
        let wait = Duration::from_secs(15);
        cli_eventually("setup http.json appears", wait, || async {
            Ok(state_dir.join(DISCOVERY_FILE).is_file())
        })
        .await?;
        let discovery: HttpDiscovery =
            serde_json::from_slice(&std::fs::read(state_dir.join(DISCOVERY_FILE))?)?;
        let token = std::fs::read_to_string(state_dir.join(TOKEN_FILE))?
            .trim()
            .to_owned();
        let port = discovery.port;
        let shutdown_raw = raw_http(
            port,
            &format!(
                "POST /api/v1/shutdown HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{TOKEN_HEADER}: {token}\r\nContent-Length: 0\r\n\r\n"
            ),
        )
        .await?;
        assert!(shutdown_raw.starts_with("HTTP/1.1 202"), "{shutdown_raw}");
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    let (output, checked) = tokio::join!(daemon, driver);
    let output = output?;
    checked?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    assert!(!device.state_dir().join(DISCOVERY_FILE).exists());
    assert!(!daemon_running(device.state_dir())?);
    assert!(!device.state_dir().join("config.toml").exists());
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Stage 3 (`ui-03`): smart `/remote-vaults` redirect and encrypted device pairing code

fn extract_export_fields(html: &str) -> TestResult<(String, String)> {
    let bundle_tag = section(html, "meari-setup:v1:", "</textarea>")
        .ok_or_else(|| format!("missing meari-setup:v1 bundle in fragment: {html}"))?;
    let bundle = bundle_tag
        .strip_suffix("</textarea>")
        .ok_or("missing closing textarea")?
        .trim()
        .to_owned();
    let passphrase = attribute_values(html, "value")
        .into_iter()
        .find(|v| v.len() == 14 && v.chars().filter(|&c| c == '-').count() == 2)
        .ok_or_else(|| format!("missing XXXX-XXXX-XXXX passphrase input in fragment: {html}"))?;
    Ok((bundle, passphrase))
}

#[tokio::test]
async fn setup_redirect_targets_remote_vaults_when_manifests_exist_and_falls_back_on_env_override()
-> TestResult {
    // 1. Only reserved key `vaults/index.json` -> /vaults (not a vault manifest).
    let reserved_only = SetupWeb::start()?;
    reserved_only
        .put_raw("vaults/index.json", b"{}".to_vec())
        .await?;
    let s1 = reserved_only.login().await?;
    let r1 = reserved_only
        .send(with_body(
            "POST",
            "/settings",
            &form_post_headers(&s1),
            settings_form("pc-1", R2_ENDPOINT, R2_BUCKET, "auto", R2_KEY, R2_SECRET),
        )?)
        .await?;
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(header_value(r1.headers(), "hx-redirect"), Some("/vaults"));

    // 2. Existing remote vault manifest -> /remote-vaults.
    let with_manifest = SetupWeb::start()?;
    with_manifest
        .put_raw("vaults/papers/manifest", b"manifest-bytes".to_vec())
        .await?;
    let s2 = with_manifest.login().await?;
    let r2 = with_manifest
        .send(with_body(
            "POST",
            "/settings",
            &form_post_headers(&s2),
            settings_form("pc-2", R2_ENDPOINT, R2_BUCKET, "auto", R2_KEY, R2_SECRET),
        )?)
        .await?;
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(
        header_value(r2.headers(), "hx-redirect"),
        Some("/remote-vaults")
    );

    // 3. Existing remote vault + MEARI_DEVICE_NAME override (same S3 target) -> /remote-vaults.
    let mut device_env = HashMap::new();
    device_env.insert("MEARI_DEVICE_NAME".to_owned(), OsString::from("env-pc"));
    let with_device_env = SetupWeb::start_with_env(device_env, false)?;
    with_device_env
        .put_raw("vaults/papers/manifest", b"manifest-bytes".to_vec())
        .await?;
    let s3 = with_device_env.login().await?;
    let r3 = with_device_env
        .send(with_body(
            "POST",
            "/settings",
            &form_post_headers(&s3),
            settings_form("pc-3", R2_ENDPOINT, R2_BUCKET, "auto", R2_KEY, R2_SECRET),
        )?)
        .await?;
    assert_eq!(r3.status(), StatusCode::OK);
    assert_eq!(
        header_value(r3.headers(), "hx-redirect"),
        Some("/remote-vaults")
    );

    // 4. Existing remote vault + MEARI_S3_BUCKET override (different S3 target) -> /vaults fallback.
    let mut bucket_env = HashMap::new();
    bucket_env.insert("MEARI_S3_BUCKET".to_owned(), OsString::from("other-bucket"));
    let with_bucket_env = SetupWeb::start_with_env(bucket_env, false)?;
    with_bucket_env
        .put_raw("vaults/papers/manifest", b"manifest-bytes".to_vec())
        .await?;
    let s4 = with_bucket_env.login().await?;
    let r4 = with_bucket_env
        .send(with_body(
            "POST",
            "/settings",
            &form_post_headers(&s4),
            settings_form("pc-4", R2_ENDPOINT, R2_BUCKET, "auto", R2_KEY, R2_SECRET),
        )?)
        .await?;
    assert_eq!(r4.status(), StatusCode::OK);
    assert_eq!(header_value(r4.headers(), "hx-redirect"), Some("/vaults"));
    Ok(())
}

#[tokio::test]
async fn export_is_active_only_requires_saved_files_and_round_trips_into_setup_import() -> TestResult
{
    // Setup-only POST /settings/export is refused with 503.
    let setup1 = SetupWeb::start()?;
    let setup_session = setup1.login().await?;
    let setup_export = setup1
        .send(with_body(
            "POST",
            "/settings/export",
            &form_post_headers(&setup_session),
            String::new(),
        )?)
        .await?;
    assert_eq!(setup_export.status(), StatusCode::SERVICE_UNAVAILABLE);
    check_fragment("setup export 503", &read_page(setup_export).await?)?;

    // Active POST /settings/export without saved files returns 400.
    let mut env = HashMap::new();
    env.insert("MEARI_S3_BUCKET".to_owned(), OsString::from("env-bucket"));
    let active = Web::start_with_env(RuntimeConfig::default(), env, false)?;
    let active_session = active.login().await?;
    let no_files = active
        .send(with_body(
            "POST",
            "/settings/export",
            &form_post_headers(&active_session),
            String::new(),
        )?)
        .await?;
    assert_eq!(no_files.status(), StatusCode::BAD_REQUEST);
    check_fragment("missing files export 400", &read_page(no_files).await?)?;

    // Active POST /settings/export with saved files produces encrypted bundle + passphrase + env warning.
    write_existing_settings(active.state_dir(), R2_ENDPOINT, R2_BUCKET, true)?;
    let exported = active
        .send(with_body(
            "POST",
            "/settings/export",
            &form_post_headers(&active_session),
            String::new(),
        )?)
        .await?;
    assert_eq!(exported.status(), StatusCode::OK);
    let export_frag = read_page(exported).await?;
    check_fragment("export fragment", &export_frag)?;
    assert!(
        !export_frag.html.contains(R2_SECRET),
        "secret leaked in export"
    );
    assert!(!export_frag.html.contains(R2_KEY), "key leaked in export");
    assert!(export_frag.html.contains("MEARI_S3_BUCKET"));
    let (bundle, passphrase) = extract_export_fields(&export_frag.html)?;

    // Device 2 imports the bundle with lowercase/spaced passphrase; preserves local comment & allow_http
    // and redirects to /remote-vaults because a remote manifest exists.
    let device2 = SetupWeb::start()?;
    device2
        .put_raw("vaults/notes/manifest", b"manifest-bytes".to_vec())
        .await?;
    std::fs::write(
        device2.state_dir.join("config.toml"),
        "# local comment\n\n[remote]\nallow_http = true\n",
    )?;
    let s2 = device2.login().await?;
    let messy_pass = format!("  {}  ", passphrase.to_ascii_lowercase().replace('-', " "));
    let imported = device2
        .send(with_body(
            "POST",
            "/settings/import",
            &form_post_headers(&s2),
            form_body(&[
                ("device_name", "laptop-2"),
                ("bundle", &bundle),
                ("passphrase", &messy_pass),
            ]),
        )?)
        .await?;
    assert_eq!(imported.status(), StatusCode::OK);
    assert_eq!(
        header_value(imported.headers(), "hx-redirect"),
        Some("/remote-vaults")
    );
    let import_frag = read_page(imported).await?;
    check_fragment("import success fragment", &import_frag)?;
    assert!(!import_frag.html.contains(R2_SECRET));

    let cfg = std::fs::read_to_string(device2.state_dir.join("config.toml"))?;
    assert!(cfg.contains("# local comment"));
    assert!(cfg.contains("device_name = \"laptop-2\""));
    assert!(cfg.contains("allow_http = true"));
    let daemon = device2.receive_activated().await?;
    assert_eq!(daemon.device_name, "laptop-2");
    assert_eq!(daemon.remote, RemoteIdentity::new(R2_ENDPOINT, R2_BUCKET));
    Ok(())
}

#[tokio::test]
async fn import_rejects_bad_bundles_uniformly_and_redacts_connection_errors() -> TestResult {
    // Export a valid bundle from an active device first.
    let active = Web::start()?;
    write_existing_settings(active.state_dir(), R2_ENDPOINT, R2_BUCKET, false)?;
    let s_active = active.login().await?;
    let export_frag = read_page(
        active
            .send(with_body(
                "POST",
                "/settings/export",
                &form_post_headers(&s_active),
                String::new(),
            )?)
            .await?,
    )
    .await?;
    let (bundle, passphrase) = extract_export_fields(&export_frag.html)?;

    // Missing Origin on POST /settings/import -> 403.
    let device2 = SetupWeb::start_with_env(HashMap::new(), true)?;
    let s2 = device2.login().await?;
    let no_origin = device2
        .send(with_body(
            "POST",
            "/settings/import",
            &htmx_get_headers(&s2),
            form_body(&[
                ("device_name", "pc-b"),
                ("bundle", &bundle),
                ("passphrase", &passphrase),
            ]),
        )?)
        .await?;
    assert_eq!(no_origin.status(), StatusCode::FORBIDDEN);

    // Flip one character near the end of the ciphertext to test tag authentication failure.
    let mut tampered = bundle.clone();
    let replacement = if tampered.ends_with('A') { 'B' } else { 'A' };
    tampered.pop();
    tampered.push(replacement);

    let oversized = format!("meari-setup:v1:{}", "A".repeat(4_100));
    let wrong_pass = "2345-6789-ABCD";
    let bad_cases = [
        ("bad-prefix:AAAA", passphrase.as_str()),
        (oversized.as_str(), passphrase.as_str()),
        (tampered.as_str(), passphrase.as_str()),
        (bundle.as_str(), wrong_pass),
        ("meari-setup:v1:!!!not-base64!!!", passphrase.as_str()),
    ];
    let mut first_error = None;
    for (bad_bundle, bad_pass) in bad_cases {
        let resp = device2
            .send(with_body(
                "POST",
                "/settings/import",
                &form_post_headers(&s2),
                form_body(&[
                    ("device_name", "pc-b"),
                    ("bundle", bad_bundle),
                    ("passphrase", bad_pass),
                ]),
            )?)
            .await?;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let frag = read_page(resp).await?;
        check_fragment("bad bundle 400", &frag)?;
        assert!(!frag.html.contains(R2_SECRET));
        assert!(!frag.html.contains(wrong_pass));
        if let Some(expected) = &first_error {
            assert_eq!(
                &frag.html, expected,
                "syntax and auth failures must return the same uniform 400 message"
            );
        } else {
            first_error = Some(frag.html);
        }
    }

    // Valid bundle with failing store that echoes credentials -> 400 with [redacted], no files written.
    let conn_fail = device2
        .send(with_body(
            "POST",
            "/settings/import",
            &form_post_headers(&s2),
            form_body(&[
                ("device_name", "pc-b"),
                ("bundle", &bundle),
                ("passphrase", &passphrase),
            ]),
        )?)
        .await?;
    assert_eq!(conn_fail.status(), StatusCode::BAD_REQUEST);
    let fail_frag = read_page(conn_fail).await?;
    check_fragment("redacted import conn failure", &fail_frag)?;
    assert!(!fail_frag.html.contains(R2_SECRET), "{}", fail_frag.html);
    assert!(!fail_frag.html.contains(R2_KEY), "{}", fail_frag.html);
    assert!(fail_frag.html.contains("[redacted]"), "{}", fail_frag.html);
    assert!(!device2.state_dir.join("config.toml").exists());
    assert!(!device2.state_dir.join("credentials").exists());
    Ok(())
}
