//! Transport hardening for `tern serve`.
//!
//! Ported from Go's `internal/serve/security.go`. Three independent guards are
//! applied to every request:
//!
//! * [`HostPolicy`] validates the `Host` header against loopback names, local
//!   interface addresses, the machine's own hostname, and any explicitly
//!   configured names. This defeats DNS-rebinding attacks.
//! * [`csrf_check`] enforces same-origin semantics on state-changing `/api/*`
//!   calls and requires `application/json` for requests that carry a body.
//! * [`add_security_headers`] adds CSP, frame, MIME-sniffing, and referrer
//!   headers.
//!
//! Theme CSS is passed through [`tern_theme::sanitize_theme_css`] before it is
//! either injected into the single-file UI or served from `/theme.css`.

use std::net::IpAddr;

use http::header::{CONTENT_LENGTH, CONTENT_TYPE, HOST, ORIGIN, TRANSFER_ENCODING};
use http::{HeaderMap, Method, StatusCode};

use crate::auth::lan_addresses;

/// Strict CSP for the single-file UI.
///
/// The UI ships inline `<script>`/`<style>` and inline SVG/data URLs, so
/// `'unsafe-inline'` is required for scripts and styles. Everything else is
/// locked down: no frames, no objects, no base URI, same-origin connections.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; \
     script-src 'self' 'unsafe-inline'; \
     style-src 'self' 'unsafe-inline'; \
     img-src 'self' data: blob:; \
     font-src 'self' data:; \
     connect-src 'self'; \
     media-src 'self' data: blob:; \
     object-src 'none'; \
     base-uri 'none'; \
     form-action 'self'; \
     frame-ancestors 'none'";

/// Adds the hardening headers to every response.
pub fn add_security_headers(headers: &mut HeaderMap) {
    headers.insert("x-frame-options", http::HeaderValue::from_static("DENY"));
    headers.insert(
        "x-content-type-options",
        http::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        "referrer-policy",
        http::HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        "content-security-policy",
        http::HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
}

/// Validates the `Host` header of an incoming request.
#[derive(Debug, Clone)]
pub struct HostPolicy {
    allowed: Vec<String>,
    hostname: Option<String>,
    lan: Vec<String>,
}

impl HostPolicy {
    /// Builds a policy from user-configured hostnames.
    ///
    /// Loopback names and local interface addresses are always accepted.
    pub fn new(allowed_hosts: impl IntoIterator<Item = String>) -> Self {
        let allowed = allowed_hosts
            .into_iter()
            .map(|host| host.trim().to_ascii_lowercase())
            .filter(|host| !host.is_empty())
            .collect();
        let hostname = local_hostname();
        let lan = lan_addresses();
        Self {
            allowed,
            hostname,
            lan,
        }
    }

    /// The configured allow-list.
    pub fn allowed(&self) -> &[String] {
        &self.allowed
    }

    /// Reports whether `host` (an authority such as `example:8080`) is valid.
    pub fn is_valid(&self, host: &str) -> bool {
        let host = host.trim();
        if host.is_empty() {
            // HTTP/1.0 clients may omit Host entirely; nothing to rebind.
            return true;
        }
        let lower = host.to_ascii_lowercase();
        let hostname = host_only(host).to_ascii_lowercase();

        for allowed in &self.allowed {
            if *allowed == lower || *allowed == hostname {
                return true;
            }
        }
        if hostname == "localhost" {
            return true;
        }
        if let Some(own) = &self.hostname {
            let own = own.to_ascii_lowercase();
            if hostname == own || hostname == format!("{own}.local") {
                return true;
            }
        }
        if self
            .lan
            .iter()
            .any(|address| address.eq_ignore_ascii_case(&hostname))
        {
            return true;
        }
        let Ok(ip) = hostname.parse::<IpAddr>() else {
            return false;
        };
        is_local_ip(ip)
    }
}

impl Default for HostPolicy {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

fn local_hostname() -> Option<String> {
    static HOSTNAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOSTNAME.get_or_init(discover_hostname).clone()
}

fn discover_hostname() -> Option<String> {
    if let Ok(name) = std::env::var("HOSTNAME") {
        let name = name.trim();
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    if let Ok(name) = std::env::var("COMPUTERNAME") {
        let name = name.trim();
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    let output = std::process::Command::new("hostname").output().ok()?;
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// Reports whether `ip` belongs to the local machine or a private network.
///
/// Rejecting public names is what blocks DNS rebinding: an attacker-controlled
/// domain must resolve to a local address, but the browser still sends the
/// attacker's *name* in the Host header, never an IP literal.
pub fn is_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_private()
                || ip.is_link_local()
                // 100.64.0.0/10 carrier-grade NAT.
                || (ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1]))
        }
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                // Unique local addresses fc00::/7.
                || (ip.segments()[0] & 0xfe00) == 0xfc00
                // Link-local fe80::/10.
                || (ip.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Strips an optional port from a `Host` header value.
pub fn host_only(host: &str) -> &str {
    let host = host.trim();
    if let Some(stripped) = host.strip_prefix('[')
        && let Some(end) = stripped.find(']')
    {
        return &stripped[..end];
    }
    match host.rsplit_once(':') {
        Some((name, port))
            if !name.contains(':') && port.chars().all(|character| character.is_ascii_digit()) =>
        {
            name
        }
        _ => host,
    }
}

/// Splits an authority into `(host, port)`.
pub fn split_authority(authority: &str) -> (String, String) {
    let authority = authority.trim();
    if let Some(stripped) = authority.strip_prefix('[')
        && let Some((host, rest)) = stripped.split_once(']')
    {
        let port = rest.trim_start_matches(':').trim().to_string();
        return (host.to_string(), port);
    }
    match authority.rsplit_once(':') {
        Some((host, port))
            if !host.contains(':') && port.chars().all(|character| character.is_ascii_digit()) =>
        {
            (host.to_string(), port.to_string())
        }
        _ => (authority.to_string(), String::new()),
    }
}

/// Compares two authorities, tolerating a missing default port.
pub fn same_host(left: &str, right: &str) -> bool {
    let (left_host, left_port) = split_authority(left);
    let (right_host, right_port) = split_authority(right);
    if !left_host.eq_ignore_ascii_case(&right_host) {
        return false;
    }
    if left_port.is_empty() || right_port.is_empty() {
        return true;
    }
    left_port == right_port
}

/// Extracts the authority from an `Origin` header value.
///
/// Returns `None` for `null`, malformed values, and non-HTTP(S) schemes.
pub fn origin_authority(origin: &str) -> Option<String> {
    let origin = origin.trim();
    if origin.eq_ignore_ascii_case("null") {
        return None;
    }
    let rest = strip_scheme(origin)?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(authority.to_string())
}

fn strip_scheme(origin: &str) -> Option<&str> {
    let lower = origin.to_ascii_lowercase();
    if lower.starts_with("http://") {
        return Some(&origin[7..]);
    }
    if lower.starts_with("https://") {
        return Some(&origin[8..]);
    }
    None
}

/// Method types that mutate server state.
pub fn is_mutation_method(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

/// Reports whether a request carries a body.
pub fn request_has_body(headers: &HeaderMap) -> bool {
    if let Some(value) = headers.get(CONTENT_LENGTH) {
        return value
            .to_str()
            .map(|value| value.trim() != "0")
            .unwrap_or(true);
    }
    headers.contains_key(TRANSFER_ENCODING)
}

/// Enforces same-origin semantics for state-changing API calls.
///
/// The check rejects:
///
/// * `Sec-Fetch-Site: cross-site` and `same-site`;
/// * an `Origin` header whose host does not match the request `Host`;
/// * `Origin: null`;
/// * requests with a body that are not `application/json` (the sole
///   exception is `audio/*` on `POST /api/transcribe`).
pub fn csrf_check(
    method: &Method,
    headers: &HeaderMap,
    host: &str,
) -> Result<(), (StatusCode, &'static str)> {
    csrf_check_with_body(method, headers, host, request_has_body(headers), "")
}

/// [`csrf_check`] with an explicit body-presence flag and request path.
///
/// HTTP clients sometimes send a body without a `Content-Length` header (for
/// example when the transport knows the exact size). The middleware passes the
/// body size hint here so those requests are still validated. `path` scopes the
/// `audio/*` exception to `POST /api/transcribe`; all other mutating API calls
/// on any path must send JSON.
pub fn csrf_check_with_body(
    method: &Method,
    headers: &HeaderMap,
    host: &str,
    has_body: bool,
    path: &str,
) -> Result<(), (StatusCode, &'static str)> {
    if !is_mutation_method(method) {
        return Ok(());
    }

    if let Some(site) = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
    {
        let site = site.trim().to_ascii_lowercase();
        if !matches!(site.as_str(), "" | "same-origin" | "none") {
            return Err((StatusCode::FORBIDDEN, "cross-site request rejected"));
        }
    }

    if let Some(origin) = headers.get(ORIGIN).and_then(|value| value.to_str().ok()) {
        let origin = origin.trim();
        if origin.eq_ignore_ascii_case("null") {
            return Err((StatusCode::FORBIDDEN, "cross-site request rejected"));
        }
        let Some(authority) = origin_authority(origin) else {
            return Err((StatusCode::FORBIDDEN, "cross-origin request rejected"));
        };
        if !same_host(&authority, host) {
            return Err((StatusCode::FORBIDDEN, "cross-origin request rejected"));
        }
    }

    if has_body {
        let media_type = headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.split(';').next().unwrap_or("").trim())
            .unwrap_or("");
        let json = media_type.eq_ignore_ascii_case("application/json");
        // Raw audio uploads are only accepted by the transcription endpoint.
        // Every other mutating API call stays JSON-only as defence in depth.
        let audio = path == "/api/transcribe"
            && *method == Method::POST
            && (media_type.to_ascii_lowercase().starts_with("audio/")
                || media_type.eq_ignore_ascii_case("application/octet-stream"));
        if !json && !audio {
            return Err((
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content-Type must be application/json or audio/*",
            ));
        }
    }
    Ok(())
}

/// Returns the host authority of a request, or an empty string.
pub fn request_host(headers: &HeaderMap) -> String {
    headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Sanitizes theme CSS for inline injection or delivery.
pub fn sanitize_theme_css(css: &str) -> String {
    tern_theme::sanitize_theme_css(css)
}

/// Escapes a CSS payload for use inside a `<style>` element.
///
/// This is a defence-in-depth wrapper around [`sanitize_theme_css`]: the
/// sanitizer already neutralises `</style>` and `<script`, but the closing
/// sequence is escaped once more before interpolation.
pub fn escape_style_text(css: &str) -> String {
    sanitize_theme_css(css).replace("</style", "<\\/style")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_policy_accepts_loopback_and_rejects_rebinding_names() {
        let policy = HostPolicy::new(vec!["tern.example".to_string()]);
        assert!(policy.is_valid("localhost"));
        assert!(policy.is_valid("localhost:8080"));
        assert!(policy.is_valid("127.0.0.1:3000"));
        assert!(policy.is_valid("[::1]:3000"));
        assert!(policy.is_valid("192.168.1.10:8080"));
        assert!(policy.is_valid("tern.example"));
        assert!(policy.is_valid("tern.example:443"));
        assert!(!policy.is_valid("rebind.evil.example"));
        assert!(!policy.is_valid("8.8.8.8"));
    }

    #[test]
    fn authority_helpers_handle_ipv6() {
        assert_eq!(host_only("[::1]:8080"), "::1");
        assert_eq!(host_only("example.com:80"), "example.com");
        assert_eq!(split_authority("[::1]:8080"), ("::1".into(), "8080".into()));
        assert!(same_host("Example.com:80", "example.com"));
        assert!(!same_host("example.com:80", "example.com:81"));
    }

    #[test]
    fn origin_requires_http_scheme() {
        assert_eq!(
            origin_authority("http://127.0.0.1:8080"),
            Some("127.0.0.1:8080".to_string())
        );
        assert_eq!(origin_authority("null"), None);
        assert_eq!(origin_authority("file:///tmp"), None);
        assert_eq!(origin_authority("http://user@host"), None);
    }

    #[test]
    fn csrf_rejects_cross_site_and_non_json_bodies() {
        let headers = HeaderMap::new();
        assert!(csrf_check(&Method::GET, &headers, "localhost").is_ok());

        let mut headers = HeaderMap::new();
        headers.insert("sec-fetch-site", "cross-site".parse().unwrap());
        assert_eq!(
            csrf_check(&Method::POST, &headers, "localhost"),
            Err((StatusCode::FORBIDDEN, "cross-site request rejected"))
        );

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, "5".parse().unwrap());
        headers.insert(CONTENT_TYPE, "text/plain".parse().unwrap());
        assert_eq!(
            csrf_check(&Method::POST, &headers, "localhost"),
            Err((
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content-Type must be application/json or audio/*"
            ))
        );
    }

    #[test]
    fn csrf_allows_audio_only_for_transcribe() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, "5".parse().unwrap());
        headers.insert(CONTENT_TYPE, "audio/webm".parse().unwrap());
        assert!(
            csrf_check_with_body(
                &Method::POST,
                &headers,
                "localhost",
                true,
                "/api/transcribe"
            )
            .is_ok()
        );
        assert_eq!(
            csrf_check_with_body(&Method::POST, &headers, "localhost", true, "/api/model"),
            Err((
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content-Type must be application/json or audio/*"
            ))
        );
    }

    #[test]
    fn theme_css_escapes_style_close() {
        let escaped = escape_style_text(":root{--bg:#fff} </style><script>alert(1)</script>");
        assert!(!escaped.contains("</style"));
        assert!(!escaped.to_ascii_lowercase().contains("<script"));
    }
}
