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
use tokio::sync::{Mutex, RwLock};

use crate::api::exposure::clip;

/// How long fetched keys are trusted before they are fetched again
const KEYS_TTL: Duration = Duration::from_secs(6 * 3600);

/// The soonest keys are fetched again for a token whose key id is unknown,
/// so unknown key ids cannot make the gateway fetch on every request
const REFETCH_AFTER: Duration = Duration::from_secs(300);

/// The soonest a failed or stale fetch is tried again
const RETRY_AFTER: Duration = Duration::from_secs(30);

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
    /// The token is malformed, unsigned by a known key, not yet valid,
    /// expired, or for another issuer or audience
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

/// A token that checked out
#[derive(Debug)]
pub struct Verified<C> {
    /// Its claims
    pub claims: C,
    /// The channels its signing key is endorsed for, when the sender lists
    /// them (Bot Framework does)
    pub endorsements: Option<Vec<String>>,
}

/// A published signing key
#[derive(Clone)]
struct Key {
    id: String,
    decoding: DecodingKey,
    endorsements: Option<Vec<String>>,
}

/// The keys last fetched, and when fetching was last tried
#[derive(Default)]
struct Keys {
    list: Vec<Key>,
    /// The last fetch that worked
    fetched_at: Option<Instant>,
    /// The last fetch tried, whether or not it worked
    tried_at: Option<Instant>,
    /// Whether the last fetch tried failed
    failed: bool,
}

/// How long keys are trusted and how soon they are fetched again
#[derive(Debug, Clone, Copy)]
struct Timing {
    ttl: Duration,
    refetch_after: Duration,
    retry_after: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            ttl: KEYS_TTL,
            refetch_after: REFETCH_AFTER,
            retry_after: RETRY_AFTER,
        }
    }
}

impl Keys {
    fn find(&self, kid: &str) -> Option<Key> {
        self.list.iter().find(|key| key.id == kid).cloned()
    }

    fn fresh(&self, kid: &str, timing: Timing) -> Option<Key> {
        let fresh = self.fetched_at.is_some_and(|at| at.elapsed() < timing.ttl);
        if fresh { self.find(kid) } else { None }
    }

    /// Whether to fetch now: never more than once per `retry_after`, and
    /// with fresh keys in hand only once per `refetch_after`, so a stream of
    /// unknown key ids cannot make the gateway fetch on every request, even
    /// before a fetch has worked
    fn may_fetch(&self, timing: Timing) -> bool {
        let Some(tried_at) = self.tried_at else {
            return true;
        };
        let stale = self.fetched_at.is_none_or(|at| at.elapsed() >= timing.ttl);
        let wait = if self.failed || stale {
            timing.retry_after
        } else {
            timing.refetch_after
        };
        tried_at.elapsed() >= wait
    }
}

/// Checks the bearer token on a delivery from one sender
pub struct Verifier {
    source: KeySource,
    issuers: Vec<String>,
    audience: String,
    client: reqwest::Client,
    keys: RwLock<Keys>,
    /// Held while fetching, so concurrent requests share one fetch
    fetching: Mutex<()>,
    timing: Timing,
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
            keys: RwLock::new(Keys::default()),
            fetching: Mutex::new(()),
            timing: Timing::default(),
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
    /// senders sign with, so a token cannot pick a weaker one. `exp` is
    /// required, and `nbf` is checked when present
    ///
    /// # Errors
    ///
    /// Returns why the token was refused
    pub async fn verify<C: DeserializeOwned>(
        &self,
        headers: &HeaderMap,
    ) -> Result<Verified<C>, Refusal> {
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
        validation.validate_nbf = true;
        validation.set_issuer(&self.issuers);
        validation.set_audience(&[&self.audience]);
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        let claims = decode::<C>(token, &key.decoding, &validation)
            .map_err(|e| Refusal::Invalid(e.to_string()))?
            .claims;
        Ok(Verified {
            claims,
            endorsements: key.endorsements,
        })
    }

    /// The key with id `kid`, fetching the keys when they are stale or the
    /// id is unknown, as often as [`Keys::may_fetch`] allows
    ///
    /// A failed fetch keeps the last good keys, so a sender's outage does
    /// not refuse deliveries signed with a key the gateway already has
    async fn key(&self, kid: &str) -> Result<Key, Refusal> {
        let fresh = self.keys.read().await.fresh(kid, self.timing);
        if let Some(key) = fresh {
            return Ok(key);
        }
        // A request whose key is already in hand, if stale, does not wait on
        // a fetch another request started. The rest wait for it, then use
        // what it got instead of fetching again
        let _fetching = if let Ok(guard) = self.fetching.try_lock() {
            guard
        } else {
            let known = self.keys.read().await.find(kid);
            if let Some(key) = known {
                return Ok(key);
            }
            self.fetching.lock().await
        };
        let may_fetch = {
            let keys = self.keys.read().await;
            if let Some(key) = keys.fresh(kid, self.timing) {
                return Ok(key);
            }
            keys.may_fetch(self.timing)
        };
        if may_fetch {
            let fetched = self.fetch().await;
            let mut keys = self.keys.write().await;
            keys.tried_at = Some(Instant::now());
            match fetched {
                Ok(fetched) => {
                    keys.list = fetched;
                    keys.fetched_at = keys.tried_at;
                    keys.failed = false;
                }
                Err(e) => {
                    keys.failed = true;
                    tracing::warn!(
                        error = %e,
                        kept = keys.list.len(),
                        "fetching webhook signing keys failed, keeping the last good ones"
                    );
                }
            }
        }
        let keys = self.keys.read().await;
        keys.find(kid).ok_or_else(|| {
            if keys.list.is_empty() {
                Refusal::Invalid("signing keys unavailable".to_string())
            } else {
                Refusal::Invalid(format!("unknown key id {}", clip(kid)))
            }
        })
    }

    /// The sender's current keys. A set with no usable key counts as a
    /// failed fetch, so it never replaces the last good keys
    async fn fetch(&self) -> Result<Vec<Key>, String> {
        let list = self.fetch_set().await.map_err(|e| e.to_string())?;
        if list.is_empty() {
            return Err("the key set has no usable keys".to_string());
        }
        Ok(list)
    }

    async fn fetch_set(&self) -> Result<Vec<Key>, reqwest::Error> {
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
        Ok(set.keys.into_iter().filter_map(read_key).collect())
    }
}

/// A key from a JWK set entry, `None` when it has no id or cannot verify
fn read_key(value: serde_json::Value) -> Option<Key> {
    let endorsements = value.get("endorsements").and_then(|list| {
        list.as_array().map(|list| {
            list.iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
    });
    let jwk = serde_json::from_value::<Jwk>(value).ok()?;
    let id = jwk.common.key_id.clone()?;
    let key = DecodingKey::from_jwk(&jwk).ok()?;
    Some(Key {
        id,
        decoding: key,
        endorsements,
    })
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

    use base64::Engine;
    use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header};

    use super::{Key, KeySource, Keys, Verifier};

    /// The key id tests sign with
    pub const KID: &str = "test-key";

    /// The channel the test key is endorsed for, as Bot Framework keys are
    pub const ENDORSED: &str = "msteams";

    struct Pair {
        encoding: EncodingKey,
        decoding: DecodingKey,
        other: EncodingKey,
        n: String,
        e: String,
    }

    fn pair() -> &'static Pair {
        static PAIR: OnceLock<Pair> = OnceLock::new();
        PAIR.get_or_init(|| {
            let rsa = openssl::rsa::Rsa::generate(2048).unwrap();
            let other = openssl::rsa::Rsa::generate(2048).unwrap();
            let b64 =
                |bytes: Vec<u8>| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
            Pair {
                encoding: EncodingKey::from_rsa_pem(&rsa.private_key_to_pem().unwrap()).unwrap(),
                decoding: DecodingKey::from_rsa_pem(&rsa.public_key_to_pem().unwrap()).unwrap(),
                other: EncodingKey::from_rsa_pem(&other.private_key_to_pem().unwrap()).unwrap(),
                n: b64(rsa.n().to_vec()),
                e: b64(rsa.e().to_vec()),
            }
        })
    }

    /// The test key as a published JWK set
    #[must_use]
    pub fn jwk_set() -> serde_json::Value {
        let pair = pair();
        serde_json::json!({ "keys": [
            { "kty": "EC", "kid": "unusable", "crv": "P-999" },
            {
                "kty": "RSA", "use": "sig", "kid": KID, "n": pair.n, "e": pair.e,
                "endorsements": [ENDORSED],
            },
        ]})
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

    /// `claims` signed with the test key under the key id `kid`
    #[must_use]
    pub fn sign_as(claims: &serde_json::Value, kid: Option<&str>) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = kid.map(str::to_string);
        jsonwebtoken::encode(&header, claims, &pair().encoding).unwrap()
    }

    /// `claims` signed with the test key
    #[must_use]
    pub fn sign(claims: &serde_json::Value) -> String {
        sign_as(claims, Some(KID))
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
        /// A verifier that already holds the test key, endorsed for
        /// [`ENDORSED`], so tests never fetch
        #[must_use]
        pub fn with_test_key(issuers: &[&str], audience: &str) -> Self {
            let verifier = Self::new(
                KeySource::Jwks("http://127.0.0.1:9/keys".to_string()),
                issuers,
                audience,
            );
            let now = Some(Instant::now());
            Self {
                keys: tokio::sync::RwLock::new(Keys {
                    list: vec![Key {
                        id: KID.to_string(),
                        decoding: pair().decoding.clone(),
                        endorsements: Some(vec![ENDORSED.to_string()]),
                    }],
                    fetched_at: now,
                    tried_at: now,
                    failed: false,
                }),
                ..verifier
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    use super::test_keys::{at, jwk_set, sign, sign_as, sign_with_another_key};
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
            .map(|verified| verified.claims)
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
        let basic = verifier
            .verify::<serde_json::Value>(&basic)
            .await
            .map(|verified| verified.claims);
        assert_eq!(basic.unwrap_err(), Refusal::Missing);
    }

    #[tokio::test]
    async fn refuses_a_token_that_is_not_valid_yet() {
        let mut early = claims(ISSUER, AUDIENCE, at(7200));
        early["nbf"] = at(3600).into();
        assert!(matches!(
            check(&sign(&early)).await,
            Err(Refusal::Invalid(_))
        ));

        let mut started = claims(ISSUER, AUDIENCE, at(600));
        started["nbf"] = at(-60).into();
        assert!(check(&sign(&started)).await.is_ok());
    }

    #[tokio::test]
    async fn refuses_a_token_without_a_key_id_or_with_an_unknown_one() {
        let good = claims(ISSUER, AUDIENCE, at(600));
        assert_eq!(
            check(&sign_as(&good, None)).await.unwrap_err(),
            Refusal::Invalid("no key id".to_string())
        );

        // An attacker's key id is cut short before it is logged
        let Err(Refusal::Invalid(reason)) = check(&sign_as(&good, Some(&"k".repeat(500)))).await
        else {
            panic!("an unknown key id was taken");
        };
        assert!(reason.starts_with("unknown key id "), "{reason}");
        assert!(reason.len() < 100, "{reason}");
    }

    /// A local JWK set endpoint serving the test key, counting fetches
    struct KeyServer {
        url: String,
        fetches: Arc<AtomicUsize>,
        failing: Arc<AtomicBool>,
        empty: Arc<AtomicBool>,
        delay_ms: Arc<AtomicU64>,
    }

    async fn key_server() -> KeyServer {
        let fetches = Arc::new(AtomicUsize::new(0));
        let failing = Arc::new(AtomicBool::new(false));
        let empty = Arc::new(AtomicBool::new(false));
        // Long enough for concurrent requests to pile up
        let delay_ms = Arc::new(AtomicU64::new(100));
        let served = (
            Arc::clone(&fetches),
            Arc::clone(&failing),
            Arc::clone(&empty),
            Arc::clone(&delay_ms),
        );
        let app = axum::Router::new().route(
            "/keys",
            axum::routing::get(move || {
                let (count, fail, empty, delay) = served.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(delay.load(Ordering::SeqCst))).await;
                    if fail.load(Ordering::SeqCst) {
                        (StatusCode::INTERNAL_SERVER_ERROR, String::new())
                    } else if empty.load(Ordering::SeqCst) {
                        (
                            StatusCode::OK,
                            serde_json::json!({ "keys": [] }).to_string(),
                        )
                    } else {
                        (StatusCode::OK, jwk_set().to_string())
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/keys", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        KeyServer {
            url,
            fetches,
            failing,
            empty,
            delay_ms,
        }
    }

    fn fetching_verifier(server: &KeyServer) -> Verifier {
        Verifier::new(KeySource::Jwks(server.url.clone()), &[ISSUER], AUDIENCE)
    }

    #[tokio::test]
    async fn concurrent_deliveries_share_one_fetch() {
        let server = key_server().await;
        let verifier = fetching_verifier(&server);
        let token = sign(&claims(ISSUER, AUDIENCE, at(600)));
        let headers = headers(&token);
        let results = futures::future::join_all(
            (0..8).map(|_| verifier.verify::<serde_json::Value>(&headers)),
        )
        .await;
        assert!(results.iter().all(Result::is_ok));
        assert_eq!(server.fetches.load(Ordering::SeqCst), 1);

        // The fetched key also carries its endorsements
        let again = verifier
            .verify::<serde_json::Value>(&headers)
            .await
            .unwrap();
        assert_eq!(again.endorsements, Some(vec!["msteams".to_string()]));
    }

    #[tokio::test]
    async fn unknown_key_ids_do_not_refetch_on_every_request() {
        let server = key_server().await;
        let verifier = fetching_verifier(&server);
        let unknown = headers(&sign_as(&claims(ISSUER, AUDIENCE, at(600)), Some("other")));

        // Before any fetch has worked
        server.failing.store(true, Ordering::SeqCst);
        for _ in 0..3 {
            let refused = verifier.verify::<serde_json::Value>(&unknown).await;
            assert_eq!(
                refused.unwrap_err(),
                Refusal::Invalid("signing keys unavailable".to_string())
            );
        }
        assert_eq!(server.fetches.load(Ordering::SeqCst), 1);

        // And with good keys in hand
        let server = key_server().await;
        let verifier = fetching_verifier(&server);
        let good = headers(&sign(&claims(ISSUER, AUDIENCE, at(600))));
        assert!(verifier.verify::<serde_json::Value>(&good).await.is_ok());
        for _ in 0..3 {
            assert!(
                verifier
                    .verify::<serde_json::Value>(&unknown)
                    .await
                    .is_err()
            );
        }
        assert_eq!(server.fetches.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failed_refresh_keeps_the_last_good_keys() {
        let server = key_server().await;
        let mut verifier = fetching_verifier(&server);
        // Keys go stale at once and may be fetched again at once
        verifier.timing = Timing {
            ttl: Duration::ZERO,
            refetch_after: Duration::ZERO,
            retry_after: Duration::ZERO,
        };
        let good = headers(&sign(&claims(ISSUER, AUDIENCE, at(600))));
        assert!(verifier.verify::<serde_json::Value>(&good).await.is_ok());

        server.failing.store(true, Ordering::SeqCst);
        assert!(verifier.verify::<serde_json::Value>(&good).await.is_ok());
        assert_eq!(server.fetches.load(Ordering::SeqCst), 2);
    }

    fn always_refetching(server: &KeyServer) -> Verifier {
        let mut verifier = fetching_verifier(server);
        verifier.timing = Timing {
            ttl: Duration::ZERO,
            refetch_after: Duration::ZERO,
            retry_after: Duration::ZERO,
        };
        verifier
    }

    #[tokio::test]
    async fn an_empty_key_set_keeps_the_last_good_keys() {
        let server = key_server().await;
        let verifier = always_refetching(&server);
        let good = headers(&sign(&claims(ISSUER, AUDIENCE, at(600))));
        assert!(verifier.verify::<serde_json::Value>(&good).await.is_ok());

        server.empty.store(true, Ordering::SeqCst);
        assert!(verifier.verify::<serde_json::Value>(&good).await.is_ok());
        assert_eq!(server.fetches.load(Ordering::SeqCst), 2);
        let keys = verifier.keys.read().await;
        assert!(keys.failed);
        assert_eq!(keys.list.len(), 1);
    }

    #[tokio::test]
    async fn a_known_key_does_not_wait_on_a_refresh_in_flight() {
        let server = key_server().await;
        let verifier = Arc::new(always_refetching(&server));
        let good = headers(&sign(&claims(ISSUER, AUDIENCE, at(600))));
        assert!(verifier.verify::<serde_json::Value>(&good).await.is_ok());

        // One request starts a slow refresh
        server.delay_ms.store(5_000, Ordering::SeqCst);
        let refreshing = {
            let (verifier, good) = (Arc::clone(&verifier), good.clone());
            tokio::spawn(async move { verifier.verify::<serde_json::Value>(&good).await })
        };
        while server.fetches.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Another with the same key is answered from the keys in hand
        let quick = tokio::time::timeout(
            Duration::from_secs(1),
            verifier.verify::<serde_json::Value>(&good),
        )
        .await;
        assert!(quick.expect("waited on the refresh").is_ok());
        refreshing.abort();
    }
}
