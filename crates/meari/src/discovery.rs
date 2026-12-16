//! Client-side discovery and HTTP setup for the running daemon.

use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::Path;
use std::time::Duration;

use meari_core::api::{DISCOVERY_FILE, HttpDiscovery, TOKEN_FILE};
use meari_engine::lock::daemon_running;
use reqwest::Client;
use reqwest::header::HeaderValue;

use crate::CommandResult;
use crate::web::ApiToken;

/// Reads the daemon's discovery file if it is stable across a daemon lock check.
/// This performs blocking I/O and creates no files or directories.
pub fn discover(state_dir: &Path) -> io::Result<Option<HttpDiscovery>> {
    let path = state_dir.join(DISCOVERY_FILE);
    for _ in 0..3 {
        let Some(before) = read_discovery(&path)? else {
            return Ok(None);
        };
        if !daemon_running(state_dir)? {
            return Ok(None);
        }
        if read_discovery(&path)?.as_deref() == Some(before.as_slice()) {
            return serde_json::from_slice(&before)
                .map(Some)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error));
        }
    }
    Ok(None)
}

fn read_discovery(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        if file.metadata()?.permissions().mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "discovery file {} is writable by group or others; run chmod 600 {}",
                    path.display(),
                    path.display()
                ),
            ));
        }
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

pub(super) fn read_daemon(state_dir: &Path) -> CommandResult<Option<(u16, ApiToken)>> {
    let daemon = discover(state_dir).map_err(|error| {
        format!(
            "could not discover the daemon from {}: {error}",
            state_dir.join(DISCOVERY_FILE).display()
        )
    })?;
    let Some(daemon) = daemon else {
        return Ok(None);
    };

    let path = state_dir.join(TOKEN_FILE);
    let text = fs::read_to_string(&path).map_err(|error| {
        format!(
            "could not read the API token from {}: {error}",
            path.display()
        )
    })?;
    let token =
        ApiToken::parse(&text).map_err(|_| format!("invalid API token in {}", path.display()))?;
    Ok(Some((daemon.port, token)))
}

pub(super) fn running_daemon(state_dir: &Path) -> CommandResult<Option<(u16, ApiToken)>> {
    let daemon = read_daemon(state_dir)?;
    if daemon.is_none()
        && daemon_running(state_dir)
            .map_err(|error| format!("could not check daemon status: {error}"))?
    {
        return Err("the daemon is starting or stopping; try again".to_owned());
    }
    Ok(daemon)
}

pub(super) fn redact_token(message: &str, token: &ApiToken) -> String {
    let raw = token.expose();
    let mut redacted = message.replace(raw, "[redacted]");
    let lower = raw.to_ascii_lowercase();
    if lower != raw {
        redacted = redacted.replace(&lower, "[redacted]");
    }
    let upper = raw.to_ascii_uppercase();
    if upper != raw {
        redacted = redacted.replace(&upper, "[redacted]");
    }
    redacted
}

pub(super) fn http_client(timeout: Duration) -> Result<Client, reqwest::Error> {
    Client::builder()
        .no_proxy()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        // Sending the token again after a connection error requires fresh discovery.
        .retry(reqwest::retry::never())
        .build()
}

pub(super) fn token_header(token: &ApiToken) -> CommandResult<HeaderValue> {
    let mut header = HeaderValue::from_str(token.expose())
        .map_err(|_| "could not encode the API token header".to_owned())?;
    header.set_sensitive(true);
    Ok(header)
}
