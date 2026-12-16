//! API tokens and cryptographically random login credentials.

use std::fmt::{self, Write as _};

const SECRET_BYTES: usize = 32;
const HEX_LENGTH: usize = SECRET_BYTES * 2;

/// A 32-byte API token encoded as lowercase hexadecimal.
#[derive(Clone)]
pub struct ApiToken(String);

/// An API token could not be parsed or generated.
#[derive(Debug)]
pub struct TokenError;

impl ApiToken {
    /// Parses a trimmed 64-character lowercase hexadecimal API token.
    pub fn parse(text: &str) -> Result<Self, TokenError> {
        let text = text.trim();
        if text.len() != HEX_LENGTH
            || !text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(TokenError);
        }
        Ok(Self(text.to_owned()))
    }

    /// Generates a new cryptographically random API token.
    pub fn generate() -> Result<Self, TokenError> {
        random_secret().map(Self)
    }

    /// Expose the token for use in a client request header.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Checks whether `candidate` matches this token in constant time.
    pub fn matches(&self, candidate: &[u8]) -> bool {
        same_secret(self.0.as_bytes(), candidate)
    }
}

/// Compares a secret with a candidate in time that depends only on their lengths, so a client
/// cannot learn how much of a guess was right. Tokens, login codes, and session ids use it.
pub(super) fn same_secret(secret: &[u8], candidate: &[u8]) -> bool {
    if secret.len() != candidate.len() {
        return false;
    }
    let mut difference = 0;
    for (&expected, &actual) in secret.iter().zip(candidate) {
        difference |= expected ^ actual;
    }
    difference == 0
}

impl fmt::Debug for ApiToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ApiToken(<redacted>)")
    }
}

impl fmt::Display for TokenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Could not parse or generate the API token.")
    }
}

impl std::error::Error for TokenError {}

pub(super) fn random_secret() -> Result<String, TokenError> {
    let mut bytes = [0; SECRET_BYTES];
    getrandom::fill(&mut bytes).map_err(|_| TokenError)?;

    let mut secret = String::with_capacity(HEX_LENGTH);
    for byte in bytes {
        write!(secret, "{byte:02x}").map_err(|_| TokenError)?;
    }
    Ok(secret)
}
