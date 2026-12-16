//! Encrypted device pairing code (`meari-setup:v1:...`) encoding and decoding.

use std::fmt;
use std::num::NonZeroU32;

use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use aws_lc_rs::pbkdf2::{self, PBKDF2_HMAC_SHA256};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize as _, Zeroizing};

const BUNDLE_PREFIX: &str = "meari-setup:v1:";
const AAD: &[u8] = b"meari-setup:v1";
const VERSION: u8 = 1;
const ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const PASSPHRASE_CHARS: usize = 12;
const PBKDF2_ITERATIONS: NonZeroU32 = NonZeroU32::MIN.saturating_add(600_000 - 1);

const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
const KEY_LEN: usize = 32;
const MAX_BUNDLE_STR_LEN: usize = 4_096;
const MIN_BINARY_LEN: usize = 1 + SALT_LEN + NONCE_LEN + 2 + TAG_LEN;
const MAX_BINARY_LEN: usize = 3_072;

/// Uniform error returned for any pairing bundle format, passphrase, or authentication failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BundleError;

impl fmt::Display for BundleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("invalid pairing bundle or passphrase")
    }
}

impl std::error::Error for BundleError {}

/// Remote storage settings serialized inside an encrypted pairing bundle.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct BundlePayload {
    pub(crate) endpoint: String,
    pub(crate) bucket: String,
    pub(crate) region: String,
    pub(crate) access_key_id: String,
    pub(crate) secret_access_key: String,
}

impl fmt::Debug for BundlePayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BundlePayload")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("access_key_id", &"<redacted>")
            .field("secret_access_key", &"<redacted>")
            .finish()
    }
}

impl Drop for BundlePayload {
    fn drop(&mut self) {
        self.access_key_id.zeroize();
        self.secret_access_key.zeroize();
        self.endpoint.zeroize();
        self.bucket.zeroize();
        self.region.zeroize();
    }
}

/// Pre-validated pairing bundle components ready for `spawn_blocking` key derivation and decryption.
pub(crate) struct ParsedBundle {
    salt: [u8; SALT_LEN],
    nonce: [u8; NONCE_LEN],
    ciphertext_and_tag: Vec<u8>,
    passphrase: Zeroizing<String>,
}

impl fmt::Debug for ParsedBundle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ParsedBundle")
            .field("ciphertext_len", &self.ciphertext_and_tag.len())
            .finish_non_exhaustive()
    }
}

/// Generates a random 12-character confirmation key formatted as `XXXX-XXXX-XXXX` (60 bits of entropy).
pub(crate) fn generate_passphrase() -> Result<Zeroizing<String>, BundleError> {
    let mut random = Zeroizing::new([0_u8; PASSPHRASE_CHARS]);
    getrandom::fill(&mut *random).map_err(|_| BundleError)?;

    let mut out = Zeroizing::new(String::with_capacity(PASSPHRASE_CHARS + 2));
    for (idx, &byte) in random.iter().enumerate() {
        if idx > 0 && idx.is_multiple_of(4) {
            out.push('-');
        }
        let ch = ALPHABET.get(usize::from(byte & 0x1f)).ok_or(BundleError)?;
        out.push(char::from(*ch));
    }
    Ok(out)
}

/// Strips ASCII whitespace and hyphens, uppercases ASCII letters, and validates the 12-char 32-symbol key.
pub(crate) fn normalize_passphrase(input: &str) -> Result<Zeroizing<String>, BundleError> {
    let mut normalized = Zeroizing::new(String::with_capacity(PASSPHRASE_CHARS));
    for byte in input.bytes() {
        if byte.is_ascii_whitespace() || byte == b'-' {
            continue;
        }
        let upper = byte.to_ascii_uppercase();
        if !ALPHABET.contains(&upper) || normalized.len() >= PASSPHRASE_CHARS {
            return Err(BundleError);
        }
        normalized.push(char::from(upper));
    }
    if normalized.len() != PASSPHRASE_CHARS {
        return Err(BundleError);
    }
    Ok(normalized)
}

/// Encrypts `payload` into a `meari-setup:v1:<base64url_nopad>` pairing code using `passphrase`.
pub(crate) fn encrypt_bundle(
    payload: &BundlePayload,
    passphrase: &str,
) -> Result<String, BundleError> {
    let normalized = normalize_passphrase(passphrase)?;
    let mut salt = [0_u8; SALT_LEN];
    let mut nonce = [0_u8; NONCE_LEN];
    getrandom::fill(&mut salt).map_err(|_| BundleError)?;
    getrandom::fill(&mut nonce).map_err(|_| BundleError)?;

    let key = derive_key(&salt, &normalized);

    // Pre-allocate enough room for JSON plus the 16-byte GCM tag so sealing does not reallocate
    // and leave plaintext bytes in freed heap chunks.
    let estimated = 128_usize
        .saturating_add(payload.endpoint.len())
        .saturating_add(payload.bucket.len())
        .saturating_add(payload.region.len())
        .saturating_add(payload.access_key_id.len())
        .saturating_add(payload.secret_access_key.len())
        .saturating_add(TAG_LEN);
    let mut buf = Zeroizing::new(Vec::with_capacity(estimated.max(512)));
    serde_json::to_writer(&mut *buf, payload).map_err(|_| BundleError)?;

    let unbound = UnboundKey::new(&AES_256_GCM, &*key).map_err(|_| BundleError)?;
    let sealing_key = LessSafeKey::new(unbound);
    sealing_key
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(AAD),
            &mut *buf,
        )
        .map_err(|_| BundleError)?;

    let raw_len = 1_usize
        .saturating_add(SALT_LEN)
        .saturating_add(NONCE_LEN)
        .saturating_add(buf.len());
    if !(MIN_BINARY_LEN..=MAX_BINARY_LEN).contains(&raw_len) {
        return Err(BundleError);
    }

    let mut raw = Vec::with_capacity(raw_len);
    raw.push(VERSION);
    raw.extend_from_slice(&salt);
    raw.extend_from_slice(&nonce);
    raw.extend_from_slice(&buf);

    let mut out = String::with_capacity(BUNDLE_PREFIX.len() + (raw.len() * 4).div_ceil(3));
    out.push_str(BUNDLE_PREFIX);
    URL_SAFE_NO_PAD.encode_string(&raw, &mut out);
    if out.len() > MAX_BUNDLE_STR_LEN {
        return Err(BundleError);
    }
    Ok(out)
}

/// Fast synchronous pre-validation of bundle syntax, length, version, and passphrase before `spawn_blocking`.
pub(crate) fn parse_bundle_input(
    bundle_str: &str,
    passphrase_str: &str,
) -> Result<ParsedBundle, BundleError> {
    let trimmed = bundle_str.trim();
    if trimmed.len() > MAX_BUNDLE_STR_LEN {
        return Err(BundleError);
    }
    let encoded = trimmed.strip_prefix(BUNDLE_PREFIX).ok_or(BundleError)?;
    let raw = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| BundleError)?;
    if !(MIN_BINARY_LEN..=MAX_BINARY_LEN).contains(&raw.len()) {
        return Err(BundleError);
    }

    let (&version, rest) = raw.split_first().ok_or(BundleError)?;
    if version != VERSION {
        return Err(BundleError);
    }
    let (salt_slice, rest) = rest.split_at_checked(SALT_LEN).ok_or(BundleError)?;
    let (nonce_slice, ciphertext_and_tag) = rest.split_at_checked(NONCE_LEN).ok_or(BundleError)?;
    let salt: [u8; SALT_LEN] = salt_slice.try_into().map_err(|_| BundleError)?;
    let nonce: [u8; NONCE_LEN] = nonce_slice.try_into().map_err(|_| BundleError)?;
    let passphrase = normalize_passphrase(passphrase_str)?;

    Ok(ParsedBundle {
        salt,
        nonce,
        ciphertext_and_tag: ciphertext_and_tag.to_vec(),
        passphrase,
    })
}

/// Derives the key with PBKDF2-HMAC-SHA256, authenticates/decrypts AES-256-GCM, and parses the payload.
pub(crate) fn decrypt_bundle(mut parsed: ParsedBundle) -> Result<BundlePayload, BundleError> {
    let key = derive_key(&parsed.salt, &parsed.passphrase);
    let mut buf = Zeroizing::new(std::mem::take(&mut parsed.ciphertext_and_tag));

    let unbound = UnboundKey::new(&AES_256_GCM, &*key).map_err(|_| BundleError)?;
    let opening_key = LessSafeKey::new(unbound);
    let plaintext = opening_key
        .open_in_place(
            Nonce::assume_unique_for_key(parsed.nonce),
            Aad::from(AAD),
            &mut buf,
        )
        .map_err(|_| BundleError)?;

    serde_json::from_slice::<BundlePayload>(plaintext).map_err(|_| BundleError)
}

fn derive_key(salt: &[u8; SALT_LEN], normalized_passphrase: &str) -> Zeroizing<[u8; KEY_LEN]> {
    let mut key = Zeroizing::new([0_u8; KEY_LEN]);
    pbkdf2::derive(
        PBKDF2_HMAC_SHA256,
        PBKDF2_ITERATIONS,
        salt,
        normalized_passphrase.as_bytes(),
        &mut *key,
    );
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_payload() -> BundlePayload {
        BundlePayload {
            endpoint: "https://acct123.r2.cloudflarestorage.com".to_owned(),
            bucket: "meari-sync".to_owned(),
            region: "auto".to_owned(),
            access_key_id: "r2-access-key".to_owned(),
            secret_access_key: "r2-secret-value".to_owned(),
        }
    }

    #[test]
    fn passphrase_generation_and_normalization_work() {
        let generated = generate_passphrase().expect("generate passphrase");
        assert_eq!(generated.len(), 14);
        assert_eq!(generated.chars().filter(|&ch| ch == '-').count(), 2);

        let normalized = normalize_passphrase(&generated).expect("normalize generated");
        assert_eq!(normalized.len(), 12);
        assert!(normalized.bytes().all(|b| ALPHABET.contains(&b)));

        let messy = format!("  {}\t\n", generated.to_ascii_lowercase().replace('-', " "));
        let from_messy = normalize_passphrase(&messy).expect("normalize messy");
        assert_eq!(&*from_messy, &*normalized);

        for invalid in [
            "",
            "2345-6789-ABC",   // too short
            "2345-6789-ABCDE", // too long
            "01IO-2345-6789",  // excluded ambiguous chars 0, 1, I, O
            "2345-6789-한글",  // non-ASCII
            "2345_6789_ABCD",  // underscore is invalid
        ] {
            assert_eq!(normalize_passphrase(invalid), Err(BundleError), "{invalid}");
        }
    }

    #[test]
    fn encrypt_and_decrypt_roundtrip_with_messy_passphrase() {
        let payload = sample_payload();
        let passphrase = generate_passphrase().expect("passphrase");
        let bundle = encrypt_bundle(&payload, &passphrase).expect("encrypt");
        assert!(bundle.starts_with(BUNDLE_PREFIX));

        let messy = format!("  {}  ", passphrase.to_ascii_lowercase().replace('-', " "));
        let parsed = parse_bundle_input(&format!("  {bundle}\n"), &messy).expect("parse");
        let decrypted = decrypt_bundle(parsed).expect("decrypt");
        assert_eq!(decrypted, payload);

        let debug_str = format!("{decrypted:?}");
        assert!(!debug_str.contains(&payload.access_key_id));
        assert!(!debug_str.contains(&payload.secret_access_key));
    }

    #[test]
    fn rejects_single_bit_tampering_across_all_envelope_sections() {
        let payload = sample_payload();
        let passphrase = generate_passphrase().expect("passphrase");
        let bundle = encrypt_bundle(&payload, &passphrase).expect("encrypt");
        let raw = URL_SAFE_NO_PAD
            .decode(bundle.strip_prefix(BUNDLE_PREFIX).expect("prefix"))
            .expect("base64");

        // Flip one bit in version, salt, nonce, ciphertext, and tag.
        let last = raw.len() - 1;
        let mid_cipher = 1 + SALT_LEN + NONCE_LEN + 2;
        for offset in [0, 1, 1 + SALT_LEN, mid_cipher, last] {
            let mut mutated = raw.clone();
            mutated[offset] ^= 0x01;
            let encoded = format!("{BUNDLE_PREFIX}{}", URL_SAFE_NO_PAD.encode(&mutated));
            let res = parse_bundle_input(&encoded, &passphrase).and_then(decrypt_bundle);
            assert_eq!(res, Err(BundleError), "offset {offset} must fail");
        }
    }

    #[test]
    fn rejects_syntax_errors_and_unknown_json_fields() {
        let passphrase = generate_passphrase().expect("passphrase");
        let too_long = format!("{BUNDLE_PREFIX}{}", "A".repeat(4_100));
        assert!(matches!(
            parse_bundle_input(&too_long, &passphrase),
            Err(BundleError)
        ));
        assert!(matches!(
            parse_bundle_input("wrong-prefix:AAAA", &passphrase),
            Err(BundleError)
        ));
        assert!(matches!(
            parse_bundle_input("meari-setup:v1:!!!", &passphrase),
            Err(BundleError)
        ));
        let too_short = format!("{BUNDLE_PREFIX}{}", URL_SAFE_NO_PAD.encode([1_u8; 46]));
        assert!(matches!(
            parse_bundle_input(&too_short, &passphrase),
            Err(BundleError)
        ));

        // Craft an encrypted JSON payload with forbidden extra fields (`allow_http`, `device_name`).
        let salt = [7_u8; SALT_LEN];
        let nonce = [9_u8; NONCE_LEN];
        let normalized = normalize_passphrase(&passphrase).expect("norm");
        let key = derive_key(&salt, &normalized);
        let json_with_extra = serde_json::json!({
            "endpoint": "https://acct123.r2.cloudflarestorage.com",
            "bucket": "meari-sync",
            "region": "auto",
            "access_key_id": "k",
            "secret_access_key": "s",
            "allow_http": true,
            "device_name": "evil"
        })
        .to_string();
        let mut buf = json_with_extra.into_bytes();
        let sealing_key =
            LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &*key).expect("unbound key"));
        sealing_key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(AAD),
                &mut buf,
            )
            .expect("seal");
        let mut raw = Vec::new();
        raw.push(VERSION);
        raw.extend_from_slice(&salt);
        raw.extend_from_slice(&nonce);
        raw.extend_from_slice(&buf);
        let crafted = format!("{BUNDLE_PREFIX}{}", URL_SAFE_NO_PAD.encode(&raw));
        let parsed = parse_bundle_input(&crafted, &passphrase).expect("parse crafted");
        assert_eq!(decrypt_bundle(parsed), Err(BundleError));
    }
}
