//! Signed bearer tokens on webhook deliveries
//!
//! Microsoft's Bot Framework (Teams) and Google Chat put a JWT in the
//! `Authorization` header of every delivery, signed with a key they publish.
//! [`Verifier`] checks one against those keys, its issuer and its audience,
//! so a delivery nobody signed for this gateway is refused

use std::time::{Duration, Instant};

use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::Jwk};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::RwLock;

/// How long fetched keys are kept before they are fetched again
const KEYS_TTL: Duration = Duration::from_secs(6 * 3600);

/// The soonest keys are fetched again for a token whose key is unknown,
/// so unknown key ids cannot make the gateway fetch on every request
const REFETCH_AFTER: Duration = Duration::from_secs(300);

/// Clock skew allowed on `exp` and `nbf`, as the senders recommend
const LEEWAY_SECS: u64 = 300;

/// Where a sender publishes its signing keys
#[derive(Debug, Clone)]
pub enum KeySource {
    /// An `OpenID` metadata document whose `jwks_uri` lists the keys
    Metadata(String),
    /// A JWK set
    Jwks(String),
}

/// Why a delivery's token was refused, for the log line
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// No `Authorization: Bearer` header
    Missing,
    /// The token is malformed, unsigned by a known key, expired, or for
    /// another issuer or audience
    Invalid(String),
}

impl Refusal {
    /// The status to answer the delivery with
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        StatusCode::UNAUTHORIZED
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("no bearer token"),
            Self::Invalid(reason) => f.write_str(reason),
        }
    }
}

struct Cached {
    keys: Vec<(String, DecodingKey)>,
    fetched_at: Instant,
}

/// Checks the bearer token on a delivery from one sender
pub struct Verifier {
    source: KeySource,
    issuers: Vec<String>,
    audience: String,
    client: reqwest::Client,
    cache: RwLock<Option<Cached>>,
}

impl std::fmt::Debug for Verifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Verifier")
            .field("source", &self.source)
            .field("issuers", &self.issuers)
            .field("audience", &self.audience)
            .finish_non_exhaustive()
    }
}

/// A JWK set, read key by key so one key of an unknown type does not
/// spoil the rest
#[derive(Deserialize)]
struct RawJwkSet {
    keys: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct Metadata {
    jwks_uri: String,
}

impl Verifier {
    /// A verifier for tokens from `issuers` meant for `audience`, signed
    /// with a key from `source`
    #[must_use]
    pub fn new(source: KeySource, issuers: &[&str], audience: &str) -> Self {
        Self {
            source,
            issuers: issuers.iter().map(|issuer| (*issuer).to_string()).collect(),
            audience: audience.to_string(),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap_or_default(),
            cache: RwLock::new(None),
        }
    }

    /// The audience tokens must name
    #[must_use]
    pub fn audience(&self) -> &str {
        &self.audience
    }

    /// Check the bearer token in `headers` and return its claims
    ///
    /// Only RS256 tokens with a key id are accepted, the algorithm both
    /// senders sign with, so a token cannot pick a weaker one
    ///
    /// # Errors
    ///
    /// Returns why the token was refused
    pub async fn verify<C: DeserializeOwned>(&self, headers: &HeaderMap) -> Result<C, Refusal> {
        let token = bearer(headers).ok_or(Refusal::Missing)?;
        let header =
            decode_header(token).map_err(|e| Refusal::Invalid(format!("bad header: {e}")))?;
        if header.alg != Algorithm::RS256 {
            return Err(Refusal::Invalid(format!("algorithm {:?}", header.alg)));
        }
        let kid = header
            .kid
            .ok_or_else(|| Refusal::Invalid("no key id".to_string()))?;
        let key = self.key(&kid).await?;

        let mut validation = Validation::new(Algorithm::RS256);
        validation.leeway = LEEWAY_SECS;
        validation.set_issuer(&self.issuers);
        validation.set_audience(&[&self.audience]);
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        decode::<C>(token, &key, &validation)
            .map(|data| data.claims)
            .map_err(|e| Refusal::Invalid(e.to_string()))
    }

    /// The key with id `kid`, fetching the keys when they are stale, or when
    /// the id is unknown and they were not fetched in the last few minutes
    async fn key(&self, kid: &str) -> Result<DecodingKey, Refusal> {
        let refetch = {
            let cache = self.cache.read().await;
            match cache.as_ref() {
                Some(cached) => {
                    let age = cached.fetched_at.elapsed();
                    if age < KEYS_TTL
                        && let Some(key) = find(&cached.keys, kid)
                    {
                        return Ok(key);
                    }
                    age >= KEYS_TTL || age >= REFETCH_AFTER
                }
                None => true,
            }
        };
        if refetch {
            let keys = self
                .fetch()
                .await
                .map_err(|e| Refusal::Invalid(format!("keys unavailable: {e}")))?;
            let key = find(&keys, kid);
            *self.cache.write().await = Some(Cached {
                keys,
                fetched_at: Instant::now(),
            });
            if let Some(key) = key {
                return Ok(key);
            }
        }
        Err(Refusal::Invalid(format!("unknown key id {kid}")))
    }

    async fn fetch(&self) -> Result<Vec<(String, DecodingKey)>, reqwest::Error> {
        let jwks_uri = match &self.source {
            KeySource::Jwks(uri) => uri.clone(),
            KeySource::Metadata(uri) => {
                self.client
                    .get(uri)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Metadata>()
                    .await?
                    .jwks_uri
            }
        };
        let set: RawJwkSet = self
            .client
            .get(&jwks_uri)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(set
            .keys
            .into_iter()
            .filter_map(|value| serde_json::from_value::<Jwk>(value).ok())
            .filter_map(|jwk| {
                let kid = jwk.common.key_id.clone()?;
                DecodingKey::from_jwk(&jwk).ok().map(|key| (kid, key))
            })
            .collect())
    }
}

fn find(keys: &[(String, DecodingKey)], kid: &str) -> Option<DecodingKey> {
    keys.iter()
        .find(|(id, _)| id == kid)
        .map(|(_, key)| key.clone())
}

/// The token in an `Authorization: Bearer` header
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

#[cfg(test)]
pub mod test_keys {
    //! An RSA key made once per test run, so no private key is checked in
    // Test helpers panic only when the test setup itself is broken
    #![allow(clippy::missing_panics_doc)]

    use std::sync::OnceLock;
    use std::time::Instant;

    use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header};

    use super::{Cached, KeySource, Verifier};

    /// The key id tests sign with
    pub const KID: &str = "test-key";

    struct Pair {
        encoding: EncodingKey,
        decoding: DecodingKey,
        other: EncodingKey,
    }

    fn pair() -> &'static Pair {
        static PAIR: OnceLock<Pair> = OnceLock::new();
        PAIR.get_or_init(|| {
            let rsa = openssl::rsa::Rsa::generate(2048).unwrap();
            let other = openssl::rsa::Rsa::generate(2048).unwrap();
            Pair {
                encoding: EncodingKey::from_rsa_pem(&rsa.private_key_to_pem().unwrap()).unwrap(),
                decoding: DecodingKey::from_rsa_pem(&rsa.public_key_to_pem().unwrap()).unwrap(),
                other: EncodingKey::from_rsa_pem(&other.private_key_to_pem().unwrap()).unwrap(),
            }
        })
    }

    /// Seconds since the epoch, `offset` from now
    #[must_use]
    pub fn at(offset: i64) -> i64 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        i64::try_from(now).unwrap() + offset
    }

    /// `claims` signed with the test key
    #[must_use]
    pub fn sign(claims: &serde_json::Value) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(KID.to_string());
        jsonwebtoken::encode(&header, claims, &pair().encoding).unwrap()
    }

    /// `claims` signed with a key the verifier does not know, under the
    /// test key's id
    #[must_use]
    pub fn sign_with_another_key(claims: &serde_json::Value) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(KID.to_string());
        jsonwebtoken::encode(&header, claims, &pair().other).unwrap()
    }

    impl Verifier {
        /// A verifier that already holds the test key, so tests never fetch
        #[must_use]
        pub fn with_test_key(issuers: &[&str], audience: &str) -> Self {
            let verifier = Self::new(
                KeySource::Jwks("http://127.0.0.1:9/keys".to_string()),
                issuers,
                audience,
            );
            Self {
                cache: tokio::sync::RwLock::new(Some(Cached {
                    keys: vec![(KID.to_string(), pair().decoding.clone())],
                    fetched_at: Instant::now(),
                })),
                ..verifier
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_keys::{at, sign, sign_with_another_key};
    use super::*;

    const ISSUER: &str = "https://issuer.example.com";
    const AUDIENCE: &str = "app-id";

    fn headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        headers
    }

    fn claims(iss: &str, aud: &str, exp: i64) -> serde_json::Value {
        serde_json::json!({ "iss": iss, "aud": aud, "exp": exp, "sub": "sender" })
    }

    async fn check(token: &str) -> Result<serde_json::Value, Refusal> {
        Verifier::with_test_key(&[ISSUER], AUDIENCE)
            .verify(&headers(token))
            .await
    }

    #[tokio::test]
    async fn takes_a_token_signed_for_this_audience() {
        let claims = check(&sign(&claims(ISSUER, AUDIENCE, at(600))))
            .await
            .unwrap();
        assert_eq!(claims["sub"], "sender");
    }

    #[tokio::test]
    async fn refuses_other_issuers_audiences_and_expired_tokens() {
        for token in [
            sign(&claims("https://other.example.com", AUDIENCE, at(600))),
            sign(&claims(ISSUER, "another-app", at(600))),
            sign(&claims(ISSUER, AUDIENCE, at(-3600))),
        ] {
            assert!(matches!(check(&token).await, Err(Refusal::Invalid(_))));
        }
    }

    #[tokio::test]
    async fn refuses_a_token_signed_with_another_key() {
        let token = sign_with_another_key(&claims(ISSUER, AUDIENCE, at(600)));
        assert!(matches!(check(&token).await, Err(Refusal::Invalid(_))));
    }

    #[tokio::test]
    async fn refuses_a_token_that_picks_another_algorithm() {
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(Algorithm::HS256),
            &claims(ISSUER, AUDIENCE, at(600)),
            &jsonwebtoken::EncodingKey::from_secret(b"guess"),
        )
        .unwrap();
        assert!(matches!(check(&token).await, Err(Refusal::Invalid(_))));
    }

    #[tokio::test]
    async fn refuses_a_delivery_without_a_bearer_token() {
        let verifier = Verifier::with_test_key(&[ISSUER], AUDIENCE);
        let missing = verifier
            .verify::<serde_json::Value>(&HeaderMap::new())
            .await;
        assert_eq!(missing.unwrap_err(), Refusal::Missing);

        let mut basic = HeaderMap::new();
        basic.insert(AUTHORIZATION, "Basic abc".parse().unwrap());
        let basic = verifier.verify::<serde_json::Value>(&basic).await;
        assert_eq!(basic.unwrap_err(), Refusal::Missing);
    }
}
