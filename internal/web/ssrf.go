package web

import (
	"context"
	"fmt"
	"net"
	"net/http"
	"net/netip"
	"net/url"
	"strings"
	"time"
)

const (
	// maxSafeRedirects is the redirect budget for the shared safe client.
	maxSafeRedirects = 10
	// safeResponseHeaderTimeout bounds how long a server may take to send
	// response headers. It does not limit the time spent reading the body.
	safeResponseHeaderTimeout = 30 * time.Second
)

// blockedIPPrefixes lists address ranges that are never valid SSRF targets,
// even though some of them are technically global unicast addresses.
var blockedIPPrefixes = []netip.Prefix{
	netip.MustParsePrefix("0.0.0.0/8"),       // unspecified / "this network"
	netip.MustParsePrefix("100.64.0.0/10"),   // carrier-grade NAT
	netip.MustParsePrefix("192.0.0.0/24"),    // IETF protocol assignments
	netip.MustParsePrefix("192.0.2.0/24"),    // TEST-NET-1
	netip.MustParsePrefix("198.18.0.0/15"),   // benchmarking
	netip.MustParsePrefix("198.51.100.0/24"), // TEST-NET-2
	netip.MustParsePrefix("203.0.113.0/24"),  // TEST-NET-3
	netip.MustParsePrefix("240.0.0.0/4"),     // reserved + broadcast
	netip.MustParsePrefix("2001:db8::/32"),   // documentation
	netip.MustParsePrefix("100::/64"),        // discard-only
	netip.MustParsePrefix("2001:10::/28"),    // ORCHID
}

// NewSafeHTTPClient returns an HTTP client whose dialer resolves and validates
// every destination IP, then connects to the validated address directly. It is
// safe to use with untrusted URLs: loopback, private, link-local, metadata,
// multicast, and reserved destinations are rejected on both the initial
// request and every redirect hop.
func NewSafeHTTPClient(timeout time.Duration) *http.Client {
	transport := &http.Transport{
		// Do not honor environment proxies here: a proxy would receive the
		// target hostname without this package being able to validate the
		// resolved destination IPs.
		Proxy:                 nil,
		DialContext:           SafeDialContext,
		ForceAttemptHTTP2:     true,
		MaxIdleConns:          32,
		MaxIdleConnsPerHost:   8,
		IdleConnTimeout:       90 * time.Second,
		TLSHandshakeTimeout:   10 * time.Second,
		ExpectContinueTimeout: 1 * time.Second,
		ResponseHeaderTimeout: safeResponseHeaderTimeout,
	}

	return &http.Client{
		Timeout:   timeout,
		Transport: transport,
		CheckRedirect: func(req *http.Request, via []*http.Request) error {
			if len(via) > maxSafeRedirects {
				return fmt.Errorf("web: stopped after %d redirects", maxSafeRedirects)
			}
			if req.URL == nil {
				return fmt.Errorf("web: redirect without a URL")
			}
			return CheckSafeURL(req.URL.String())
		},
	}
}

// CheckSafeURL performs cheap, non-DNS validation of a URL before it is used
// for a network request. It requires an http or https scheme, a non-empty host,
// and rejects literal loopback/private/link-local/metadata addresses as well as
// obvious local hostnames. DNS names are fully resolved and validated by
// SafeDialContext before any connection is made.
func CheckSafeURL(rawURL string) error {
	parsed, err := url.Parse(strings.TrimSpace(rawURL))
	if err != nil {
		return fmt.Errorf("web: invalid URL %q: %w", rawURL, err)
	}

	switch strings.ToLower(parsed.Scheme) {
	case "http", "https":
	case "":
		return fmt.Errorf("web: invalid URL %q: missing scheme (want http or https)", rawURL)
	default:
		return fmt.Errorf("web: invalid URL %q: unsupported scheme %q (want http or https)", rawURL, parsed.Scheme)
	}

	host := parsed.Hostname()
	if host == "" {
		return fmt.Errorf("web: invalid URL %q: missing host", rawURL)
	}

	if ip, err := netip.ParseAddr(strings.TrimSuffix(host, ".")); err == nil {
		if err := checkPublicIP(ip); err != nil {
			return fmt.Errorf("web: unsafe URL %q: %w", rawURL, err)
		}
		return nil
	}

	normalized := strings.TrimSuffix(strings.ToLower(host), ".")
	if normalized == "localhost" ||
		strings.HasSuffix(normalized, ".localhost") ||
		strings.HasSuffix(normalized, ".local") {
		return fmt.Errorf("web: unsafe URL %q: local hostname %q is not allowed", rawURL, host)
	}
	return nil
}

// SafeDialContext resolves addr's host, validates every resolved IP, and dials
// a validated IP directly. Dialing the checked IP rather than re-resolving the
// hostname prevents DNS rebinding attacks.
func SafeDialContext(ctx context.Context, network, addr string) (net.Conn, error) {
	host, port, err := net.SplitHostPort(addr)
	if err != nil {
		return nil, fmt.Errorf("web: unsafe dial address %q: %w", addr, err)
	}
	if host == "" {
		return nil, fmt.Errorf("web: unsafe dial address %q: missing host", addr)
	}

	var ips []netip.Addr
	if literal, err := netip.ParseAddr(strings.TrimSuffix(host, ".")); err == nil {
		ips = []netip.Addr{literal}
	} else {
		resolved, err := net.DefaultResolver.LookupIPAddr(ctx, host)
		if err != nil {
			return nil, fmt.Errorf("web: resolve %q: %w", host, err)
		}
		if len(resolved) == 0 {
			return nil, fmt.Errorf("web: resolve %q: no addresses", host)
		}
		ips = make([]netip.Addr, 0, len(resolved))
		for _, entry := range resolved {
			ip, ok := netip.AddrFromSlice(entry.IP)
			if !ok {
				return nil, fmt.Errorf("web: resolve %q: invalid IP %v", host, entry.IP)
			}
			if entry.Zone != "" {
				ip = ip.WithZone(entry.Zone)
			}
			ips = append(ips, ip)
		}
	}

	for _, ip := range ips {
		if err := checkPublicIP(ip); err != nil {
			return nil, fmt.Errorf("web: refusing to connect to %q: %w", addr, err)
		}
	}

	dialer := &net.Dialer{Timeout: 30 * time.Second, KeepAlive: 30 * time.Second}
	var lastErr error
	for _, ip := range ips {
		target := net.JoinHostPort(ip.Unmap().String(), port)
		conn, err := dialer.DialContext(ctx, network, target)
		if err == nil {
			return conn, nil
		}
		lastErr = err
		if ctxErr := ctx.Err(); ctxErr != nil {
			return nil, ctxErr
		}
	}
	if lastErr == nil {
		lastErr = fmt.Errorf("no addresses to dial")
	}
	return nil, fmt.Errorf("web: dial %q: %w", addr, lastErr)
}

// checkPublicIP validates one resolved address after unmapping IPv4-mapped
// IPv6 addresses such as ::ffff:127.0.0.1.
func checkPublicIP(ip netip.Addr) error {
	if !ip.IsValid() {
		return fmt.Errorf("invalid IP address")
	}
	ip = ip.Unmap()

	if ip.IsLoopback() {
		return fmt.Errorf("loopback address %s is not allowed", ip)
	}
	if ip.IsUnspecified() {
		return fmt.Errorf("unspecified address %s is not allowed", ip)
	}
	if ip.IsPrivate() {
		return fmt.Errorf("private address %s is not allowed", ip)
	}
	if ip.IsLinkLocalUnicast() || ip.IsLinkLocalMulticast() {
		return fmt.Errorf("link-local address %s is not allowed", ip)
	}
	if ip.IsMulticast() || ip.IsInterfaceLocalMulticast() {
		return fmt.Errorf("multicast address %s is not allowed", ip)
	}
	if !ip.IsGlobalUnicast() {
		return fmt.Errorf("non-public address %s is not allowed", ip)
	}
	if ip.Is4() {
		for _, prefix := range blockedIPPrefixes {
			if prefix.Addr().Is4() && prefix.Contains(ip) {
				return fmt.Errorf("reserved address %s is not allowed", ip)
			}
		}
	} else {
		for _, prefix := range blockedIPPrefixes {
			if prefix.Addr().Is6() && prefix.Contains(ip) {
				return fmt.Errorf("reserved address %s is not allowed", ip)
			}
		}
	}
	return nil
}
