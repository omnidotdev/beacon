//! Signed webhook deliveries
//!
//! Vortex signs each delivery with a hex HMAC-SHA256 of the raw body under a
//! secret the receiver shares. Every webhook that can change data or run work
//! checks it, and refuses everything when its secret is not configured

use axum::http::{HeaderMap, StatusCode};
use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// Whether `signature` (hex) is the HMAC of `body` under `secret`, compared in
/// constant time
#[must_use]
pub fn signature_valid(body: &[u8], signature: &str, secret: &str) -> bool {
    let Ok(signature) = hex::decode(signature) else {
        return false;
    };
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&signature).is_ok()
}

/// Check a delivery's signature in `header`. A missing secret refuses every
/// delivery (fail closed); a missing or wrong signature is unauthorized
///
/// # Errors
///
/// Returns the status and reason to answer a refused delivery with
pub fn verify(
    headers: &HeaderMap,
    header: &str,
    body: &[u8],
    secret: Option<&str>,
) -> Result<(), (StatusCode, &'static str)> {
    let Some(secret) = secret else {
        return Err((StatusCode::SERVICE_UNAVAILABLE, "webhook not configured"));
    };
    let signature = headers
        .get(header)
        .and_then(|v| v.to_str().ok())
        .ok_or((StatusCode::UNAUTHORIZED, "missing signature"))?;
    if signature_valid(body, signature, secret) {
        Ok(())
    } else {
        Err((StatusCode::UNAUTHORIZED, "invalid signature"))
    }
}

/// A webhook signing secret from the environment, empty read as unset
#[must_use]
pub fn secret_from_env(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signed(body: &str, secret: &str) -> HeaderMap {
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body.as_bytes());
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-vortex-signature",
            hex::encode(mac.finalize().into_bytes()).parse().unwrap(),
        );
        headers
    }

    #[test]
    fn takes_only_a_correct_signature_and_fails_closed_without_a_secret() {
        let body = r#"{"action":"agent_run"}"#;
        assert!(
            verify(
                &signed(body, "s"),
                "x-vortex-signature",
                body.as_bytes(),
                Some("s")
            )
            .is_ok()
        );
        assert_eq!(
            verify(
                &HeaderMap::new(),
                "x-vortex-signature",
                body.as_bytes(),
                Some("s")
            )
            .unwrap_err()
            .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            verify(
                &signed(body, "other"),
                "x-vortex-signature",
                body.as_bytes(),
                Some("s")
            )
            .unwrap_err()
            .0,
            StatusCode::UNAUTHORIZED
        );
        // A body changed after signing is refused
        assert_eq!(
            verify(&signed(body, "s"), "x-vortex-signature", b"{}", Some("s"))
                .unwrap_err()
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            verify(
                &signed(body, "s"),
                "x-vortex-signature",
                body.as_bytes(),
                None
            )
            .unwrap_err()
            .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
