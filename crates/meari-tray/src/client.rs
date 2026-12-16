use std::path::Path;
use std::time::Duration;

use meari_core::api::{DaemonStatusResponse, SessionCodeResponse, TOKEN_HEADER};
use reqwest::blocking::{Client, Response};
use reqwest::header::HeaderValue;
use reqwest::{Method, StatusCode};

use crate::{discover, read_token, validate_login_url};

/// A blocking client shared by the tray's worker threads.
#[derive(Clone, Debug)]
pub struct DaemonClient {
    client: Client,
}

impl DaemonClient {
    /// Builds a blocking HTTP client configured for local daemon requests.
    pub fn new() -> Result<Self, String> {
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .http1_only()
            // A stale pooled connection could be retried below reqwest's retry policy.
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|error| format!("could not build the daemon HTTP client: {error}"))?;
        Ok(Self { client })
    }

    /// Fetches the current daemon status, returning `None` if unreachable.
    pub fn status(&self, state_dir: &Path) -> Option<DaemonStatusResponse> {
        let (_, response) = self
            .request(state_dir, Method::GET, "status", StatusCode::OK)
            .ok()?;
        response.json().ok()
    }

    /// Requests a one-time dashboard login URL from the running daemon.
    pub fn login_url(&self, state_dir: &Path) -> Result<String, String> {
        let (port, response) =
            self.request(state_dir, Method::POST, "session/code", StatusCode::OK)?;
        let session: SessionCodeResponse = response
            .json()
            .map_err(|_| "could not read the dashboard login code response".to_owned())?;
        validate_login_url(port, &session)
            .ok_or_else(|| "the daemon returned an invalid dashboard login address".to_owned())
    }

    /// Requests graceful shutdown of the running daemon.
    pub fn shutdown(&self, state_dir: &Path) -> Result<(), String> {
        self.request(state_dir, Method::POST, "shutdown", StatusCode::ACCEPTED)?;
        Ok(())
    }

    fn request(
        &self,
        state_dir: &Path,
        method: Method,
        endpoint: &str,
        expected_status: StatusCode,
    ) -> Result<(u16, Response), String> {
        let daemon = discover(state_dir)
            .map_err(|error| format!("could not discover the daemon: {error}"))?
            .ok_or_else(|| "no daemon is running".to_owned())?;
        let token = read_token(state_dir)?;
        let mut header = HeaderValue::from_str(token.expose())
            .map_err(|_| "could not encode the API token header".to_owned())?;
        header.set_sensitive(true);

        let port = daemon.port;
        let response = self
            .client
            .request(method, format!("http://127.0.0.1:{port}/api/v1/{endpoint}"))
            .header(TOKEN_HEADER, header)
            .send()
            .map_err(|_| format!("could not request {endpoint} from the daemon"))?;
        if response.status() != expected_status {
            return Err(format!(
                "the daemon refused the {endpoint} request (HTTP {})",
                response.status().as_u16()
            ));
        }
        Ok((port, response))
    }
}
