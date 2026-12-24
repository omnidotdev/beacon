//! Where the API listens and which browser origins may call it
//!
//! A gateway that checks neither an API key nor sign-in tokens serves
//! whoever reaches it, so it listens on loopback only unless told otherwise,
//! and answers cross-origin requests only from the Beacon app and localhost:
//! a web page the user happens to visit can never drive it

use std::net::IpAddr;

use axum::http::{HeaderValue, request::Parts};
use tower_http::cors::{AllowOrigin, Any, CorsLayer};

/// Loopback, where an unguarded gateway listens by default
pub const LOOPBACK: &str = "127.0.0.1";

/// Every interface, where a guarded gateway listens by default
pub const ALL_INTERFACES: &str = "0.0.0.0";

/// Origins the Beacon app is served from, allowed when none are configured
/// (localhost on any port is allowed too)
pub const DEFAULT_ORIGINS: &[&str] = &[
    "https://beacon.omni.dev",
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
];

/// The host the API listens on: the configured one, or else every
/// interface when the gateway is `guarded` (it checks an API key or sign-in
/// tokens, or runs in cloud mode) and loopback when it is not
#[must_use]
pub fn listen_host(configured: Option<&str>, guarded: bool) -> String {
    match configured {
        Some(host) => host.to_string(),
        None if guarded => ALL_INTERFACES.to_string(),
        None => LOOPBACK.to_string(),
    }
}

/// Whether `host` is reachable from this machine only
#[must_use]
pub fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Whether an unguarded gateway on `host` is open to other machines, which
/// deserves a warning at boot
#[must_use]
pub fn exposed_unguarded(host: &str, guarded: bool) -> bool {
    !guarded && !is_loopback(host)
}

/// Whether `origin` is a localhost page, on any port
fn is_localhost_origin(origin: &str) -> bool {
    let Some(rest) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    let host = rest.strip_prefix('[').map_or_else(
        // `host:port` or `host`
        || rest.split(':').next().unwrap_or_default(),
        // `[v6]:port`
        |v6| v6.split(']').next().unwrap_or_default(),
    );
    is_loopback(host)
}

/// Whether a request from the browser origin `origin` may be answered:
/// it is one of `configured`, or with none configured, the Beacon app or a
/// localhost page
#[must_use]
pub fn origin_allowed(configured: Option<&[String]>, origin: &str) -> bool {
    configured.map_or_else(
        || DEFAULT_ORIGINS.contains(&origin) || is_localhost_origin(origin),
        |origins| origins.iter().any(|allowed| allowed == origin),
    )
}

/// The CORS layer for `configured` origins; `*` among them allows any
pub fn cors_layer(configured: Option<Vec<String>>) -> CorsLayer {
    let layer = CorsLayer::new().allow_methods(Any).allow_headers(Any);
    if configured
        .as_ref()
        .is_some_and(|origins| origins.iter().any(|origin| origin == "*"))
    {
        return layer.allow_origin(Any);
    }
    layer.allow_origin(AllowOrigin::predicate(
        move |origin: &HeaderValue, _: &Parts| {
            origin
                .to_str()
                .is_ok_and(|origin| origin_allowed(configured.as_deref(), origin))
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unguarded_gateway_listens_on_loopback_unless_told_otherwise() {
        assert_eq!(listen_host(None, false), LOOPBACK);
        assert_eq!(listen_host(None, true), ALL_INTERFACES);
        assert_eq!(listen_host(Some("0.0.0.0"), false), "0.0.0.0");
        assert_eq!(listen_host(Some("127.0.0.1"), true), "127.0.0.1");
    }

    #[test]
    fn only_an_unguarded_gateway_beyond_loopback_is_exposed() {
        assert!(exposed_unguarded("0.0.0.0", false));
        assert!(exposed_unguarded("192.0.2.10", false));
        assert!(!exposed_unguarded("0.0.0.0", true));
        for loopback in ["127.0.0.1", "::1", "[::1]", "localhost"] {
            assert!(!exposed_unguarded(loopback, false), "{loopback}");
        }
    }

    #[test]
    fn the_default_origins_are_the_app_and_localhost() {
        for allowed in [
            "https://beacon.omni.dev",
            "tauri://localhost",
            "http://localhost:3000",
            "http://127.0.0.1:5173",
            "http://[::1]:8080",
            "https://localhost",
        ] {
            assert!(origin_allowed(None, allowed), "{allowed}");
        }
        for refused in [
            "https://evil.example",
            "https://beacon.omni.dev.evil.example",
            "http://localhost.evil.example",
            "null",
        ] {
            assert!(!origin_allowed(None, refused), "{refused}");
        }
    }

    #[test]
    fn configured_origins_replace_the_defaults() {
        let configured = vec!["https://gateway.home.example".to_string()];
        assert!(origin_allowed(
            Some(&configured),
            "https://gateway.home.example"
        ));
        assert!(!origin_allowed(Some(&configured), "http://localhost:3000"));
    }
}
