//! See Less screening for images that arrive through messaging channels
//!
//! Web chat images are screened in the app before they are sent (see
//! [`super::chat`]). Channel images reach the gateway directly, so the gateway
//! screens each one, and every video keyframe, before any of them is sent to
//! a model. The client mirrors `@omnidotdev/providers/attachments` and FAILS
//! CLOSED: only an explicit `allow` approves; a `block`, a `review`, an
//! unknown verdict, an error status, or an outage all refuse
//!
//! A self-hosted See Less may run with its key check off, so the key is
//! optional there; a cloud gateway refuses every image without one

use std::time::Duration;

use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;

/// Env var holding the See Less base URL
pub const URL_VAR: &str = "SEE_LESS_URL";
/// Env var holding the gateway's See Less client key (`x-api-key`)
pub const API_KEY_VAR: &str = "SEE_LESS_API_KEY";

/// Longest one message's screening may take, every image and keyframe and
/// their retries together, so an outage cannot hold a channel's messages for
/// long
const SCREENING_DEADLINE: Duration = Duration::from_secs(25);

/// Generous per-attempt timeout: See Less carries a CLIP model and can cold
/// start after an idle window, so a short timeout would fail closed on a good
/// image rather than wait out the start
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(20);
/// One retry, for a pod that was terminating when first knocked
const ATTEMPTS: u32 = 2;

/// See Less's answer for one image
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Block,
    Review,
    /// See Less could not be asked or understood
    Unavailable,
}

impl Verdict {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Block => "block",
            Self::Review => "review",
            Self::Unavailable => "unavailable",
        }
    }
}

/// The outcome of screening one image
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreeningResult {
    pub verdict: Verdict,
    pub categories: Vec<String>,
    /// See Less's traceability handle for a non-allow verdict, when given
    pub case_id: Option<String>,
}

impl ScreeningResult {
    const UNAVAILABLE: Self = Self {
        verdict: Verdict::Unavailable,
        categories: Vec::new(),
        case_id: None,
    };

    /// True only for an explicit `allow`
    #[must_use]
    pub fn approved(&self) -> bool {
        self.verdict == Verdict::Allow
    }
}

/// Shape of a single-image response from See Less
#[derive(Deserialize)]
struct SeeLessResponse {
    verdict: Option<String>,
    categories: Option<Vec<SeeLessCategory>>,
    case_id: Option<String>,
}

#[derive(Deserialize)]
struct SeeLessCategory {
    category: Option<String>,
}

/// Client for See Less's image moderation endpoint
pub struct SeeLessClient {
    endpoint: String,
    /// Sent as `x-api-key`; none for a See Less running with its key check off
    api_key: Option<SecretString>,
    http: reqwest::Client,
    timeout: Duration,
}

impl SeeLessClient {
    /// Create a client for the See Less instance at `url`, sending `api_key`
    /// when given
    #[must_use]
    pub fn new(url: &str, api_key: Option<String>) -> Self {
        Self {
            endpoint: format!("{}/v1/moderate/image", url.trim_end_matches('/')),
            api_key: api_key.map(SecretString::from),
            http: reqwest::Client::new(),
            timeout: ATTEMPT_TIMEOUT,
        }
    }

    /// The client `SEE_LESS_URL` (and `SEE_LESS_API_KEY`, when set)
    /// describe, when the URL is set
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let read = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        Some(Self::new(&read(URL_VAR)?, read(API_KEY_VAR)))
    }

    /// Whether this client sends a key
    #[must_use]
    pub const fn is_keyed(&self) -> bool {
        self.api_key.is_some()
    }

    /// Use a different per-attempt timeout
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Screen one image. Only an explicit `allow` approves
    pub async fn check_image(&self, bytes: &[u8], mime_type: &str) -> ScreeningResult {
        for attempt in 1..=ATTEMPTS {
            let last = attempt == ATTEMPTS;

            let part = reqwest::multipart::Part::bytes(bytes.to_vec())
                .mime_str(super::vision::normalize_mime_type(mime_type))
                .unwrap_or_else(|_| reqwest::multipart::Part::bytes(bytes.to_vec()))
                .file_name("image");
            // See Less reads the multipart field named `file`
            let form = reqwest::multipart::Form::new().part("file", part);

            let mut request = self.http.post(&self.endpoint);
            if let Some(key) = &self.api_key {
                request = request.header("x-api-key", key.expose_secret());
            }
            let response = request.multipart(form).timeout(self.timeout).send().await;

            let response = match response {
                Ok(response) => response,
                Err(e) if last => {
                    tracing::error!(error = %e, "See Less unreachable");
                    return ScreeningResult::UNAVAILABLE;
                }
                Err(_) => continue,
            };

            // A 5xx is the shape a cold start or terminating pod takes: worth
            // one more knock. A 4xx is a bad key or payload and answers
            // identically again
            let status = response.status();
            if status.is_server_error() && !last {
                continue;
            }
            if !status.is_success() {
                tracing::error!(status = status.as_u16(), "See Less API error");
                return ScreeningResult::UNAVAILABLE;
            }

            let parsed = match response.json::<SeeLessResponse>().await {
                Ok(parsed) => parsed,
                Err(e) if last => {
                    tracing::error!(error = %e, "See Less response unreadable");
                    return ScreeningResult::UNAVAILABLE;
                }
                Err(_) => continue,
            };

            let verdict = match parsed.verdict.as_deref() {
                Some("allow") => Verdict::Allow,
                Some("block") => Verdict::Block,
                Some("review") => Verdict::Review,
                other => {
                    tracing::error!(
                        verdict = other.unwrap_or_default(),
                        "unrecognised See Less verdict"
                    );
                    return ScreeningResult::UNAVAILABLE;
                }
            };

            return ScreeningResult {
                verdict,
                categories: parsed
                    .categories
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|entry| entry.category.filter(|c| !c.is_empty()))
                    .collect(),
                case_id: parsed.case_id,
            };
        }

        ScreeningResult::UNAVAILABLE
    }
}

/// Whether channel images may reach a model: screened through See Less when
/// it is configured, otherwise by where the gateway runs
pub struct ImageScreening {
    client: Option<SeeLessClient>,
    cloud_mode: bool,
    deadline: Duration,
}

impl Default for ImageScreening {
    /// Refuse every image: nothing reaches a model unscreened unless a
    /// self-hosted gateway opts out by having no See Less configured
    fn default() -> Self {
        Self::new(None, true)
    }
}

impl ImageScreening {
    /// Screen with `client`. Without one, cloud mode refuses every image
    /// (fail closed) and a self-hosted gateway takes them unscreened. Cloud
    /// mode also refuses every image when `client` sends no key
    #[must_use]
    pub const fn new(client: Option<SeeLessClient>, cloud_mode: bool) -> Self {
        Self {
            client,
            cloud_mode,
            deadline: SCREENING_DEADLINE,
        }
    }

    /// Use a different deadline for one message's screening
    #[must_use]
    pub const fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    /// When screening that starts now must be done by
    #[must_use]
    pub fn deadline_from_now(&self) -> tokio::time::Instant {
        tokio::time::Instant::now() + self.deadline
    }

    /// Screening as `SEE_LESS_URL` and `SEE_LESS_API_KEY` configure it,
    /// logging at boot what is missing
    #[must_use]
    pub fn from_env(cloud_mode: bool) -> Self {
        let screening = Self::new(SeeLessClient::from_env(), cloud_mode);
        match (&screening.client, cloud_mode) {
            (None, true) => {
                tracing::error!("{URL_VAR} not set in cloud mode; refusing channel images");
            }
            (None, false) => {
                tracing::warn!("{URL_VAR} not set, channel image screening disabled");
            }
            (Some(client), true) if !client.is_keyed() => {
                tracing::error!("{API_KEY_VAR} not set in cloud mode; refusing channel images");
            }
            (Some(client), false) if !client.is_keyed() => {
                tracing::info!("{API_KEY_VAR} not set, screening channel images without a key");
            }
            (Some(_), _) => {}
        }
        screening
    }

    /// The decision when screening cannot run: `Some(true)` to pass images
    /// unscreened, `Some(false)` to refuse them, `None` to screen
    fn unscreened(&self) -> Option<bool> {
        match &self.client {
            None if self.cloud_mode => {
                tracing::error!("{URL_VAR} not set in cloud mode; refusing a channel image");
                Some(false)
            }
            None => Some(true),
            Some(client) if self.cloud_mode && !client.is_keyed() => {
                tracing::error!("{API_KEY_VAR} not set in cloud mode; refusing a channel image");
                Some(false)
            }
            Some(_) => None,
        }
    }

    /// Whether this image may be sent to a model. Logs the verdict,
    /// categories and case id of a refusal, never the image
    pub async fn allows(&self, bytes: &[u8], mime_type: &str) -> bool {
        self.allows_all(&[bytes], mime_type).await
    }

    /// Whether every one of these images (a video's keyframes) may be sent
    /// to a model, screened at once and within one deadline
    pub async fn allows_all(&self, images: &[&[u8]], mime_type: &str) -> bool {
        self.allows_all_before(images, mime_type, self.deadline_from_now())
            .await
    }

    /// [`Self::allows_all`] by a deadline shared with the rest of a message
    pub async fn allows_all_before(
        &self,
        images: &[&[u8]],
        mime_type: &str,
        deadline: tokio::time::Instant,
    ) -> bool {
        if let Some(decision) = self.unscreened() {
            return decision;
        }
        let Some(client) = &self.client else {
            return false;
        };

        let checks = futures::future::join_all(
            images
                .iter()
                .map(|bytes| client.check_image(bytes, mime_type)),
        );
        let Ok(results) = tokio::time::timeout_at(deadline, checks).await else {
            tracing::warn!(verdict = "unavailable", "channel image screening timed out");
            return false;
        };

        match results.into_iter().find(|result| !result.approved()) {
            None => true,
            Some(result) => {
                tracing::warn!(
                    verdict = result.verdict.as_str(),
                    categories = %result.categories.join(","),
                    case_id = result.case_id.as_deref().unwrap_or_default(),
                    "channel image refused"
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;

    use super::*;

    const PNG: &[u8] = &[0x89, b'P', b'N', b'G'];

    /// Start a fake See Less that answers each request with the next of
    /// `answers` (repeating the last), and counts requests
    async fn fake_see_less(
        answers: Vec<(StatusCode, serde_json::Value)>,
    ) -> (String, Arc<AtomicUsize>) {
        fake_see_less_with(Some("test-key"), Duration::ZERO, answers).await
    }

    /// A fake See Less that takes only `key` (or no key at all when `None`)
    /// and waits `delay` before each answer
    async fn fake_see_less_with(
        key: Option<&'static str>,
        delay: Duration,
        answers: Vec<(StatusCode, serde_json::Value)>,
    ) -> (String, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let answers = Arc::new(answers);
        let app = Router::new().route(
            "/v1/moderate/image",
            post(move |headers: HeaderMap, body: axum::body::Bytes| {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                let answers = Arc::clone(&answers);
                async move {
                    tokio::time::sleep(delay).await;
                    let keyed = headers.get("x-api-key").and_then(|v| v.to_str().ok()) == key;
                    let has_file = String::from_utf8_lossy(&body).contains("name=\"file\"");
                    if !keyed || !has_file {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let (status, json) = answers[n.min(answers.len() - 1)].clone();
                    (status, axum::Json(json)).into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/"), hits)
    }

    fn ok(verdict: &str) -> (StatusCode, serde_json::Value) {
        (
            StatusCode::OK,
            serde_json::json!({
                "verdict": verdict,
                "categories": [{ "category": "nudity", "score": 0.9 }],
                "case_id": "case-1"
            }),
        )
    }

    async fn check(answers: Vec<(StatusCode, serde_json::Value)>) -> (ScreeningResult, usize) {
        let (url, hits) = fake_see_less(answers).await;
        let result = SeeLessClient::new(&url, Some("test-key".into()))
            .check_image(PNG, "image/png")
            .await;
        (result, hits.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn only_allow_approves() {
        let (allow, _) = check(vec![ok("allow")]).await;
        assert!(allow.approved());

        let (block, hits) = check(vec![ok("block")]).await;
        assert!(!block.approved());
        assert_eq!(block.verdict, Verdict::Block);
        assert_eq!(block.categories, vec!["nudity".to_string()]);
        assert_eq!(block.case_id.as_deref(), Some("case-1"));
        assert_eq!(hits, 1);

        let (review, _) = check(vec![ok("review")]).await;
        assert!(!review.approved());
        assert_eq!(review.verdict, Verdict::Review);
    }

    #[tokio::test]
    async fn an_unknown_verdict_refuses() {
        let (result, hits) = check(vec![ok("maybe")]).await;
        assert_eq!(result, ScreeningResult::UNAVAILABLE);
        assert_eq!(hits, 1);

        let (missing, _) = check(vec![(StatusCode::OK, serde_json::json!({}))]).await;
        assert_eq!(missing.verdict, Verdict::Unavailable);
    }

    #[tokio::test]
    async fn retries_a_server_error_once() {
        let (result, hits) = check(vec![
            (StatusCode::SERVICE_UNAVAILABLE, serde_json::json!({})),
            ok("allow"),
        ])
        .await;
        assert!(result.approved());
        assert_eq!(hits, 2);

        let (result, hits) = check(vec![(StatusCode::BAD_GATEWAY, serde_json::json!({}))]).await;
        assert_eq!(result.verdict, Verdict::Unavailable);
        assert_eq!(hits, 2);
    }

    #[tokio::test]
    async fn does_not_retry_a_client_error() {
        let (result, hits) = check(vec![
            (StatusCode::BAD_REQUEST, serde_json::json!({})),
            ok("allow"),
        ])
        .await;
        assert_eq!(result.verdict, Verdict::Unavailable);
        assert_eq!(hits, 1);

        // A wrong key is a client error too
        let (url, hits) = fake_see_less(vec![ok("allow")]).await;
        let result = SeeLessClient::new(&url, Some("wrong-key".into()))
            .check_image(PNG, "image/png")
            .await;
        assert!(!result.approved());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_unreachable_see_less_refuses() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let result = SeeLessClient::new(&format!("http://{addr}"), Some("test-key".into()))
            .with_timeout(Duration::from_secs(2))
            .check_image(PNG, "image/png")
            .await;
        assert_eq!(result.verdict, Verdict::Unavailable);
    }

    #[tokio::test]
    async fn without_see_less_cloud_refuses_and_self_hosted_passes() {
        assert!(
            !ImageScreening::new(None, true)
                .allows(PNG, "image/png")
                .await
        );
        assert!(!ImageScreening::default().allows(PNG, "image/png").await);
        assert!(
            ImageScreening::new(None, false)
                .allows(PNG, "image/png")
                .await
        );
    }

    #[tokio::test]
    async fn a_configured_see_less_decides_whatever_the_mode() {
        let (url, _) = fake_see_less(vec![ok("block")]).await;
        let screening = ImageScreening::new(
            Some(SeeLessClient::new(&url, Some("test-key".into()))),
            false,
        );
        assert!(!screening.allows(PNG, "image/png").await);

        let (url, _) = fake_see_less(vec![ok("allow")]).await;
        let screening = ImageScreening::new(
            Some(SeeLessClient::new(&url, Some("test-key".into()))),
            true,
        );
        assert!(screening.allows(PNG, "image/png").await);
    }

    #[tokio::test]
    async fn a_keyless_see_less_is_asked_without_a_key() {
        let (url, hits) = fake_see_less_with(None, Duration::ZERO, vec![ok("allow")]).await;
        let client = SeeLessClient::new(&url, None);
        assert!(!client.is_keyed());
        assert!(client.check_image(PNG, "image/png").await.approved());
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // A self-hosted gateway screens with it
        let (url, _) = fake_see_less_with(None, Duration::ZERO, vec![ok("block")]).await;
        let screening = ImageScreening::new(Some(SeeLessClient::new(&url, None)), false);
        assert!(!screening.allows(PNG, "image/png").await);

        // A cloud gateway refuses every image without a key, asking nothing
        let (url, hits) = fake_see_less_with(None, Duration::ZERO, vec![ok("allow")]).await;
        let screening = ImageScreening::new(Some(SeeLessClient::new(&url, None)), true);
        assert!(!screening.allows(PNG, "image/png").await);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn keyframes_are_screened_at_once_within_one_deadline() {
        // Three frames of 400ms each fit a 1s deadline only screened at once
        let (url, hits) = fake_see_less_with(
            Some("test-key"),
            Duration::from_millis(400),
            vec![ok("allow")],
        )
        .await;
        let screening = ImageScreening::new(
            Some(SeeLessClient::new(&url, Some("test-key".into()))),
            true,
        )
        .with_deadline(Duration::from_secs(1));
        assert!(screening.allows_all(&[PNG, PNG, PNG], "image/jpeg").await);
        assert_eq!(hits.load(Ordering::SeqCst), 3);

        // One refused frame refuses them all
        let (url, _) = fake_see_less(vec![ok("allow"), ok("block"), ok("allow")]).await;
        let screening = ImageScreening::new(
            Some(SeeLessClient::new(&url, Some("test-key".into()))),
            true,
        );
        assert!(!screening.allows_all(&[PNG, PNG, PNG], "image/jpeg").await);
    }

    #[tokio::test]
    async fn a_slow_see_less_refuses_at_the_deadline() {
        let (url, _) =
            fake_see_less_with(Some("test-key"), Duration::from_secs(5), vec![ok("allow")]).await;
        let screening = ImageScreening::new(
            Some(SeeLessClient::new(&url, Some("test-key".into()))),
            false,
        )
        .with_deadline(Duration::from_millis(200));
        let started = std::time::Instant::now();
        assert!(!screening.allows(PNG, "image/png").await);
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
