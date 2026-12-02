package serve

import (
	"mime"
	"net"
	"net/http"
	"net/url"
	"os"
	"strings"
)

// contentSecurityPolicy is intentionally strict while still allowing the
// single-file UI: it ships inline <script>/<style> and inline SVG/data URLs.
// frame-ancestors' none (with X-Frame-Options) blocks clickjacking.
const contentSecurityPolicy = "default-src 'self'; " +
	"script-src 'self' 'unsafe-inline'; " +
	"style-src 'self' 'unsafe-inline'; " +
	"img-src 'self' data: blob:; " +
	"font-src 'self' data:; " +
	"connect-src 'self'; " +
	"media-src 'self' data: blob:; " +
	"object-src 'none'; " +
	"base-uri 'none'; " +
	"form-action 'self'; " +
	"frame-ancestors 'none'"

// securityHeadersMiddleware adds hardening headers to every response.
func (s *Server) securityHeadersMiddleware(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		h := w.Header()
		h.Set("X-Frame-Options", "DENY")
		h.Set("X-Content-Type-Options", "nosniff")
		h.Set("Referrer-Policy", "no-referrer")
		h.Set("Content-Security-Policy", contentSecurityPolicy)
		next.ServeHTTP(w, r)
	})
}

// hostMiddleware rejects requests whose Host header is not one of the names
// this server is reachable as. This defeats DNS-rebinding attacks where an
// attacker-controlled domain resolves to the LAN address of a tern server.
//
// When the request has no listener information (direct handler unit tests via
// httptest.NewRequest), validation is skipped so those tests keep working.
func (s *Server) hostMiddleware(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !s.validHost(r) {
			writeError(w, http.StatusForbidden, "invalid Host header")
			return
		}
		next.ServeHTTP(w, r)
	})
}

func (s *Server) validHost(r *http.Request) bool {
	host := strings.TrimSpace(r.Host)
	if host == "" {
		// HTTP/1.0 clients may omit Host entirely; nothing to rebind.
		return true
	}
	addr, ok := r.Context().Value(http.LocalAddrContextKey).(*net.TCPAddr)
	if !ok || addr == nil {
		// No real listener behind this request (unit tests, middleware reuse).
		return true
	}

	hostname := hostOnly(host)
	for _, allowed := range s.allowedHosts {
		if strings.EqualFold(strings.TrimSpace(allowed), hostname) ||
			strings.EqualFold(strings.TrimSpace(allowed), host) {
			return true
		}
	}
	if strings.EqualFold(hostname, "localhost") {
		return true
	}
	// Also accept this machine's own hostname (and the common .local form)
	// so `tern serve` stays reachable by name on a LAN.
	if own, err := os.Hostname(); err == nil {
		own = strings.TrimSpace(own)
		if own != "" {
			if strings.EqualFold(hostname, own) || strings.EqualFold(hostname, own+".local") {
				return true
			}
		}
	}
	ip := net.ParseIP(strings.Trim(hostname, "[]"))
	if ip == nil {
		return false
	}
	if ip.IsLoopback() {
		return true
	}
	if local := addr.IP; local != nil {
		if local.IsUnspecified() {
			// Bound to a wildcard address: accept only actual local
			// interface addresses (never arbitrary external names).
			for _, lan := range LANAddresses() {
				if parsed := net.ParseIP(lan); parsed != nil && parsed.Equal(ip) {
					return true
				}
			}
			return false
		}
		return ip.Equal(local)
	}
	return false
}

// hostOnly strips an optional port from a Host header value.
func hostOnly(host string) string {
	if h, _, err := net.SplitHostPort(host); err == nil {
		return h
	}
	return strings.Trim(host, "[]")
}

// csrfMiddleware enforces same-origin semantics on state-changing /api calls.
// Browsers send Origin/Sec-Fetch-Site on cross-site requests; requiring JSON
// content types additionally blocks simple form posts that cannot set custom
// headers.
func (s *Server) csrfMiddleware(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !strings.HasPrefix(r.URL.Path, "/api/") || !isMutationMethod(r.Method) {
			next.ServeHTTP(w, r)
			return
		}

		switch site := strings.ToLower(strings.TrimSpace(r.Header.Get("Sec-Fetch-Site"))); site {
		case "", "same-origin", "none":
			// Allowed: same-origin browsers, address-bar requests, non-browser
			// clients that do not send Fetch Metadata.
		default:
			writeError(w, http.StatusForbidden, "cross-site request rejected")
			return
		}

		if origin := strings.TrimSpace(r.Header.Get("Origin")); origin != "" {
			if strings.EqualFold(origin, "null") {
				writeError(w, http.StatusForbidden, "cross-site request rejected")
				return
			}
			u, err := url.Parse(origin)
			if err != nil || u.Host == "" || !sameHost(u.Host, r.Host) {
				writeError(w, http.StatusForbidden, "cross-origin request rejected")
				return
			}
		}

		if requestHasBody(r) {
			mediaType, _, err := mime.ParseMediaType(strings.TrimSpace(r.Header.Get("Content-Type")))
			if err != nil || !strings.EqualFold(mediaType, "application/json") {
				writeError(w, http.StatusUnsupportedMediaType, "Content-Type must be application/json")
				return
			}
		}

		next.ServeHTTP(w, r)
	})
}

func isMutationMethod(method string) bool {
	switch method {
	case http.MethodPost, http.MethodPut, http.MethodPatch, http.MethodDelete:
		return true
	default:
		return false
	}
}

// requestHasBody reports whether the request carries a body. ContentLength is
// -1 for chunked bodies, which must also be validated.
func requestHasBody(r *http.Request) bool {
	return r.ContentLength != 0
}

// sameHost compares two authority values, tolerating a missing default port.
func sameHost(a, b string) bool {
	ha, pa := splitAuthority(a)
	hb, pb := splitAuthority(b)
	if !strings.EqualFold(ha, hb) {
		return false
	}
	if pa == "" || pb == "" {
		return true
	}
	return pa == pb
}

func splitAuthority(authority string) (host, port string) {
	authority = strings.TrimSpace(authority)
	if h, p, err := net.SplitHostPort(authority); err == nil {
		return h, p
	}
	return strings.Trim(authority, "[]"), ""
}
