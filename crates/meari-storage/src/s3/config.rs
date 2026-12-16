use std::fmt;
use std::time::Duration;

use meari_core::storage::StorageError;
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::{ClientOptions, RetryConfig};

use super::error::{Operation, map_error};

// Bound stalled connections while allowing large blobs to keep transferring.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const BLOB_READ_TIMEOUT: Duration = Duration::from_secs(60);
const MANIFEST_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Secret credential whose debug output never exposes its value.
pub struct SecretString(String);

impl SecretString {
    /// Wraps a raw secret value so it is redacted in `Debug` output.
    pub fn new(value: String) -> Self {
        Self(value)
    }

    /// Returns the underlying secret string slice.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretString(***)")
    }
}

/// Explicit connection settings for an S3-compatible bucket.
pub struct S3Config {
    /// Endpoint URL of the S3-compatible service (e.g. `https://...`).
    pub endpoint: String,
    /// Storage region name (e.g. `"auto"` or `"us-east-1"`).
    pub region: String,
    /// Target bucket name.
    pub bucket: String,
    /// Access key ID for request signing.
    pub access_key_id: String,
    /// Secret access key for request signing.
    pub secret_access_key: SecretString,
    /// Whether non-loopback `http://` endpoints are permitted.
    pub allow_http: bool,
}

impl fmt::Debug for S3Config {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("access_key_id", &"***")
            .field("secret_access_key", &self.secret_access_key)
            .field("allow_http", &self.allow_http)
            .finish()
    }
}

pub(super) fn build_clients(config: &S3Config) -> Result<(AmazonS3, AmazonS3), StorageError> {
    let allow_http = endpoint_allows_http(&config.endpoint, config.allow_http)?;
    let options = ClientOptions::new()
        .with_allow_http(allow_http)
        .with_connect_timeout(CONNECT_TIMEOUT);
    let blobs = build_client(
        config,
        options
            .clone()
            .with_timeout_disabled()
            .with_read_timeout(BLOB_READ_TIMEOUT),
        RetryConfig::default(),
    )?;
    let manifests = build_client(
        config,
        options.with_timeout(MANIFEST_REQUEST_TIMEOUT),
        RetryConfig {
            max_retries: 0,
            ..RetryConfig::default()
        },
    )?;
    Ok((blobs, manifests))
}

fn endpoint_allows_http(endpoint: &str, allow_http: bool) -> Result<bool, StorageError> {
    let invalid = || StorageError::Other("invalid or disallowed S3 endpoint".to_owned());
    let (scheme, remainder) = endpoint.split_once("://").ok_or_else(invalid)?;
    let authority = remainder
        .split(['/', '?', '#'])
        .next()
        .ok_or_else(invalid)?;
    if authority.is_empty()
        || authority.contains('@')
        || endpoint.contains('\\')
        || endpoint
            .chars()
            .any(|value| value.is_whitespace() || value.is_control())
    {
        return Err(invalid());
    }
    if scheme.eq_ignore_ascii_case("https") {
        return Ok(false);
    }
    if !scheme.eq_ignore_ascii_case("http") {
        return Err(invalid());
    }
    let loopback = ["127.0.0.1", "localhost", "[::1]"].iter().any(|host| {
        if authority.eq_ignore_ascii_case(host) {
            return true;
        }
        let Some((name, port)) = authority.rsplit_once(':') else {
            return false;
        };
        name.eq_ignore_ascii_case(host) && port.parse::<u16>().is_ok()
    });
    if loopback || allow_http {
        Ok(true)
    } else {
        Err(invalid())
    }
}

fn build_client(
    config: &S3Config,
    options: ClientOptions,
    retry: RetryConfig,
) -> Result<AmazonS3, StorageError> {
    AmazonS3Builder::new()
        .with_endpoint(&config.endpoint)
        .with_region(&config.region)
        .with_bucket_name(&config.bucket)
        .with_access_key_id(&config.access_key_id)
        .with_secret_access_key(config.secret_access_key.expose())
        .with_virtual_hosted_style_request(false)
        .with_client_options(options)
        .with_retry(retry)
        .build()
        .map_err(|error| map_error(error, Operation::Configure))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_never_enables_plain_http() {
        for allow in [false, true] {
            assert!(!endpoint_allows_http("https://storage.example.com", allow).expect("HTTPS"));
        }
    }

    #[test]
    fn loopback_http_is_allowed_without_opt_in() {
        for endpoint in [
            "http://127.0.0.1",
            "http://127.0.0.1:9000",
            "http://localhost",
            "http://LOCALHOST:9000/bucket",
            "http://[::1]",
            "http://[::1]:9000",
        ] {
            assert!(endpoint_allows_http(endpoint, false).expect(endpoint));
        }
    }

    #[test]
    fn remote_http_requires_opt_in() {
        for endpoint in [
            "http://storage.example.com",
            "http://localhost.example.com",
            "http://127.0.0.1.example.com:9000",
            "http://[::2]:9000",
        ] {
            assert!(matches!(
                endpoint_allows_http(endpoint, false),
                Err(StorageError::Other(_))
            ));
            assert!(endpoint_allows_http(endpoint, true).expect(endpoint));
        }
    }

    #[test]
    fn malformed_or_non_http_endpoints_are_refused() {
        for endpoint in [
            "ftp://storage.example.com",
            "storage.example.com",
            "http:///localhost",
            "http://localhost@storage.example.com",
            "http://localhost\\@storage.example.com",
            "http://localhost\n",
        ] {
            for allow in [false, true] {
                assert!(matches!(
                    endpoint_allows_http(endpoint, allow),
                    Err(StorageError::Other(_))
                ));
            }
        }
    }
}
