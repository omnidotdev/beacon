//! Rate limiting for cloud mode
//!
//! Every caller gets its own bucket, so one user cannot lock everyone else
//! out: a signed-in user is keyed by their validated user id (JWT `sub`),
//! anyone else by client IP (the right-most `X-Forwarded-For` entry, the one
//! the edge appends). A global ceiling backs the per-caller limit so the
//! gateway as a whole stays bounded

use std::net::IpAddr;
use std::num::NonZeroU32;
use std::sync::{Arc, Weak};
use std::time::Duration;

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use governor::{
    Quota, RateLimiter,
    clock::{Clock, DefaultClock},
    state::{InMemoryState, NotKeyed, keyed::DefaultKeyedStateStore},
};

use super::ApiState;

/// Per-caller requests per minute env name
const PER_MINUTE_VAR: &str = "BEACON_RATE_LIMIT_PER_MINUTE";

/// Per-caller burst env name
const BURST_VAR: &str = "BEACON_RATE_LIMIT_BURST";

/// Global requests per minute env name
const GLOBAL_PER_MINUTE_VAR: &str = "BEACON_RATE_LIMIT_GLOBAL_PER_MINUTE";

/// How often idle caller buckets are dropped
const CLEANUP_INTERVAL: Duration = Duration::from_secs(60);

/// User-facing copy for a rate-limited request
pub const RATE_LIMITED_MESSAGE: &str = "Too many requests. Please wait a moment and try again.";

/// Rate limits resolved from the environment
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimitConfig {
    /// Sustained requests per minute for one caller
    pub per_minute: NonZeroU32,
    /// Requests one caller may make at once before the sustained rate applies
    pub burst: NonZeroU32,
    /// Requests per minute across every caller
    pub global_per_minute: NonZeroU32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            per_minute: NonZeroU32::new(60).unwrap_or(NonZeroU32::MIN),
            burst: NonZeroU32::new(20).unwrap_or(NonZeroU32::MIN),
            global_per_minute: NonZeroU32::new(1200).unwrap_or(NonZeroU32::MIN),
        }
    }
}

impl RateLimitConfig {
    /// Resolve limits through `lookup` (the process env in production). A
    /// missing, zero, or unparsable value keeps its default
    #[must_use]
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let defaults = Self::default();
        let read = |name: &str, default: NonZeroU32| {
            lookup(name)
                .and_then(|value| value.trim().parse::<NonZeroU32>().ok())
                .unwrap_or(default)
        };

        Self {
            per_minute: read(PER_MINUTE_VAR, defaults.per_minute),
            burst: read(BURST_VAR, defaults.burst),
            global_per_minute: read(GLOBAL_PER_MINUTE_VAR, defaults.global_per_minute),
        }
    }
}

/// Per-caller and global rate limits
pub struct RateLimits {
    per_caller: RateLimiter<String, DefaultKeyedStateStore<String>, DefaultClock>,
    global: RateLimiter<NotKeyed, InMemoryState, DefaultClock>,
    clock: DefaultClock,
}

/// Shared rate limits
pub type SharedLimiter = Arc<RateLimits>;

impl RateLimits {
    /// Create limits from `config`
    #[must_use]
    pub fn new(config: RateLimitConfig) -> Self {
        let clock = DefaultClock::default();
        let per_caller = Quota::per_minute(config.per_minute).allow_burst(config.burst);
        let global = Quota::per_minute(config.global_per_minute);
        Self {
            per_caller: RateLimiter::new(
                per_caller,
                DefaultKeyedStateStore::default(),
                clock.clone(),
            ),
            global: RateLimiter::direct_with_clock(global, clock.clone()),
            clock,
        }
    }

    /// Admit one request from `caller` (`None` counts against the global
    /// ceiling only).
    ///
    /// # Errors
    ///
    /// Returns how long to wait before retrying when a limit is reached
    pub fn check(&self, caller: Option<&str>) -> Result<(), Duration> {
        // The caller's own bucket goes first, so requests refused there never
        // use up the global ceiling everyone shares
        if let Some(caller) = caller {
            self.per_caller
                .check_key(&caller.to_string())
                .map_err(|not_until| not_until.wait_time_from(self.clock.now()))?;
        }
        self.global
            .check()
            .map_err(|not_until| not_until.wait_time_from(self.clock.now()))
    }

    /// Drop buckets of callers that are back to full capacity, bounding memory
    pub fn retain_recent(&self) {
        self.per_caller.retain_recent();
        self.per_caller.shrink_to_fit();
    }

    /// Number of callers currently tracked
    #[must_use]
    pub fn tracked_callers(&self) -> usize {
        self.per_caller.len()
    }
}

/// Create shared limits from `config`, dropping idle caller buckets in the
/// background (a no-op outside a Tokio runtime). The task ends once the
/// limits are dropped
#[must_use]
pub fn create_limiter(config: RateLimitConfig) -> SharedLimiter {
    let limits = Arc::new(RateLimits::new(config));
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let weak: Weak<RateLimits> = Arc::downgrade(&limits);
        handle.spawn(async move {
            let mut interval = tokio::time::interval(CLEANUP_INTERVAL);
            loop {
                interval.tick().await;
                let Some(limits) = weak.upgrade() else {
                    return;
                };
                limits.retain_recent();
            }
        });
    }
    limits
}

/// How a request counts against the limits
#[derive(Debug, PartialEq, Eq)]
enum Scope {
    /// Not limited at all (health probes)
    Exempt,
    /// Global ceiling only (webhooks, verified by the sender's signature)
    GlobalOnly,
    /// The caller's own bucket and the global ceiling
    Caller,
}

fn scope_for(path: &str) -> Scope {
    if matches!(path, "/health" | "/ready") {
        return Scope::Exempt;
    }
    if path == "/api/webhooks" || path.starts_with("/api/webhooks/") {
        return Scope::GlobalOnly;
    }
    Scope::Caller
}

/// Client IP: the right-most `X-Forwarded-For` entry, which the edge appends
/// and a client cannot choose
#[must_use]
pub fn client_ip(headers: &HeaderMap) -> Option<IpAddr> {
    headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .rfind(|entry| !entry.is_empty())
        .and_then(|entry| entry.parse().ok())
}

/// The bucket key for a caller: their validated user id when signed in,
/// else their client IP, else one shared anonymous bucket
fn caller_key(user_id: Option<&str>, headers: &HeaderMap) -> String {
    if let Some(user_id) = user_id {
        return format!("user:{user_id}");
    }
    client_ip(headers).map_or_else(|| "anonymous".to_string(), |ip| format!("ip:{ip}"))
}

/// The validated identity behind a request's bearer token, if any. An
/// unvalidated token never picks the bucket
async fn validated_user(state: &ApiState, headers: &HeaderMap) -> Option<String> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))?;

    if state
        .api_key
        .as_deref()
        .is_some_and(|key| crate::security::secret_matches(token, key))
    {
        return Some("api-key".to_string());
    }

    state
        .jwt_cache
        .as_ref()?
        .validate(token)
        .await
        .ok()
        .map(|claims| claims.sub)
}

/// The response for a rate-limited request: 429 with `Retry-After` in whole
/// seconds (at least one)
fn too_many_requests(retry_after: Duration) -> Response {
    let seconds = retry_after.as_secs() + u64::from(retry_after.subsec_nanos() > 0);
    let mut response = (StatusCode::TOO_MANY_REQUESTS, RATE_LIMITED_MESSAGE).into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(seconds.max(1)));
    response
}

/// Rate limiting middleware (only active when limits are configured)
pub async fn rate_limit_middleware(
    State(state): State<Arc<ApiState>>,
    req: Request,
    next: Next,
) -> Response {
    let Some(limits) = state.rate_limiter.as_ref() else {
        return next.run(req).await;
    };

    let caller = match scope_for(req.uri().path()) {
        Scope::Exempt => return next.run(req).await,
        Scope::GlobalOnly => None,
        Scope::Caller => {
            let user = validated_user(&state, req.headers()).await;
            Some(caller_key(user.as_deref(), req.headers()))
        }
    };

    if let Err(retry_after) = limits.check(caller.as_deref()) {
        tracing::warn!(
            authenticated = caller
                .as_deref()
                .is_some_and(|key| key.starts_with("user:")),
            "rate limit exceeded"
        );
        return too_many_requests(retry_after);
    }

    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nz(value: u32) -> NonZeroU32 {
        NonZeroU32::new(value).unwrap()
    }

    fn config(per_minute: u32, burst: u32, global_per_minute: u32) -> RateLimitConfig {
        RateLimitConfig {
            per_minute: nz(per_minute),
            burst: nz(burst),
            global_per_minute: nz(global_per_minute),
        }
    }

    fn lookup(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
    }

    #[test]
    fn one_user_at_the_limit_does_not_block_another() {
        let limits = RateLimits::new(config(60, 3, 1000));

        for _ in 0..3 {
            assert!(limits.check(Some("user:a")).is_ok());
        }
        let retry_after = limits.check(Some("user:a")).unwrap_err();
        assert!(retry_after > Duration::ZERO);

        assert!(limits.check(Some("user:b")).is_ok());
        assert!(limits.check(Some("ip:203.0.113.9")).is_ok());
    }

    #[test]
    fn the_global_ceiling_still_applies() {
        let limits = RateLimits::new(config(60, 10, 4));

        assert!(limits.check(Some("user:a")).is_ok());
        assert!(limits.check(Some("user:b")).is_ok());
        assert!(limits.check(Some("user:c")).is_ok());
        assert!(limits.check(None).is_ok());

        // Every bucket of its own is fresh, but the gateway is full
        assert!(limits.check(Some("user:d")).is_err());
        assert!(limits.check(None).is_err());
    }

    #[test]
    fn refused_requests_do_not_use_up_the_global_ceiling() {
        let limits = RateLimits::new(config(60, 1, 3));

        assert!(limits.check(Some("user:a")).is_ok());
        for _ in 0..10 {
            assert!(limits.check(Some("user:a")).is_err());
        }

        assert!(limits.check(Some("user:b")).is_ok());
        assert!(limits.check(Some("user:c")).is_ok());
    }

    #[test]
    fn idle_callers_are_dropped() {
        let limits = RateLimits::new(config(60_000, 1, 60_000));
        assert!(limits.check(Some("user:a")).is_ok());
        assert_eq!(limits.tracked_callers(), 1);

        // One request a millisecond refills a burst of one almost at once
        std::thread::sleep(Duration::from_millis(5));
        limits.retain_recent();
        assert_eq!(limits.tracked_callers(), 0);
    }

    #[test]
    fn defaults_and_env_overrides() {
        assert_eq!(
            RateLimitConfig::from_lookup(lookup(&[])),
            config(60, 20, 1200)
        );
        assert_eq!(
            RateLimitConfig::from_lookup(lookup(&[
                (PER_MINUTE_VAR, "30"),
                (BURST_VAR, " 5 "),
                (GLOBAL_PER_MINUTE_VAR, "600"),
            ])),
            config(30, 5, 600)
        );
        // Zero or garbage keeps the default rather than disabling the limit
        assert_eq!(
            RateLimitConfig::from_lookup(lookup(&[(PER_MINUTE_VAR, "0"), (BURST_VAR, "lots")])),
            config(60, 20, 1200)
        );
    }

    #[test]
    fn keys_by_user_then_right_most_forwarded_ip() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.1, 203.0.113.9"),
        );

        assert_eq!(caller_key(Some("u1"), &headers), "user:u1");
        assert_eq!(caller_key(None, &headers), "ip:203.0.113.9");
        assert_eq!(caller_key(None, &HeaderMap::new()), "anonymous");

        let mut spoofed = HeaderMap::new();
        spoofed.insert("x-forwarded-for", HeaderValue::from_static("not-an-ip"));
        assert_eq!(caller_key(None, &spoofed), "anonymous");
    }

    #[test]
    fn probes_and_webhooks_are_scoped() {
        assert_eq!(scope_for("/health"), Scope::Exempt);
        assert_eq!(scope_for("/ready"), Scope::Exempt);
        assert_eq!(scope_for("/api/webhooks/vortex"), Scope::GlobalOnly);
        assert_eq!(scope_for("/api/webhooksx"), Scope::Caller);
        assert_eq!(scope_for("/api/conversations"), Scope::Caller);
        assert_eq!(scope_for("/ws/chat"), Scope::Caller);
    }

    #[tokio::test]
    async fn refusal_is_plain_with_retry_after() {
        let response = too_many_requests(Duration::from_millis(1500));
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[header::RETRY_AFTER], "2");

        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(body, RATE_LIMITED_MESSAGE.as_bytes());

        let response = too_many_requests(Duration::ZERO);
        assert_eq!(response.headers()[header::RETRY_AFTER], "1");
    }
}
