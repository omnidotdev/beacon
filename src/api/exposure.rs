//! Where the API listens and which browser origins may call it
//!
//! A self-hosted gateway with no API key serves whoever reaches it (sign-in
//! tokens are only required in cloud mode), so it listens on loopback only
//! unless told otherwise. What a page in the user's browser can do is
//! limited by origin: CORS lets only the whitelisted origins (the Beacon app
//! and localhost by default) read responses, a request that carries any
//! other `Origin` is refused unless it is a `GET`, `HEAD` or `OPTIONS`, and
//! so is a socket upgrade from one. A gateway on loopback also refuses any
//! `Host` but its own loopback names, so a page cannot reach it through a
//! rebound domain name. Clients outside a browser send no `Origin` and are
//! not limited by any of this

use std::net::IpAddr;

use axum::extract::{Request, State};
use axum::http::{
    HeaderMap, HeaderValue, Method, StatusCode, header::HOST, header::ORIGIN, request::Parts,
};
use axum::middleware::Next;
use axum::response::Response;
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

/// The host to listen on from `BEACON_API_HOST` (`env`), else the config
/// file's `host`; a blank value counts as unset
#[must_use]
pub fn configured_host(env: Option<String>, file: Option<&str>) -> Option<String> {
    env.into_iter()
        .chain(file.map(str::to_string))
        .map(|host| host.trim().to_string())
        .find(|host| !host.is_empty())
}

/// The browser origins from `BEACON_CORS_ORIGINS` (`env`, comma separated),
/// else the config file's `cors_origins`; an empty list counts as unset, so
/// the defaults apply
#[must_use]
pub fn configured_origins(env: Option<&str>, file: Option<&[String]>) -> Option<Vec<String>> {
    // Browsers send origins lowercase with no trailing slash
    let clean = |origins: Vec<String>| {
        let origins: Vec<String> = origins
            .into_iter()
            .map(|origin| origin.trim().trim_end_matches('/').to_ascii_lowercase())
            .filter(|origin| !origin.is_empty())
            .collect();
        (!origins.is_empty()).then_some(origins)
    };
    env.and_then(|list| clean(list.split(',').map(str::to_string).collect()))
        .or_else(|| file.and_then(|origins| clean(origins.to_vec())))
}

/// The host the API listens on: the configured one, or else every
/// interface when the gateway is `guarded` (it checks an API key or runs in
/// cloud mode) and loopback when it is not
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
/// it is one of `configured` (where `*` allows any), or with none
/// configured, the Beacon app or a localhost page
#[must_use]
pub fn origin_allowed(configured: Option<&[String]>, origin: &str) -> bool {
    configured.map_or_else(
        || DEFAULT_ORIGINS.contains(&origin) || is_localhost_origin(origin),
        |origins| {
            origins
                .iter()
                .any(|allowed| allowed == "*" || allowed == origin)
        },
    )
}

/// Whether a WebSocket upgrade with these `headers` may go ahead
///
/// Browsers do not apply CORS to sockets, so the upgrade checks the origin
/// itself: a request with no `Origin` comes from a native client and goes
/// ahead, one from a browser needs an allowed origin
#[must_use]
pub fn socket_origin_allowed(configured: Option<&[String]>, headers: &HeaderMap) -> bool {
    headers.get(ORIGIN).is_none_or(|origin| {
        origin
            .to_str()
            .is_ok_and(|origin| origin_allowed(configured, origin))
    })
}

/// Refuse a request from a disallowed origin that may change something
///
/// That is any method but `GET`, `HEAD` and `OPTIONS` with an `Origin` that
/// is not allowed. CORS only hides the response, and a browser sends a
/// simple cross-site `POST` without asking first, so this stops it from
/// acting at all
///
/// # Errors
///
/// Returns `403 Forbidden` for such a request
pub async fn origin_guard(
    State(origins): State<Option<std::sync::Arc<[String]>>>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let reads = matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    if !reads && !socket_origin_allowed(origins.as_deref(), req.headers()) {
        tracing::debug!(path = %req.uri().path(), "refused a request from a disallowed origin");
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(req).await)
}

/// The host name in a `Host` value, without its port, lowercase
fn host_name(host: &str) -> String {
    let host = host.trim().to_ascii_lowercase();
    if let Some(v6) = host.strip_prefix('[') {
        return v6.split(']').next().unwrap_or_default().to_string();
    }
    // A bare IPv6 address has several colons and no port
    if host.matches(':').count() > 1 {
        return host;
    }
    host.split(':').next().unwrap_or_default().to_string()
}

/// Whether a request naming `host` may reach a gateway that listens on the
/// loopback address `listen`: `localhost`, `127.0.0.1` and `::1` on any
/// port, and `listen` itself
#[must_use]
pub fn loopback_host_allowed(listen: &str, host: &str) -> bool {
    let name = host_name(host);
    matches!(name.as_str(), "localhost" | "127.0.0.1" | "::1") || name == host_name(listen)
}

/// Refuse a request for any host name but the gateway's own loopback names
///
/// See [`loopback_host_allowed`]. A page that rebinds its domain name to
/// 127.0.0.1 reaches the gateway under that name, so this stops it. Only
/// applied when the gateway listens on loopback; a request with no `Host`
/// (which no browser sends) goes ahead
///
/// # Errors
///
/// Returns `403 Forbidden` for such a request
pub async fn loopback_host_guard(
    State(listen): State<std::sync::Arc<str>>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let host = req
        .headers()
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
        .or_else(|| {
            req.uri()
                .authority()
                .map(|authority| authority.as_str().to_string())
        });
    if host.is_some_and(|host| !loopback_host_allowed(&listen, &host)) {
        tracing::debug!(path = %req.uri().path(), "refused a request for another host name");
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(req).await)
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
        assert!(exposed_unguarded("::", false));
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
        let any = vec!["*".to_string()];
        assert!(origin_allowed(Some(&any), "https://anything.example"));
    }

    #[test]
    fn configured_origins_are_lowercase_with_no_trailing_slash() {
        assert_eq!(
            configured_origins(
                Some("https://Beacon.Example.com/, http://LOCALHOST:3000"),
                None
            ),
            Some(vec![
                "https://beacon.example.com".to_string(),
                "http://localhost:3000".to_string()
            ])
        );
        let file = vec!["https://Home.Example/".to_string()];
        assert_eq!(
            configured_origins(None, Some(&file)),
            Some(vec!["https://home.example".to_string()])
        );
    }

    #[test]
    fn a_loopback_gateway_answers_only_its_own_names() {
        for host in [
            "localhost",
            "localhost:18790",
            "127.0.0.1:18790",
            "[::1]:18790",
            "[::1]",
            "LOCALHOST:3000",
        ] {
            assert!(loopback_host_allowed("127.0.0.1", host), "{host}");
        }
        for host in [
            "evil.example",
            "evil.example:18790",
            "127.0.0.1.evil.example",
            "192.0.2.10:18790",
        ] {
            assert!(!loopback_host_allowed("127.0.0.1", host), "{host}");
        }
        assert!(loopback_host_allowed("127.0.0.2", "127.0.0.2:18790"));
    }

    #[test]
    fn a_blank_host_counts_as_unset() {
        assert_eq!(configured_host(None, None), None);
        assert_eq!(configured_host(Some(" ".into()), None), None);
        assert_eq!(
            configured_host(Some(String::new()), Some("127.0.0.1")),
            Some("127.0.0.1".into())
        );
        assert_eq!(
            configured_host(Some("0.0.0.0".into()), Some("127.0.0.1")),
            Some("0.0.0.0".into())
        );
        assert_eq!(configured_host(None, Some("::1")), Some("::1".into()));
    }

    #[test]
    fn an_empty_origin_list_counts_as_unset() {
        let file = vec!["https://from-file.example".to_string()];
        assert_eq!(configured_origins(None, None), None);
        assert_eq!(configured_origins(Some(""), None), None);
        assert_eq!(configured_origins(Some(" , ,"), None), None);
        assert_eq!(
            configured_origins(Some(""), Some(&file)),
            Some(file.clone())
        );
        assert_eq!(configured_origins(None, Some(&file)), Some(file.clone()));
        assert_eq!(configured_origins(None, Some(&[])), None);
        assert_eq!(
            configured_origins(
                Some("https://a.example, http://b.example:3000"),
                Some(&file)
            ),
            Some(vec![
                "https://a.example".to_string(),
                "http://b.example:3000".to_string()
            ])
        );
    }

    #[test]
    fn a_socket_needs_an_allowed_origin_only_from_a_browser() {
        let with_origin = |origin: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(ORIGIN, HeaderValue::from_str(origin).unwrap());
            headers
        };
        assert!(socket_origin_allowed(None, &HeaderMap::new()));
        assert!(socket_origin_allowed(
            None,
            &with_origin("https://beacon.omni.dev")
        ));
        assert!(!socket_origin_allowed(
            None,
            &with_origin("https://evil.example")
        ));
    }
}
