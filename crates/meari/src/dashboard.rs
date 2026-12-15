use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use meari_core::api::{SessionCodeResponse, TOKEN_HEADER};
use reqwest::StatusCode;

use crate::web::ApiToken;
use crate::{CommandResult, Host, discovery, output_error, state};

pub(super) async fn run(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    no_open: bool,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let state_dir = state::required_dir(host, state_dir)?;
    let daemon = tokio::task::spawn_blocking(move || discovery::read_daemon(&state_dir))
        .await
        .map_err(|error| format!("could not read daemon state: {error}"))??;
    let Some((port, token)) = daemon else {
        return Err("no daemon is running. Start it with meari daemon first".to_owned());
    };
    let session = request_session_code(port, &token).await?;
    let url = validate_login_url(port, session)?;

    if no_open {
        return writeln!(stdout, "{url}").map_err(|error| output_error(&error));
    }

    host.open_browser(url.clone()).await.map_err(|error| {
        format!("could not open the browser: {error}\nOpen this address within 60 seconds: {url}")
    })?;
    writeln!(
        stdout,
        "opened the dashboard in your browser\nif no browser opened, run: meari dashboard --no-open"
    )
    .map_err(|error| output_error(&error))
}

async fn request_session_code(port: u16, token: &ApiToken) -> CommandResult<SessionCodeResponse> {
    let client = discovery::http_client(Duration::from_secs(10))
        .map_err(|error| format!("could not build the dashboard HTTP client: {error}"))?;
    let header = discovery::token_header(token)?;

    let response = client
        .post(format!("http://127.0.0.1:{port}/api/v1/session/code"))
        .header(TOKEN_HEADER, header)
        .send()
        .await
        .map_err(|error| format!("could not request a dashboard login code: {error}"))?;
    if response.status() != StatusCode::OK {
        return Err(format!(
            "the daemon refused to issue a dashboard login code (HTTP {})",
            response.status().as_u16()
        ));
    }
    response
        .json()
        .await
        .map_err(|_| "could not read the dashboard login code response".to_owned())
}

fn validate_login_url(port: u16, session: SessionCodeResponse) -> CommandResult<String> {
    let code = session.code;
    if code.len() != 64
        || !code
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err("the daemon returned an invalid dashboard login code".to_owned());
    }
    if session.login_url != format!("http://127.0.0.1:{port}/login?code={code}") {
        return Err("the daemon returned an invalid dashboard login URL".to_owned());
    }
    Ok(session.login_url)
}
