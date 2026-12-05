//! SSRF protection for outbound web requests.
//!
//! Ported from `internal/web/ssrf.go`. Two layers cooperate:
//!
//! 1. [`check_safe_url`] performs cheap, non-DNS validation of a URL: only
//!    http(s) is accepted, literal loopback/private/link-local addresses are
//!    rejected, and obvious local hostnames are refused.
//! 2. [`resolve_public_addrs`] resolves a hostname and validates **every**
//!    resolved address. Callers dial one of the returned addresses directly,
//!    so a later DNS answer cannot redirect the connection to a private IP
//!    (DNS rebinding).
//!
//! Redirects must be re-validated with [`check_safe_url`] and
//! [`resolve_public_addrs`] on every hop; [`crate::fetch`] does this.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use url::{Host, Url};

use crate::error::WebError;
use crate::net::canonicalize_host;

/// Performs cheap, non-DNS validation of a URL before it is used for a network
/// request.
///
/// It requires an http or https scheme, a non-empty host, and rejects literal
/// loopback/private/link-local/metadata addresses as well as obvious local
/// hostnames. DNS names are fully resolved and validated by
/// [`resolve_public_addrs`] before any connection is made.
pub fn check_safe_url(raw: &str) -> Result<Url, WebError> {
    let mut url = Url::parse(raw.trim()).map_err(|err| WebError::InvalidUrl {
        url: raw.to_string(),
        reason: err.to_string(),
    })?;

    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(WebError::InvalidUrl {
                url: raw.to_string(),
                reason: format!("unsupported scheme {other:?} (want http or https)"),
            });
        }
    }

    // Strip trailing dots before any host validation or DNS pinning. The URL
    // is rewritten too, so the host reqwest pins and the host hyper looks up
    // are always identical (`example.com.` cannot dodge the pin).
    canonicalize_host(&mut url)?;

    match url.host() {
        Some(Host::Ipv4(ip)) => {
            check_public_ip(IpAddr::V4(ip)).map_err(|reason| unsafe_url(raw, reason))?;
        }
        Some(Host::Ipv6(ip)) => {
            check_public_ip(IpAddr::V6(ip)).map_err(|reason| unsafe_url(raw, reason))?;
        }
        Some(Host::Domain(domain)) => {
            let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
            if normalized == "localhost"
                || normalized.ends_with(".localhost")
                || normalized.ends_with(".local")
            {
                return Err(WebError::UnsafeUrl {
                    url: raw.to_string(),
                    reason: format!("local hostname {domain:?} is not allowed"),
                });
            }
        }
        None => {
            return Err(WebError::InvalidUrl {
                url: raw.to_string(),
                reason: "missing host".to_string(),
            });
        }
    }

    Ok(url)
}

/// Validates one address after unmapping IPv4-mapped IPv6 addresses such as
/// `::ffff:127.0.0.1`.
pub fn check_public_ip(ip: IpAddr) -> Result<(), String> {
    match ip {
        IpAddr::V4(ip) => check_public_ipv4(ip),
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(mapped) => check_public_ipv4(mapped),
            None => check_public_ipv6(ip),
        },
    }
}

fn check_public_ipv4(ip: Ipv4Addr) -> Result<(), String> {
    let [a, b, c, _d] = ip.octets();
    let reject = |kind: &str| Err(format!("{kind} {ip} is not allowed"));

    if ip.is_loopback() {
        return reject("loopback address");
    }
    if ip.is_unspecified() {
        return reject("unspecified address");
    }
    if a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168) {
        return reject("private address");
    }
    if a == 169 && b == 254 {
        return reject("link-local address");
    }
    if (224..=239).contains(&a) {
        return reject("multicast address");
    }

    // Reserved, documentation, and benchmarking space.
    let reserved = a == 0
        || a >= 240
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113);
    if reserved {
        return reject("reserved address");
    }
    Ok(())
}

fn check_public_ipv6(ip: Ipv6Addr) -> Result<(), String> {
    let [s0, s1, s2, s3, ..] = ip.segments();
    let reject = |kind: &str| Err(format!("{kind} {ip} is not allowed"));

    if ip.is_loopback() {
        return reject("loopback address");
    }
    if ip.is_unspecified() {
        return reject("unspecified address");
    }
    if s0 & 0xff00 == 0xff00 {
        return reject("multicast address");
    }
    if s0 & 0xffc0 == 0xfe80 {
        return reject("link-local address");
    }
    if s0 & 0xfe00 == 0xfc00 {
        return reject("private address");
    }
    if s0 & 0xffc0 == 0xfec0 {
        return reject("site-local address");
    }

    let reserved = (s0 == 0x2001 && s1 == 0x0db8)                 // documentation
        || (s0 == 0x0100 && s1 == 0 && s2 == 0 && s3 == 0)        // 100::/64 discard-only
        || (s0 == 0x2001 && (s1 & 0xfff0) == 0x0010)             // 2001:10::/28 ORCHID
        || (s0 == 0x0064 && s1 == 0xff9b); // 64:ff9b::/96 NAT64
    if reserved {
        return reject("reserved address");
    }

    // Only the global-unicast allocation (2000::/3) is considered public.
    if s0 & 0xe000 != 0x2000 {
        return reject("non-public address");
    }
    Ok(())
}

/// Resolves a URL's host and validates every resolved address.
///
/// The returned addresses are safe to dial directly. Domain hosts are resolved
/// with the system resolver but never trusted implicitly: a single private,
/// loopback, link-local, or reserved answer rejects the whole host.
pub async fn resolve_public_addrs(url: &Url) -> Result<Vec<SocketAddr>, WebError> {
    let port = url
        .port_or_known_default()
        .ok_or_else(|| WebError::InvalidUrl {
            url: url.to_string(),
            reason: "missing port".to_string(),
        })?;

    match url.host() {
        Some(Host::Ipv4(ip)) => {
            check_public_ip(IpAddr::V4(ip)).map_err(|reason| unsafe_url(url.as_str(), reason))?;
            Ok(vec![SocketAddr::new(IpAddr::V4(ip), port)])
        }
        Some(Host::Ipv6(ip)) => {
            check_public_ip(IpAddr::V6(ip)).map_err(|reason| unsafe_url(url.as_str(), reason))?;
            Ok(vec![SocketAddr::new(IpAddr::V6(ip), port)])
        }
        Some(Host::Domain(domain)) => {
            let host = domain.trim_end_matches('.');
            let resolved =
                tokio::net::lookup_host((host, port))
                    .await
                    .map_err(|err| WebError::Fetch {
                        url: url.to_string(),
                        reason: format!("resolve {host:?}: {err}"),
                    })?;
            let addrs: Vec<SocketAddr> = resolved.collect();
            if addrs.is_empty() {
                return Err(WebError::Fetch {
                    url: url.to_string(),
                    reason: format!("resolve {host:?}: no addresses"),
                });
            }
            for addr in &addrs {
                check_public_ip(addr.ip()).map_err(|reason| unsafe_url(url.as_str(), reason))?;
            }
            Ok(addrs)
        }
        None => Err(WebError::InvalidUrl {
            url: url.to_string(),
            reason: "missing host".to_string(),
        }),
    }
}

/// Splits `host:port`, resolves the host, and validates every resolved
/// address. Mirrors the Go `SafeDialContext` pre-flight checks.
pub async fn check_dial_addr(addr: &str) -> Result<Vec<SocketAddr>, WebError> {
    let (host, port) = split_host_port(addr)?;

    if let Ok(ip) = host.parse::<IpAddr>() {
        check_public_ip(ip).map_err(|reason| unsafe_url(addr, reason))?;
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    let resolved = tokio::net::lookup_host((host, port))
        .await
        .map_err(|err| WebError::Fetch {
            url: addr.to_string(),
            reason: format!("resolve {host:?}: {err}"),
        })?;
    let addrs: Vec<SocketAddr> = resolved.collect();
    if addrs.is_empty() {
        return Err(WebError::Fetch {
            url: addr.to_string(),
            reason: format!("resolve {host:?}: no addresses"),
        });
    }
    for resolved in &addrs {
        check_public_ip(resolved.ip()).map_err(|reason| unsafe_url(addr, reason))?;
    }
    Ok(addrs)
}

/// Splits a `host:port` dial address, supporting bracketed IPv6 literals.
fn split_host_port(addr: &str) -> Result<(&str, u16), WebError> {
    let addr = addr.trim();
    if let Ok(socket) = addr.parse::<SocketAddr>() {
        // Keep the literal form: re-split so the host slice borrows `addr`.
        let port = socket.port();
        let host = addr
            .rsplit_once(':')
            .map(|(host, _)| host.trim_start_matches('[').trim_end_matches(']'))
            .unwrap_or(addr);
        return Ok((host, port));
    }

    let (host, port) = addr.rsplit_once(':').ok_or_else(|| WebError::InvalidUrl {
        url: addr.to_string(),
        reason: "missing port in dial address".to_string(),
    })?;
    if host.is_empty() {
        return Err(WebError::InvalidUrl {
            url: addr.to_string(),
            reason: "missing host in dial address".to_string(),
        });
    }
    let port = port.parse::<u16>().map_err(|err| WebError::InvalidUrl {
        url: addr.to_string(),
        reason: format!("invalid port: {err}"),
    })?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    Ok((host, port))
}

fn unsafe_url(url: &str, reason: String) -> WebError {
    WebError::UnsafeUrl {
        url: url.to_string(),
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_safe_url_blocks_unsafe_targets() {
        let blocked = [
            "http://127.0.0.1/",
            "http://127.1.2.3/",
            "http://[::1]/",
            "http://10.0.0.1/",
            "http://172.16.5.4/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[fe80::1]/",
            "http://[fc00::1]/",
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://100.64.0.1/",
            "http://100.100.100.200/",
            "http://0.0.0.0/",
            "http://0.1.2.3/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:169.254.169.254]/",
            "http://224.0.0.1/",
            "http://255.255.255.255/",
            "http://192.0.2.10/",
            "http://198.18.0.1/",
            "http://198.51.100.7/",
            "http://203.0.113.5/",
            "http://localhost/",
            "http://localhost./",
            "http://foo.localhost/",
            "http://printer.local/",
            "ftp://example.com/file",
            "file:///etc/passwd",
            "https://",
            "not a url",
            "",
        ];
        for raw in blocked {
            assert!(
                check_safe_url(raw).is_err(),
                "check_safe_url({raw:?}) should be rejected"
            );
        }
    }

    #[test]
    fn check_safe_url_allows_public_targets() {
        let allowed = [
            "https://example.com/",
            "http://8.8.8.8/",
            "https://example.com:8443/path?q=1",
            "https://[2606:4700:4700::1111]/",
            "http://user:pass@example.com/",
        ];
        for raw in allowed {
            assert!(
                check_safe_url(raw).is_ok(),
                "check_safe_url({raw:?}) should be allowed: {:?}",
                check_safe_url(raw)
            );
        }
    }

    #[test]
    fn check_safe_url_canonicalizes_trailing_dot_hosts() {
        // `example.com.` resolves to the same addresses as `example.com`, but
        // the pinned reqwest resolver keys on the literal URL host. The URL
        // must be rewritten to the dot-stripped form so the pin still applies.
        for raw in ["http://example.com./", "https://example.com.:8443/x"] {
            let url = check_safe_url(raw).unwrap();
            assert_eq!(url.host_str(), Some("example.com"), "{raw}");
            assert!(
                !url.host_str().unwrap_or_default().ends_with('.'),
                "{raw} kept a trailing dot: {url}"
            );
        }
    }

    #[test]
    fn check_safe_url_rejects_loopback_with_userinfo() {
        assert!(check_safe_url("http://user:pass@127.0.0.1:8080/").is_err());
        assert!(check_safe_url("https://example.com:443/").is_ok());
    }

    #[test]
    fn mapped_ipv6_is_unmapped_before_validation() {
        assert!(check_safe_url("http://[::ffff:127.0.0.1]:443/").is_err());
        assert!(check_safe_url("http://[::ffff:169.254.169.254]/").is_err());
        assert!(check_safe_url("http://[::ffff:8.8.8.8]:443/").is_ok());
    }

    #[test]
    fn check_public_ip_rejects_special_ranges() {
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(check_public_ip(ip).unwrap_err().contains("loopback"));

        let ip: IpAddr = "10.1.2.3".parse().unwrap();
        assert!(check_public_ip(ip).unwrap_err().contains("private"));

        let ip: IpAddr = "169.254.169.254".parse().unwrap();
        assert!(check_public_ip(ip).unwrap_err().contains("link-local"));

        let ip: IpAddr = "fd00:ec2::254".parse().unwrap();
        assert!(check_public_ip(ip).unwrap_err().contains("private"));

        let ip: IpAddr = "fe80::1".parse().unwrap();
        assert!(check_public_ip(ip).unwrap_err().contains("link-local"));

        let ip: IpAddr = "ff02::1".parse().unwrap();
        assert!(check_public_ip(ip).unwrap_err().contains("multicast"));

        let ip: IpAddr = "2001:db8::1".parse().unwrap();
        assert!(check_public_ip(ip).unwrap_err().contains("reserved"));

        let ip: IpAddr = "2606:4700:4700::1111".parse().unwrap();
        assert!(check_public_ip(ip).is_ok());
    }

    #[tokio::test]
    async fn resolve_public_addrs_blocks_non_public_literals() {
        let addresses = [
            "http://127.0.0.1:80/",
            "http://10.0.0.1:80/",
            "http://172.16.0.1:443/",
            "http://192.168.0.1:443/",
            "http://169.254.169.254:80/",
            "http://100.64.0.1:80/",
            "http://0.0.0.0:80/",
            "http://[::1]:80/",
            "http://[fe80::1]:80/",
            "http://[fc00::1]:80/",
            "http://[::ffff:127.0.0.1]:80/",
            "http://[::ffff:169.254.169.254]:80/",
        ];
        for raw in addresses {
            let url = Url::parse(raw).unwrap();
            let err = resolve_public_addrs(&url)
                .await
                .expect_err(&format!("{raw} should be blocked"));
            let message = err.to_string();
            assert!(
                message.contains("not allowed"),
                "unexpected error for {raw}: {message}"
            );
        }
    }

    #[tokio::test]
    async fn resolve_public_addrs_rejects_hostnames_that_resolve_to_loopback() {
        // DNS answers are validated too, so `localhost` must not slip through
        // as a hostname even when the URL passes no IP literal.
        let url = Url::parse("http://localhost:8080/").unwrap();
        let err = resolve_public_addrs(&url)
            .await
            .expect_err("localhost resolves to loopback");
        assert!(err.to_string().contains("loopback"), "{err}");
    }

    #[tokio::test]
    async fn resolve_public_addrs_returns_validated_literal() {
        let url = Url::parse("http://8.8.8.8:8080/path").unwrap();
        let addrs = resolve_public_addrs(&url).await.unwrap();
        assert_eq!(addrs.len(), 1);
        assert_eq!(addrs[0].to_string(), "8.8.8.8:8080");
    }

    #[tokio::test]
    async fn check_dial_addr_blocks_non_public_addresses() {
        let addresses = [
            "127.0.0.1:80",
            "10.0.0.1:80",
            "172.16.0.1:443",
            "192.168.0.1:443",
            "169.254.169.254:80",
            "100.64.0.1:80",
            "0.0.0.0:80",
            "[::1]:80",
            "[fe80::1]:80",
            "[fc00::1]:80",
            "[::ffff:127.0.0.1]:80",
            "[::ffff:169.254.169.254]:80",
        ];
        for addr in addresses {
            let err = check_dial_addr(addr)
                .await
                .expect_err(&format!("{addr} should be blocked"));
            let message = err.to_string();
            assert!(
                message.contains("not allowed") || message.contains("unsafe"),
                "unexpected error for {addr}: {message}"
            );
        }
    }

    #[tokio::test]
    async fn check_dial_addr_requires_port() {
        assert!(check_dial_addr("127.0.0.1").await.is_err());
        assert!(check_dial_addr("[::1]").await.is_err());
        assert!(check_dial_addr("8.8.8.8:53").await.is_ok());
        assert!(check_dial_addr("8.8.8.8:notaport").await.is_err());
    }

    #[tokio::test]
    async fn check_dial_error_mentions_address() {
        let err = check_dial_addr("169.254.169.254:80").await.unwrap_err();
        assert!(err.to_string().contains("169.254.169.254"), "{err}");
    }
}
