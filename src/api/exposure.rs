//! Where the API listens and which browser origins may call it
//!
//! A self-hosted gateway with no API key serves whoever reaches it (sign-in
//! tokens are only required in cloud mode), so it listens on loopback only
//! unless told otherwise. What a page in the user's browser can do is
//! limited by origin: CORS lets only the whitelisted origins (the Beacon app
//! and localhost by default) read responses, a request that carries any
//! other `Origin` (and is not same-origin) is refused unless it is a `GET`,
//! `HEAD` or `OPTIONS` or goes to a webhook, and so is a socket upgrade from
//! one. A gateway on loopback also refuses any `Host` but its own loopback
//! names and the [`allowed_hosts`], so a page cannot reach it through a
//! rebound domain name. Clients outside a browser send no `Origin` and are
//! not limited by the origin checks

use std::net::IpAddr;

use axum::extract::{Request, State};
use axum::http::{
    HeaderMap, HeaderValue, Method, StatusCode, Uri, header::HOST, header::ORIGIN, request::Parts,
    uri::Authority,
};
use axum::middleware::Next;
use axum::response::Response;
use tower_http::cors::{AllowHeaders, AllowOrigin, Any, CorsLayer};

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

/// Where a channel's own webhook server (Twilio, Feishu, Line) listens: the
/// API's host, so `BEACON_API_HOST` and the loopback default cover every
/// port the gateway opens
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listen {
    /// The host to bind
    pub host: String,
    /// Whether the gateway is guarded (an API key, or cloud mode)
    pub guarded: bool,
    /// Whether the host was set (`BEACON_API_HOST` or `config.toml`) rather
    /// than the default
    pub explicit: bool,
}

impl Listen {
    /// The API's listening host for `configured` (`BEACON_API_HOST`) on a
    /// gateway that is `guarded` or not (see [`listen_host`])
    #[must_use]
    pub fn new(configured: Option<&str>, guarded: bool) -> Self {
        Self {
            host: listen_host(configured, guarded),
            guarded,
            explicit: configured.is_some(),
        }
    }

    /// `host:port`, with an IPv6 host in brackets
    #[must_use]
    pub fn address(&self, port: u16) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{port}", self.host)
        } else {
            format!("{}:{port}", self.host)
        }
    }

    /// Bind `port` for the webhook server `what`, logging [`Self::warning`]
    /// first when there is one
    ///
    /// # Errors
    ///
    /// Returns the bind error
    pub async fn bind(&self, what: &str, port: u16) -> std::io::Result<tokio::net::TcpListener> {
        if let Some(warning) = self.warning() {
            tracing::warn!(host = %self.host, port, server = what, "{warning}");
        }
        tokio::net::TcpListener::bind(self.address(port)).await
    }

    /// What to warn about at bind on an unguarded gateway: a server open to
    /// other machines, or one on the default loopback host that its service
    /// cannot reach. A loopback host set on purpose gets no warning
    #[must_use]
    pub fn warning(&self) -> Option<&'static str> {
        if self.guarded {
            None
        } else if is_loopback(&self.host) {
            (!self.explicit).then_some(
                "webhook server listens on this machine only, so its service cannot reach \
                 it without a tunnel or reverse proxy here. Set BEACON_API_HOST or \
                 BEACON_API_KEY to listen beyond it",
            )
        } else {
            Some(
                "webhook server listens beyond this machine with no API key. Only do this \
                 on a network you trust",
            )
        }
    }
}

impl Default for Listen {
    /// Loopback, as on an unguarded gateway with no host set
    fn default() -> Self {
        Self::new(None, false)
    }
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

/// Whether a request with these `headers` comes from a trusted page
///
/// A request with no `Origin` comes from a native client and is trusted.
/// One from a browser needs an allowed origin, or to be same-origin under a
/// host name no page can rebind (see [`same_origin`]). Browsers do not
/// apply CORS to sockets, so socket upgrades check this themselves
#[must_use]
pub fn socket_origin_allowed(
    configured: Option<&[String]>,
    hosts: &[String],
    headers: &HeaderMap,
) -> bool {
    headers.get(ORIGIN).is_none_or(|origin| {
        same_origin(headers, hosts)
            || origin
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
    State(policy): State<std::sync::Arc<OriginPolicy>>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let reads = matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    // Webhooks come from other services, not pages, and each verifies its
    // sender itself, which is what stops a page from forging one. Vortex
    // and the identity service read the raw body whatever its type, so
    // their HMAC signature is the only guard; the others here take a JSON
    // body with a token or secret only their service has
    let webhook = req.uri().path().starts_with("/api/webhooks/");
    if !reads
        && !webhook
        && !socket_origin_allowed(policy.origins.as_deref(), &policy.hosts, req.headers())
    {
        tracing::warn!(
            path = %req.uri().path(),
            origin = %shown(req.headers().get(ORIGIN)),
            "refused a change from a disallowed origin"
        );
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(req).await)
}

/// What [`origin_guard`] trusts
#[derive(Debug, Clone, Default)]
pub struct OriginPolicy {
    /// Browser origins allowed, `None` for the defaults
    pub origins: Option<Vec<String>>,
    /// Host names a same-origin request may use (see [`allowed_hosts`])
    pub hosts: Vec<String>,
}

/// Whether the request's `Origin` names the same host and port as its
/// `Host`: a page the gateway itself served, such as its own web UI
///
/// Only for a `Host` no page can rebind: an IP address, `localhost`, or one
/// of `hosts`. A page that rebinds its own domain name to the gateway sends
/// a matching `Origin` and `Host` under that name, so a name not on the
/// list never counts
fn same_origin(headers: &HeaderMap, hosts: &[String]) -> bool {
    let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let (Some(origin), Some(host)) = (header(ORIGIN), header(HOST)) else {
        return false;
    };
    let name = host_name(host);
    let fixed = name.parse::<IpAddr>().is_ok() || name == "localhost" || hosts.contains(&name);
    if !fixed {
        return false;
    }
    let (Ok(origin), Ok(host)) = (
        origin.trim().parse::<Uri>(),
        host.trim().parse::<Authority>(),
    ) else {
        return false;
    };
    let default_port = match origin.scheme_str() {
        Some("http") => 80,
        Some("https") => 443,
        _ => return false,
    };
    let origin_port = origin.port_u16().unwrap_or(default_port);
    // A `Host` without a port reached the default port of the scheme the page
    // used, so the page's port must be that default too
    let port_matches = host
        .port_u16()
        .map_or(origin_port == default_port, |port| port == origin_port);
    origin
        .host()
        .is_some_and(|origin_host| host_name(origin_host) == name)
        && port_matches
}

/// A header value for a log line, cut short so a long one cannot flood logs
fn shown(value: Option<&HeaderValue>) -> String {
    value.map_or_else(
        || "-".to_string(),
        |value| clip(&String::from_utf8_lossy(value.as_bytes())),
    )
}

/// `text` for a log line, cut to 64 characters so a long one sent by a
/// caller cannot flood logs
#[must_use]
pub fn clip(text: &str) -> String {
    const MAX: usize = 64;
    if text.chars().count() > MAX {
        format!("{}...", text.chars().take(MAX).collect::<String>())
    } else {
        text.to_string()
    }
}

/// The host names a loopback gateway answers besides its loopback names
///
/// Each entry of `BEACON_ALLOWED_HOSTS` (`env`, comma separated) and the
/// host of `BEACON_PUBLIC_URL` (`public_url`), lowercase and without ports.
/// A tunnel or proxy that forwards a public name to a gateway on 127.0.0.1
/// needs that name here
///
/// An entry may be a bare name, a `host:port`, or a URL. One that names no
/// host is skipped with a warning
#[must_use]
pub fn allowed_hosts(env: Option<&str>, public_url: Option<&str>) -> Vec<String> {
    let public = public_url.and_then(uri_host);
    let mut hosts: Vec<String> = Vec::new();
    for entry in env.unwrap_or_default().split(',').map(str::trim) {
        if entry.is_empty() {
            continue;
        }
        if let Some(host) = uri_host(entry) {
            hosts.push(host);
        } else {
            tracing::warn!(
                entry = %shown(HeaderValue::from_str(entry).ok().as_ref()),
                "BEACON_ALLOWED_HOSTS entry names no host, skipped"
            );
        }
    }
    hosts.extend(public);
    hosts.sort();
    hosts.dedup();
    hosts
}

/// The host name a URL, `host:port` or bare name gives, normalized
fn uri_host(value: &str) -> Option<String> {
    let uri = value.trim().parse::<Uri>().ok()?;
    let host = host_name(uri.host()?);
    (!host.is_empty()).then_some(host)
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

/// The host names a gateway on loopback answers to
#[derive(Debug, Clone)]
pub struct HostWhitelist {
    /// The loopback address it listens on
    listen: String,
    /// Further names (see [`allowed_hosts`]), normalized
    extra: Vec<String>,
}

impl HostWhitelist {
    /// The names for a gateway listening on `listen`, plus `extra`
    #[must_use]
    pub fn new(listen: &str, extra: &[String]) -> Self {
        Self {
            listen: host_name(listen),
            extra: extra.iter().map(|host| host_name(host)).collect(),
        }
    }

    /// Whether a request naming `host` may reach the gateway
    ///
    /// That is `localhost`, `127.0.0.1` and `::1` on any port, the listen
    /// address, and the extra names
    #[must_use]
    pub fn allows(&self, host: &str) -> bool {
        let name = host_name(host);
        matches!(name.as_str(), "localhost" | "127.0.0.1" | "::1")
            || name == self.listen
            || self.extra.contains(&name)
    }
}

/// Refuse a request for any host name but the gateway's own loopback names
///
/// See [`HostWhitelist::allows`]. A page that rebinds its domain name to
/// 127.0.0.1 reaches the gateway under that name, so this stops it. Only
/// applied when the gateway listens on loopback; a request with no `Host`
/// (which no browser sends) goes ahead
///
/// # Errors
///
/// Returns `403 Forbidden` for such a request
pub async fn loopback_host_guard(
    State(whitelist): State<std::sync::Arc<HostWhitelist>>,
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
    if let Some(host) = host.filter(|host| !whitelist.allows(host)) {
        tracing::warn!(
            path = %req.uri().path(),
            host = %shown(HeaderValue::from_str(&host).ok().as_ref()),
            "refused a request for a host name this gateway does not answer; \
             add it to BEACON_ALLOWED_HOSTS if a tunnel or proxy forwards it here"
        );
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(req).await)
}

/// The CORS layer for `configured` origins; `*` among them allows any
///
/// A preflight is answered with the headers it asks for rather than `*`,
/// because browsers never let `*` cover `Authorization`, which a client
/// sends the gateway's API key in. The origin check is what gates access,
/// so echoing the requested headers back opens nothing further
pub fn cors_layer(configured: Option<Vec<String>>) -> CorsLayer {
    let layer = CorsLayer::new()
        .allow_methods(Any)
        .allow_headers(AllowHeaders::mirror_request());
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
        let whitelist = HostWhitelist::new("127.0.0.1", &[]);
        for host in [
            "localhost",
            "localhost:18790",
            "127.0.0.1:18790",
            "[::1]:18790",
            "[::1]",
            "LOCALHOST:3000",
        ] {
            assert!(whitelist.allows(host), "{host}");
        }
        for host in [
            "evil.example",
            "evil.example:18790",
            "127.0.0.1.evil.example",
            "192.0.2.10:18790",
        ] {
            assert!(!whitelist.allows(host), "{host}");
        }
        assert!(HostWhitelist::new("127.0.0.2", &[]).allows("127.0.0.2:18790"));
    }

    #[test]
    fn a_tunnel_name_can_be_whitelisted() {
        let hosts = allowed_hosts(
            Some(" Gateway.Example.com , other.example:8443,,"),
            Some("https://beacon.example.com/hooks"),
        );
        assert_eq!(
            hosts,
            ["beacon.example.com", "gateway.example.com", "other.example"]
        );
        assert!(allowed_hosts(None, None).is_empty());
        assert!(allowed_hosts(Some(""), Some("not a url")).is_empty());

        // URLs give their host, and entries with none are skipped
        assert_eq!(
            allowed_hosts(
                Some("https://Tunnel.Example.com/, http://[2001:db8::1]:8080, /path, https://"),
                None
            ),
            ["2001:db8::1", "tunnel.example.com"]
        );

        let whitelist = HostWhitelist::new("127.0.0.1", &hosts);
        assert!(whitelist.allows("beacon.example.com"));
        assert!(whitelist.allows("BEACON.example.com:443"));
        assert!(whitelist.allows("other.example:8443"));
        assert!(!whitelist.allows("evil.example"));
    }

    #[test]
    fn a_same_origin_request_matches_host_and_port() {
        let headers = |origin: &str, host: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(ORIGIN, HeaderValue::from_str(origin).unwrap());
            headers.insert(HOST, HeaderValue::from_str(host).unwrap());
            headers
        };
        let hosts = vec!["beacon.example.com".to_string()];
        assert!(same_origin(
            &headers("http://192.0.2.10:18790", "192.0.2.10:18790"),
            &[]
        ));
        assert!(same_origin(
            &headers("http://localhost:18790", "localhost:18790"),
            &[]
        ));
        assert!(same_origin(
            &headers("https://Beacon.Example.com", "beacon.example.com"),
            &hosts
        ));
        assert!(!same_origin(
            &headers("https://evil.example", "beacon.example.com"),
            &hosts
        ));
        assert!(!same_origin(
            &headers("http://192.0.2.10:3000", "192.0.2.10:18790"),
            &[]
        ));
        assert!(!same_origin(&HeaderMap::new(), &hosts));
        // A rebound name matches itself, so it never counts
        assert!(!same_origin(
            &headers("http://rebound.example:18790", "rebound.example:18790"),
            &hosts
        ));
        // A `Host` without a port matches only the page scheme's default port
        assert!(same_origin(
            &headers("http://beacon.example.com", "beacon.example.com"),
            &hosts
        ));
        assert!(!same_origin(
            &headers("https://beacon.example.com:8443", "beacon.example.com"),
            &hosts
        ));
        // An explicit port matches the page's effective one
        assert!(same_origin(
            &headers("https://beacon.example.com", "beacon.example.com:443"),
            &hosts
        ));
        assert!(!same_origin(
            &headers("https://beacon.example.com", "beacon.example.com:80"),
            &hosts
        ));
        assert!(same_origin(
            &headers("http://[::1]:18790", "[::1]:18790"),
            &[]
        ));
        // Only web pages count
        assert!(!same_origin(
            &headers("ftp://192.0.2.10:18790", "192.0.2.10:18790"),
            &[]
        ));
        assert!(!same_origin(&headers("null", "192.0.2.10:18790"), &[]));
    }

    #[test]
    fn a_long_header_is_cut_short_in_logs() {
        let long = HeaderValue::from_str(&"a".repeat(500)).unwrap();
        assert_eq!(shown(Some(&long)).len(), 64 + 3);
        assert_eq!(shown(Some(&HeaderValue::from_static("short"))), "short");
        assert_eq!(shown(None), "-");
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
        assert!(socket_origin_allowed(None, &[], &HeaderMap::new()));
        assert!(socket_origin_allowed(
            None,
            &[],
            &with_origin("https://beacon.omni.dev")
        ));
        assert!(!socket_origin_allowed(
            None,
            &[],
            &with_origin("https://evil.example")
        ));

        // Same-origin counts only under a name no page can rebind
        let mut lan = with_origin("http://192.0.2.10:18790");
        lan.insert(HOST, HeaderValue::from_static("192.0.2.10:18790"));
        assert!(socket_origin_allowed(None, &[], &lan));
        let mut rebound = with_origin("http://rebound.example:18790");
        rebound.insert(HOST, HeaderValue::from_static("rebound.example:18790"));
        assert!(!socket_origin_allowed(None, &[], &rebound));
        assert!(socket_origin_allowed(
            None,
            &["rebound.example".to_string()],
            &rebound
        ));
    }

    #[test]
    fn channel_servers_listen_where_the_api_does() {
        assert_eq!(Listen::new(None, false).host, LOOPBACK);
        assert_eq!(Listen::default().host, LOOPBACK);
        assert_eq!(Listen::new(None, true).host, ALL_INTERFACES);
        assert_eq!(Listen::new(Some("192.0.2.10"), false).host, "192.0.2.10");
        assert_eq!(Listen::new(None, false).address(8090), "127.0.0.1:8090");
        assert_eq!(Listen::new(Some("::1"), false).address(8090), "[::1]:8090");
        assert_eq!(
            Listen::new(Some("[::1]"), false).address(8090),
            "[::1]:8090"
        );
    }

    #[tokio::test]
    async fn an_unguarded_channel_server_binds_loopback_only() {
        let listener = Listen::default().bind("test", 0).await.unwrap();
        assert!(listener.local_addr().unwrap().ip().is_loopback());
    }

    #[test]
    fn an_unguarded_channel_server_warns_wherever_it_listens() {
        let loopback = Listen::default().warning().unwrap();
        assert!(loopback.contains("tunnel or reverse proxy"));
        let open = Listen::new(Some("0.0.0.0"), false).warning().unwrap();
        assert!(open.contains("network you trust"));
        assert_eq!(Listen::new(None, true).warning(), None);
        assert_eq!(Listen::new(Some("127.0.0.1"), true).warning(), None);
        // Loopback set on purpose, say behind a same-machine proxy
        assert_eq!(Listen::new(Some("127.0.0.1"), false).warning(), None);
    }
}
