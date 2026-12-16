use std::fmt;
use std::fs;
use std::path::Path;

use meari_core::api::{SessionCodeResponse, TOKEN_FILE};

const HEX_LENGTH: usize = 64;

/// A 32-byte API token encoded as lowercase hexadecimal.
pub struct ApiToken(String);

/// Error returned when parsing a malformed [`ApiToken`].
#[derive(Debug)]
pub struct TokenError;

impl ApiToken {
    /// Parses a trimmed 64-character lowercase hexadecimal API token.
    pub fn parse(text: &str) -> Result<Self, TokenError> {
        let text = text.trim();
        if !is_lower_hex_secret(text) {
            return Err(TokenError);
        }
        Ok(Self(text.to_owned()))
    }

    /// Exposes the token for use in a client request header.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ApiToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ApiToken(<redacted>)")
    }
}

impl fmt::Display for TokenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("invalid API token")
    }
}

impl std::error::Error for TokenError {}

/// Reads and validates the daemon API token from `state_dir`.
pub fn read_token(state_dir: &Path) -> Result<ApiToken, String> {
    let path = state_dir.join(TOKEN_FILE);
    let text = fs::read_to_string(&path).map_err(|error| {
        format!(
            "could not read the API token from {}: {error}",
            path.display()
        )
    })?;
    ApiToken::parse(&text).map_err(|error| format!("{error} in {}", path.display()))
}

/// Validates that a session code response points to the local daemon login URL.
pub fn validate_login_url(port: u16, response: &SessionCodeResponse) -> Option<String> {
    let code = &response.code;
    if !is_lower_hex_secret(code) {
        return None;
    }
    let expected_url = format!("http://127.0.0.1:{port}/login?code={code}");
    (response.login_url == expected_url).then_some(expected_url)
}

fn is_lower_hex_secret(text: &str) -> bool {
    text.len() == HEX_LENGTH
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
