//! Device pairing and challenge primitives
//!
//! Gateway access is controlled by `BEACON_API_KEY`, the listening address,
//! and sign-in tokens in cloud mode (see `api::auth`). This module holds the
//! pairing codes, signed challenges, and constant-time secret comparison those
//! paths use

use chrono::{DateTime, Duration, Utc};
use rand::Rng;
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// Pairing code length (digits only for easy entry)
const PAIRING_CODE_LENGTH: usize = 6;

/// Pairing code expiry in minutes
const PAIRING_CODE_EXPIRY_MINUTES: i64 = 10;

/// Nonce length in bytes
const NONCE_LENGTH: usize = 32;

/// Nonce expiry in seconds
const NONCE_EXPIRY_SECONDS: i64 = 60;

/// Pending device pairing request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingRequest {
    /// Unique request ID
    pub id: String,

    /// 6-digit pairing code
    pub code: String,

    /// Device ID requesting pairing (if known)
    pub device_id: Option<String>,

    /// Device name
    pub device_name: Option<String>,

    /// When the request was created
    pub created_at: DateTime<Utc>,

    /// When the code expires
    pub expires_at: DateTime<Utc>,
}

impl PairingRequest {
    /// Generate a new pairing request with a 6-digit code
    #[must_use]
    pub fn generate() -> Self {
        let code = generate_pairing_code(PAIRING_CODE_LENGTH);
        let now = Utc::now();
        let expires_at = now + Duration::minutes(PAIRING_CODE_EXPIRY_MINUTES);

        Self {
            id: uuid::Uuid::new_v4().to_string(),
            code,
            device_id: None,
            device_name: None,
            created_at: now,
            expires_at,
        }
    }

    /// Check if the pairing code has expired
    #[must_use]
    pub fn is_expired(&self) -> bool {
        Utc::now() > self.expires_at
    }

    /// Verify a provided code (timing-safe)
    #[must_use]
    pub fn verify_code(&self, provided: &str) -> bool {
        if self.is_expired() {
            return false;
        }
        secret_matches(provided, &self.code)
    }
}

/// Challenge for WebSocket authentication
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthChallenge {
    /// Random nonce to sign
    pub nonce: String,

    /// When the challenge was created
    pub created_at: DateTime<Utc>,

    /// When the challenge expires
    pub expires_at: DateTime<Utc>,
}

impl AuthChallenge {
    /// Generate a new authentication challenge
    #[must_use]
    pub fn generate() -> Self {
        let nonce = generate_nonce(NONCE_LENGTH);
        let now = Utc::now();
        let expires_at = now + Duration::seconds(NONCE_EXPIRY_SECONDS);

        Self {
            nonce,
            created_at: now,
            expires_at,
        }
    }

    /// Check if the challenge has expired
    #[must_use]
    pub fn is_expired(&self) -> bool {
        Utc::now() > self.expires_at
    }

    /// Get the payload to sign (nonce as bytes)
    #[must_use]
    pub fn payload(&self) -> Vec<u8> {
        self.nonce.as_bytes().to_vec()
    }
}

/// Verify a device signature against a challenge
///
/// # Errors
///
/// Returns error if verification fails
pub fn verify_device_signature(
    public_key: &str,
    challenge: &AuthChallenge,
    signature: &str,
) -> Result<bool> {
    if challenge.is_expired() {
        return Err(Error::Auth("challenge expired".to_string()));
    }

    crate::security::verify_signature(public_key, &challenge.payload(), signature)
}

/// Generate a random numeric pairing code
fn generate_pairing_code(length: usize) -> String {
    let mut rng = rand::thread_rng();
    (0..length)
        .map(|_| rng.gen_range(0..10).to_string())
        .collect()
}

/// Generate a random hex nonce
fn generate_nonce(length: usize) -> String {
    let mut rng = rand::thread_rng();
    let bytes: Vec<u8> = (0..length).map(|_| rng.r#gen()).collect();
    hex::encode(bytes)
}

/// Whether `provided` matches the secret `expected`, in constant time
///
/// Both sides are hashed first, so the comparison takes the same time
/// whatever their lengths and leaks nothing about where they differ. Use
/// it for every API key, token, webhook secret and signature check. An
/// empty `expected` secret matches nothing
#[must_use]
pub fn secret_matches(provided: &str, expected: &str) -> bool {
    use sha2::{Digest, Sha256};
    !expected.is_empty()
        && constant_time_eq(
            &Sha256::digest(provided.as_bytes()),
            &Sha256::digest(expected.as_bytes()),
        )
}

/// Constant-time byte comparison to prevent timing attacks (it returns
/// early on a length mismatch, so compare equal-length digests)
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }

    let mut result = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        result |= x ^ y;
    }
    result == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_match_only_when_identical() {
        assert!(secret_matches("test-api-key", "test-api-key"));
        for wrong in ["", "test-api-ke", "test-api-key!", "TEST-API-KEY", "x"] {
            assert!(!secret_matches(wrong, "test-api-key"), "{wrong:?}");
        }
        // An empty secret is never a secret
        assert!(!secret_matches("", ""));
        assert!(!secret_matches("anything", ""));
    }

    /// Fail on the plain comparisons the secret checks used before
    /// [`secret_matches`], so a new one cannot slip back in
    #[test]
    fn no_secret_is_compared_with_plain_equality() {
        // Built from pieces so this file does not match itself
        let shapes = [
            concat!("== ", "expected"),
            concat!("!= Some(", "expected"),
            concat!("== Some(", "expected"),
            concat!("api_key.as_deref() ", "=="),
            concat!("== ", "signature"),
            concat!("!= ", "signature"),
        ];
        let mut found = Vec::new();
        let mut dirs = vec![std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src"
        ))];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let source = std::fs::read_to_string(&path).unwrap();
                    for (number, line) in source.lines().enumerate() {
                        if shapes.iter().any(|shape| line.contains(shape)) {
                            found.push(format!("{}:{}", path.display(), number + 1));
                        }
                    }
                }
            }
        }
        assert!(found.is_empty(), "use secret_matches: {found:?}");
    }

    #[test]
    fn test_pairing_code_generation() {
        let code = generate_pairing_code(6);
        assert_eq!(code.len(), 6);
        assert!(code.chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn test_pairing_request() {
        let request = PairingRequest::generate();
        assert_eq!(request.code.len(), PAIRING_CODE_LENGTH);
        assert!(!request.is_expired());
        assert!(request.verify_code(&request.code));
        assert!(!request.verify_code("000000"));
    }

    #[test]
    fn test_auth_challenge() {
        let challenge = AuthChallenge::generate();
        assert_eq!(challenge.nonce.len(), NONCE_LENGTH * 2); // Hex encoding
        assert!(!challenge.is_expired());
    }

    #[test]
    fn test_constant_time_eq() {
        assert!(constant_time_eq(b"hello", b"hello"));
        assert!(!constant_time_eq(b"hello", b"world"));
        assert!(!constant_time_eq(b"hello", b"hell"));
    }
}
