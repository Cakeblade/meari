//! Contract tests for the security skeleton of the HTTP layer (docs/modules/frontend/interface.md
//! §3 요청 검사와 보안 헤더, §4 오류 형식, §8 세션 코드와 데몬 끄기; docs/plans/M4.md M4-b).
//! Requests go straight into the router (`oneshot`); time is paused, so code and session
//! lifetimes move with `tokio::time::advance`.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the JSON API tests share this setup")]
mod web_support;

use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use meari_core::api::{ApiErrorCode, SessionCodeResponse};
use tokio::time::advance;

use web_support::{
    COOKIE, HOST, ORIGIN, PORT, TOKEN, TestResult, Web, api, api_error, bytes, header_value,
    is_lower_hex_64, json, request, session, session_id, set_cookies, text, write,
};

const SECURITY_HEADERS: [(&str, &str); 5] = [
    (
        "content-security-policy",
        "default-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
    ),
    ("x-frame-options", "DENY"),
    ("cache-control", "no-store"),
    ("referrer-policy", "no-referrer"),
    ("x-content-type-options", "nosniff"),
];

const HTMX: &[u8] = include_bytes!("../assets/htmx.min.js");

/// A named case and the headers it sends.
type Case<'a> = (&'a str, Vec<(&'a str, &'a str)>);

fn minutes(value: u64) -> Duration {
    Duration::from_secs(value * 60)
}

/// The five security headers with their exact values, and no CORS header.
fn check_headers(what: &str, headers: &HeaderMap) -> TestResult {
    for (name, expected) in SECURITY_HEADERS {
        let values: Vec<_> = headers.get_all(name).iter().collect();
        if values.len() != 1 || values.first().is_none_or(|value| *value != expected) {
            return Err(format!("{what}: {name} is {values:?}, expected {expected:?}").into());
        }
    }
    if let Some(name) = headers
        .keys()
        .find(|name| name.as_str().starts_with("access-control-"))
    {
        return Err(format!("{what}: CORS header {name}").into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Host (§3①)

#[tokio::test(start_paused = true)]
async fn the_host_must_be_exactly_the_loopback_name_and_port() -> TestResult {
    let web = Web::start()?;
    let other = format!("127.0.0.1:{}", PORT + 1);
    let evil = format!("127.0.0.1.evil:{PORT}");
    let ipv6 = format!("[::1]:{PORT}");
    let upper = format!("LOCALHOST:{PORT}");
    let dotted = format!("localhost.:{PORT}");
    let zero = format!("127.0.0.1:0{PORT}");
    let spaced = format!("{HOST} ");
    for host in [
        other.as_str(),
        "127.0.0.1",
        evil.as_str(),
        ipv6.as_str(),
        upper.as_str(),
        dotted.as_str(),
        zero.as_str(),
        spaced.as_str(),
    ] {
        let response = web
            .send(request(
                "POST",
                "/api/v1/session/code",
                &[("host", host), ("x-meari-token", TOKEN)],
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{host:?}");
        assert_eq!(api_error(response).await?.error, ApiErrorCode::Forbidden);
    }

    let missing = web
        .send(request(
            "POST",
            "/api/v1/session/code",
            &[("x-meari-token", TOKEN)],
        )?)
        .await?;
    assert_eq!(missing.status(), StatusCode::FORBIDDEN, "no Host");
    let twice = web
        .send(request(
            "POST",
            "/api/v1/session/code",
            &[("host", HOST), ("host", HOST), ("x-meari-token", TOKEN)],
        )?)
        .await?;
    assert_eq!(twice.status(), StatusCode::FORBIDDEN, "two Host headers");

    // Only the Host header counts: not forwarding headers, not an absolute URI.
    let forwarded = web
        .send(request(
            "POST",
            "/api/v1/session/code",
            &[
                ("host", "evil.example:80"),
                ("x-forwarded-host", HOST),
                ("forwarded", "host=127.0.0.1:47123"),
                ("x-meari-token", TOKEN),
            ],
        )?)
        .await?;
    assert_eq!(forwarded.status(), StatusCode::FORBIDDEN);
    let absolute = web
        .send(request(
            "POST",
            &format!("http://{HOST}/api/v1/session/code"),
            &[("host", "evil.example"), ("x-meari-token", TOKEN)],
        )?)
        .await?;
    assert_eq!(absolute.status(), StatusCode::FORBIDDEN);

    let localhost = format!("localhost:{PORT}");
    for host in [HOST, localhost.as_str()] {
        let response = web
            .send(request(
                "POST",
                "/api/v1/session/code",
                &[("host", host), ("x-meari-token", TOKEN)],
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "{host}");
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_wrong_host_is_refused_before_anything_else_on_every_path() -> TestResult {
    let web = Web::start()?;
    let evil = [("host", "evil.example:47123")];

    let no_token = web
        .send(request("POST", "/api/v1/session/code", &evil)?)
        .await?;
    assert_eq!(no_token.status(), StatusCode::FORBIDDEN, "403 before 401");
    let asset = web
        .send(request("GET", "/assets/htmx.min.js", &evil)?)
        .await?;
    assert_eq!(asset.status(), StatusCode::FORBIDDEN);
    let page = web.send(request("GET", "/", &evil)?).await?;
    assert_eq!(page.status(), StatusCode::FORBIDDEN);

    // A login through a rebound name does not use up the code.
    let code = web.code().await?;
    let rebound = web
        .send(request("GET", &format!("/login?code={code}"), &evil)?)
        .await?;
    assert_eq!(rebound.status(), StatusCode::FORBIDDEN);
    assert!(set_cookies(rebound.headers()).is_empty(), "no cookie");
    let login = web
        .send(request(
            "GET",
            &format!("/login?code={code}"),
            &[("host", HOST)],
        )?)
        .await?;
    assert_eq!(login.status(), StatusCode::SEE_OTHER);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The API token (§3②)

#[tokio::test(start_paused = true)]
async fn the_api_takes_only_the_exact_token_header() -> TestResult {
    let web = Web::start()?;
    let id = web.login().await?;
    let prefix: String = TOKEN.chars().take(63).collect();
    let longer = format!("{TOKEN}0");
    let upper = TOKEN.to_uppercase();
    let wrong: String = "1".chars().chain(TOKEN.chars().skip(1)).collect();
    let cookie = format!("{COOKIE}={id}");
    let attempts: Vec<Case<'_>> = vec![
        ("no token", vec![("host", HOST)]),
        (
            "wrong",
            vec![("host", HOST), ("x-meari-token", wrong.as_str())],
        ),
        (
            "prefix",
            vec![("host", HOST), ("x-meari-token", prefix.as_str())],
        ),
        (
            "longer",
            vec![("host", HOST), ("x-meari-token", longer.as_str())],
        ),
        (
            "upper case",
            vec![("host", HOST), ("x-meari-token", upper.as_str())],
        ),
        (
            "session cookie",
            vec![("host", HOST), ("cookie", cookie.as_str())],
        ),
    ];
    for (what, headers) in attempts {
        let response = web
            .send(request("POST", "/api/v1/session/code", &headers)?)
            .await?;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{what}");
        let body = text(response).await?;
        assert!(
            !body.contains(&wrong) && !body.contains(&prefix) && !body.contains(&id),
            "{what}: the body echoes a secret: {body}"
        );
        let error: meari_core::api::ApiError = serde_json::from_str(&body)?;
        assert_eq!(error.error, ApiErrorCode::Unauthorized, "{what}");
        assert_eq!(error.replaced_by, None);
    }

    let query = web
        .send(request(
            "POST",
            &format!("/api/v1/session/code?token={TOKEN}"),
            &[("host", HOST)],
        )?)
        .await?;
    assert_eq!(
        query.status(),
        StatusCode::UNAUTHORIZED,
        "query token ignored"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn without_the_token_no_path_or_method_is_revealed() -> TestResult {
    let web = Web::start()?;
    for (method, path) in [
        ("GET", "/api/v1/no-such-path"),
        ("GET", "/api/v1/shutdown"),
        ("DELETE", "/api/v1/session/code"),
        ("POST", "/api/v1/shutdown"),
    ] {
        let response = web.send(request(method, path, &[("host", HOST)])?).await?;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
    }
    assert!(
        !web.shutdown.is_cancelled(),
        "no shutdown without the token"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn with_the_token_unknown_paths_and_methods_get_json_errors() -> TestResult {
    let web = Web::start()?;
    let missing = web
        .send(request("GET", "/api/v1/no-such-path", &api())?)
        .await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    let error = api_error(missing).await?;
    assert_eq!(error.error, ApiErrorCode::NotFound);
    assert_eq!(error.replaced_by, None);

    for path in ["/api/v1/session/code", "/api/v1/shutdown"] {
        let response = web.send(request("GET", path, &api())?).await?;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
        assert_eq!(
            api_error(response).await?.error,
            ApiErrorCode::MethodNotAllowed
        );
    }
    assert!(!web.shutdown.is_cancelled());
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Login codes and sessions (§3⑤, §8①)

#[tokio::test(start_paused = true)]
async fn a_code_logs_in_once_with_a_strict_session_cookie() -> TestResult {
    let web = Web::start()?;
    let localhost = format!("localhost:{PORT}");
    let response = web
        .send(request(
            "POST",
            "/api/v1/session/code",
            &[("host", localhost.as_str()), ("x-meari-token", TOKEN)],
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let issued: SessionCodeResponse = json(response).await?;
    assert!(is_lower_hex_64(&issued.code), "{:?}", issued.code);
    assert_eq!(
        issued.login_url,
        format!("http://127.0.0.1:{PORT}/login?code={}", issued.code),
        "always 127.0.0.1, whatever Host the client used"
    );
    assert_eq!(issued.expires_in_secs, 60);

    let login = web
        .send(request(
            "GET",
            &format!("/login?code={}", issued.code),
            &[("host", HOST)],
        )?)
        .await?;
    assert_eq!(login.status(), StatusCode::SEE_OTHER);
    assert_eq!(header_value(login.headers(), "location"), Some("/"));
    check_headers("login", login.headers())?;
    let cookies = set_cookies(login.headers());
    assert_eq!(cookies.len(), 1, "{cookies:?}");
    let cookie = &cookies[0];
    let id = session_id(login.headers()).ok_or("no session id")?;
    assert!(is_lower_hex_64(&id), "{cookie}");
    assert_ne!(id, issued.code, "the session id is not the code");
    let attributes: Vec<String> = cookie
        .split(';')
        .skip(1)
        .map(|part| part.trim().to_ascii_lowercase())
        .collect();
    for wanted in ["httponly", "samesite=strict", "path=/"] {
        assert!(attributes.iter().any(|part| part == wanted), "{cookie}");
    }
    for unwanted in ["max-age", "expires", "domain", "secure"] {
        assert!(
            !attributes.iter().any(|part| part.starts_with(unwanted)),
            "{cookie}"
        );
    }
    assert_eq!(web.home(&id).await?, StatusCode::OK);

    let again = web
        .send(request(
            "GET",
            &format!("/login?code={}", issued.code),
            &[("host", HOST)],
        )?)
        .await?;
    assert_eq!(again.status(), StatusCode::FORBIDDEN, "a code works once");
    assert!(set_cookies(again.headers()).is_empty(), "no cookie");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn failed_logins_get_a_403_page_and_no_cookie() -> TestResult {
    let web = Web::start()?;
    let fresh = web.code().await?;
    advance(Duration::from_secs(59)).await;
    let stale = web.code().await?;
    let used = web.code().await?;
    let first = web
        .send(request(
            "GET",
            &format!("/login?code={used}"),
            &[("host", HOST)],
        )?)
        .await?;
    assert_eq!(first.status(), StatusCode::SEE_OTHER);
    let ok = web
        .send(request(
            "GET",
            &format!("/login?code={fresh}"),
            &[("host", HOST)],
        )?)
        .await?;
    assert_eq!(ok.status(), StatusCode::SEE_OTHER, "59 s old still works");

    advance(Duration::from_secs(61)).await;
    let unknown = "f".repeat(64);
    for uri in [
        "/login".to_owned(),
        "/login?code=".to_owned(),
        format!("/login?code={unknown}"),
        format!("/login?code={used}"),
        format!("/login?code={stale}"),
        "/login?code=%ZZ".to_owned(),
        "/login?code=a&code=b".to_owned(),
    ] {
        let response = web.send(request("GET", &uri, &[("host", HOST)])?).await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{uri}");
        assert!(set_cookies(response.headers()).is_empty(), "{uri}");
        check_headers(&uri, response.headers())?;
        assert!(
            header_value(response.headers(), "content-type")
                .is_some_and(|value| value.starts_with("text/html")),
            "{uri}: an HTML page"
        );
        assert!(text(response).await?.contains("meari dashboard"), "{uri}");
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn other_methods_on_login_are_refused_without_using_the_code() -> TestResult {
    let web = Web::start()?;
    let code = web.code().await?;
    let uri = format!("/login?code={code}");
    for method in ["HEAD", "POST"] {
        let response = web.send(request(method, &uri, &[("host", HOST)])?).await?;
        assert_eq!(
            response.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "{method}"
        );
        assert!(
            set_cookies(response.headers()).is_empty(),
            "{method}: no cookie"
        );
    }
    let login = web.send(request("GET", &uri, &[("host", HOST)])?).await?;
    assert_eq!(
        login.status(),
        StatusCode::SEE_OTHER,
        "the code is still unused"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_login_never_adopts_a_session_id_the_browser_sent() -> TestResult {
    let web = Web::start()?;
    let planted = "e".repeat(64);
    let code = web.code().await?;
    let login = web
        .send(request(
            "GET",
            &format!("/login?code={code}"),
            &[("host", HOST), ("cookie", &format!("{COOKIE}={planted}"))],
        )?)
        .await?;
    assert_eq!(login.status(), StatusCode::SEE_OTHER);
    let id = session_id(login.headers()).ok_or("no session id")?;
    assert_ne!(id, planted);
    assert_eq!(web.home(&planted).await?, StatusCode::UNAUTHORIZED);
    assert_eq!(web.home(&id).await?, StatusCode::OK);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn the_seventeenth_code_drops_the_oldest() -> TestResult {
    let web = Web::start()?;
    let mut codes = Vec::new();
    for _ in 0..17 {
        codes.push(web.code().await?);
    }
    let first = web
        .send(request(
            "GET",
            &format!("/login?code={}", codes[0]),
            &[("host", HOST)],
        )?)
        .await?;
    assert_eq!(
        first.status(),
        StatusCode::FORBIDDEN,
        "the oldest code is gone"
    );
    for (number, code) in codes.iter().enumerate().skip(1) {
        let response = web
            .send(request(
                "GET",
                &format!("/login?code={code}"),
                &[("host", HOST)],
            )?)
            .await?;
        assert_eq!(
            response.status(),
            StatusCode::SEE_OTHER,
            "code {}",
            number + 1
        );
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn the_seventeenth_session_drops_the_least_recently_used() -> TestResult {
    let web = Web::start()?;
    let mut sessions = Vec::new();
    for _ in 0..16 {
        sessions.push(web.login().await?);
    }
    // Session 1 is the oldest but was used last; session 2 is the least recently used.
    assert_eq!(web.home(&sessions[0]).await?, StatusCode::OK);
    let seventeenth = web.login().await?;

    assert_eq!(web.home(&sessions[1]).await?, StatusCode::UNAUTHORIZED);
    assert_eq!(web.home(&sessions[0]).await?, StatusCode::OK);
    assert_eq!(web.home(&sessions[2]).await?, StatusCode::OK);
    assert_eq!(web.home(&seventeenth).await?, StatusCode::OK);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn sessions_expire_after_thirty_idle_minutes_and_after_twelve_hours() -> TestResult {
    let web = Web::start()?;
    let idle = web.login().await?;

    for _ in 0..3 {
        advance(minutes(29)).await;
        assert_eq!(web.home(&idle).await?, StatusCode::OK);
    }
    advance(minutes(30)).await;
    assert_eq!(
        web.home(&idle).await?,
        StatusCode::UNAUTHORIZED,
        "30 idle minutes"
    );

    // A session used every 29 minutes still ends twelve hours after its login.
    let busy = web.login().await?;
    for step in 1..=24 {
        advance(minutes(29)).await;
        assert_eq!(web.home(&busy).await?, StatusCode::OK, "step {step}");
    }
    advance(minutes(29)).await;
    assert_eq!(
        web.home(&busy).await?,
        StatusCode::UNAUTHORIZED,
        "twelve hours after login"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Screens: the session and screen writes (§3③)

#[tokio::test(start_paused = true)]
async fn screens_without_a_session_get_the_login_notice() -> TestResult {
    let web = Web::start()?;
    let page = web.send(request("GET", "/", &[("host", HOST)])?).await?;
    assert_eq!(page.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(header_value(page.headers(), "hx-refresh"), None);
    check_headers("login notice", page.headers())?;
    assert!(text(page).await?.contains("meari dashboard"));

    let fragment = web
        .send(request(
            "GET",
            "/",
            &[("host", HOST), ("hx-request", "true")],
        )?)
        .await?;
    assert_eq!(fragment.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(header_value(fragment.headers(), "hx-refresh"), Some("true"));

    let unknown = web
        .send(request("GET", "/no-such-page", &[("host", HOST)])?)
        .await?;
    assert_eq!(
        unknown.status(),
        StatusCode::UNAUTHORIZED,
        "the session comes before the path"
    );
    let logout = web
        .send(request("GET", "/logout", &[("host", HOST)])?)
        .await?;
    assert_eq!(logout.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn the_session_cookie_is_found_among_others_and_only_under_this_port() -> TestResult {
    let web = Web::start()?;
    let id = web.login().await?;
    let junk = "0".repeat(64);
    let other_port = format!("meari_session_{}={id}", PORT + 1);
    let mixed = format!("a=1; {COOKIE}={id}; b=2");
    let shadowed = format!("{COOKIE}={junk}; {COOKIE}={id}");
    for (cookie, expected) in [
        (other_port.as_str(), StatusCode::UNAUTHORIZED),
        (mixed.as_str(), StatusCode::OK),
        (shadowed.as_str(), StatusCode::OK),
    ] {
        let response = web
            .send(request("GET", "/", &[("host", HOST), ("cookie", cookie)])?)
            .await?;
        assert_eq!(response.status(), expected, "{cookie}");
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn screen_writes_need_hx_request_and_the_same_origin() -> TestResult {
    let web = Web::start()?;
    let id = web.login().await?;
    let cookie = format!("{COOKIE}={id}");
    let other_port = format!("http://127.0.0.1:{}", PORT + 1);
    let https = format!("https://{HOST}");
    let slash = format!("{ORIGIN}/");
    let localhost = format!("http://localhost:{PORT}");
    let base = [("host", HOST), ("cookie", cookie.as_str())];
    let refused: Vec<Case<'_>> = vec![
        ("no HX-Request", vec![("origin", ORIGIN)]),
        (
            "HX-Request false",
            vec![("hx-request", "false"), ("origin", ORIGIN)],
        ),
        ("no Origin", vec![("hx-request", "true")]),
        (
            "Origin null",
            vec![("hx-request", "true"), ("origin", "null")],
        ),
        (
            "other port",
            vec![("hx-request", "true"), ("origin", other_port.as_str())],
        ),
        (
            "https",
            vec![("hx-request", "true"), ("origin", https.as_str())],
        ),
        (
            "trailing slash",
            vec![("hx-request", "true"), ("origin", slash.as_str())],
        ),
        (
            "localhost origin",
            vec![("hx-request", "true"), ("origin", localhost.as_str())],
        ),
    ];
    for (what, extra) in refused {
        let mut headers = base.to_vec();
        headers.extend(extra);
        let response = web.send(request("POST", "/logout", &headers)?).await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{what}");
        check_headers(what, response.headers())?;
    }
    assert_eq!(web.home(&id).await?, StatusCode::OK, "still logged in");

    // The write checks come before the path.
    let mut no_origin = base.to_vec();
    no_origin.push(("hx-request", "true"));
    let response = web
        .send(request("POST", "/no-such-page", &no_origin)?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = web
        .send(request("POST", "/no-such-page", &write(&id))?)
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = web.send(request("GET", "/logout", &session(&id))?).await?;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    let response = web
        .send(request("GET", "/no-such-page", &session(&id))?)
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn logging_out_ends_only_that_session() -> TestResult {
    let web = Web::start()?;
    let first = web.login().await?;
    let second = web.login().await?;

    let response = web
        .send(request("POST", "/logout", &write(&first))?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header_value(response.headers(), "hx-redirect"), Some("/"));
    let cookies = set_cookies(response.headers());
    assert!(
        cookies
            .iter()
            .any(|cookie| cookie.starts_with(&format!("{COOKIE}="))
                && cookie.to_ascii_lowercase().contains("max-age=0")),
        "{cookies:?}"
    );
    check_headers("logout", response.headers())?;

    assert_eq!(web.home(&first).await?, StatusCode::UNAUTHORIZED);
    assert_eq!(web.home(&second).await?, StatusCode::OK);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Response headers (§3④) and static files

#[tokio::test(start_paused = true)]
async fn every_kind_of_response_carries_the_security_headers_and_no_cors() -> TestResult {
    let web = Web::start()?;
    let id = web.login().await?;
    let samples = [
        (
            "Host 403",
            request("GET", "/", &[("host", "evil.example")])?,
        ),
        (
            "token 401",
            request("POST", "/api/v1/session/code", &[("host", HOST)])?,
        ),
        ("API 404", request("GET", "/api/v1/no-such-path", &api())?),
        ("API 405", request("GET", "/api/v1/shutdown", &api())?),
        ("code 200", request("POST", "/api/v1/session/code", &api())?),
        ("screen 200", request("GET", "/", &session(&id))?),
        (
            "screen 404",
            request("GET", "/no-such-page", &session(&id))?,
        ),
        (
            "asset 200",
            request("GET", "/assets/htmx.min.js", &[("host", HOST)])?,
        ),
        (
            "preflight",
            request(
                "OPTIONS",
                "/api/v1/session/code",
                &[
                    ("host", HOST),
                    ("origin", "http://evil.example"),
                    ("access-control-request-method", "POST"),
                    ("access-control-request-headers", "x-meari-token"),
                ],
            )?,
        ),
    ];
    for (what, sample) in samples {
        let response = web.send(sample).await?;
        check_headers(what, response.headers())?;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn only_the_embedded_htmx_is_served_from_assets() -> TestResult {
    let web = Web::start()?;
    let response = web
        .send(request("GET", "/assets/htmx.min.js", &[("host", HOST)])?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        header_value(response.headers(), "content-type")
            .is_some_and(|value| value.contains("javascript")),
        "{:?}",
        response.headers()
    );
    assert_eq!(bytes(response).await?, HTMX);

    for path in [
        "/assets/no-such-file.js",
        "/assets/../Cargo.toml",
        "/assets/..%2fCargo.toml",
        "/assets/htmx.LICENSE",
    ] {
        let response = web.send(request("GET", path, &[("host", HOST)])?).await?;
        assert_ne!(response.status(), StatusCode::OK, "{path}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Shutdown (§2①, §8②)

#[tokio::test(start_paused = true)]
async fn shutdown_is_accepted_and_later_writes_are_unavailable() -> TestResult {
    let web = Web::start()?;
    let id = web.login().await?;

    let response = web
        .send(request("POST", "/api/v1/shutdown", &api())?)
        .await?;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    check_headers("shutdown 202", response.headers())?;
    assert!(bytes(response).await?.is_empty(), "no body");
    assert!(web.shutdown.is_cancelled());
    let again = web
        .send(request("POST", "/api/v1/shutdown", &api())?)
        .await?;
    assert_eq!(again.status(), StatusCode::ACCEPTED, "already stopping");

    for (what, sample) in [
        ("code", request("POST", "/api/v1/session/code", &api())?),
        (
            "unknown API path",
            request("POST", "/api/v1/no-such-path", &api())?,
        ),
        ("logout", request("POST", "/logout", &write(&id))?),
    ] {
        let response = web.send(sample).await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{what}");
        check_headers(what, response.headers())?;
    }
    let error = api_error(
        web.send(request("POST", "/api/v1/session/code", &api())?)
            .await?,
    )
    .await?;
    assert_eq!(error.error, ApiErrorCode::Unavailable);

    // Authentication and the write checks still come first; reads still work.
    let no_token = web
        .send(request("POST", "/api/v1/session/code", &[("host", HOST)])?)
        .await?;
    assert_eq!(no_token.status(), StatusCode::UNAUTHORIZED);
    let evil = web
        .send(request(
            "POST",
            "/api/v1/session/code",
            &[("host", "evil.example"), ("x-meari-token", TOKEN)],
        )?)
        .await?;
    assert_eq!(evil.status(), StatusCode::FORBIDDEN);
    let mut no_origin = session(&id);
    no_origin.push(("hx-request", "true".to_owned()));
    let unchecked = web.send(request("POST", "/logout", &no_origin)?).await?;
    assert_eq!(unchecked.status(), StatusCode::FORBIDDEN);
    assert_eq!(web.home(&id).await?, StatusCode::OK);
    Ok(())
}
