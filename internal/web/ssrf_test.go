package web

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

func TestSSRFRegressionCheckSafeURL(t *testing.T) {
	blocked := []string{
		"http://127.0.0.1/",
		"http://127.1.2.3/",
		"http://[::1]/",
		"http://10.0.0.1/",
		"http://172.16.5.4/",
		"http://192.168.1.1/",
		"http://169.254.169.254/latest/meta-data/",
		"http://[fe80::1]/",
		"http://[fc00::1]/",
		"http://100.64.0.1/",
		"http://0.0.0.0/",
		"http://0.1.2.3/",
		"http://[::ffff:127.0.0.1]/",
		"http://[::ffff:169.254.169.254]/",
		"http://224.0.0.1/",
		"http://255.255.255.255/",
		"http://192.0.2.10/",
		"http://198.18.0.1/",
		"http://localhost/",
		"http://localhost./",
		"http://foo.localhost/",
		"http://printer.local/",
		"ftp://example.com/file",
		"file:///etc/passwd",
		"https://",
		"not a url",
	}
	for _, raw := range blocked {
		t.Run("blocked_"+raw, func(t *testing.T) {
			if err := CheckSafeURL(raw); err == nil {
				t.Fatalf("CheckSafeURL(%q) = nil, want error", raw)
			}
		})
	}

	allowed := []string{
		"https://example.com/",
		"http://8.8.8.8/",
		"https://example.com:8443/path?q=1",
		"https://[2606:4700:4700::1111]/",
	}
	for _, raw := range allowed {
		t.Run("allowed_"+raw, func(t *testing.T) {
			if err := CheckSafeURL(raw); err != nil {
				t.Fatalf("CheckSafeURL(%q) = %v, want nil", raw, err)
			}
		})
	}
}

func TestSSRFRegressionSafeDialBlocksNonPublicAddresses(t *testing.T) {
	addresses := []string{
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
	}
	for _, addr := range addresses {
		t.Run(addr, func(t *testing.T) {
			conn, err := SafeDialContext(context.Background(), "tcp", addr)
			if conn != nil {
				conn.Close()
			}
			if err == nil {
				t.Fatalf("SafeDialContext(%q) succeeded, want blocked error", addr)
			}
			if !strings.Contains(err.Error(), "not allowed") && !strings.Contains(err.Error(), "unsafe") {
				t.Fatalf("SafeDialContext(%q) error = %v, want an SSRF rejection", addr, err)
			}
		})
	}

	if _, err := SafeDialContext(context.Background(), "tcp", "127.0.0.1"); err == nil {
		t.Fatal("expected missing-port error")
	}
}

func TestSSRFRegressionSafeHTTPClientRevalidatesRedirects(t *testing.T) {
	client := NewSafeHTTPClient(time.Second)
	transport, ok := client.Transport.(*http.Transport)
	if !ok {
		t.Fatalf("transport = %T", client.Transport)
	}
	if transport.ResponseHeaderTimeout <= 0 {
		t.Fatal("ResponseHeaderTimeout must be set")
	}
	if client.CheckRedirect == nil {
		t.Fatal("CheckRedirect must be set")
	}

	for _, target := range []string{
		"http://127.0.0.1/secret",
		"http://10.1.2.3/secret",
		"http://169.254.169.254/latest/meta-data/",
		"http://[::ffff:127.0.0.1]/secret",
		"file:///etc/passwd",
	} {
		req, err := http.NewRequest(http.MethodGet, target, nil)
		if err != nil {
			t.Fatalf("NewRequest(%q): %v", target, err)
		}
		if err := client.CheckRedirect(req, []*http.Request{{}}); err == nil {
			t.Fatalf("redirect to %q was allowed", target)
		}
	}

	req, _ := http.NewRequest(http.MethodGet, "https://example.com/ok", nil)
	if err := client.CheckRedirect(req, []*http.Request{{}}); err != nil {
		t.Fatalf("public redirect rejected: %v", err)
	}

	tooMany := make([]*http.Request, maxSafeRedirects+1)
	for i := range tooMany {
		tooMany[i] = req
	}
	if err := client.CheckRedirect(req, tooMany); err == nil {
		t.Fatal("expected redirect limit error")
	}
}

func TestSSRFRegressionFetchBlocksLoopbackByDefault(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		t.Error("unsafe server was contacted")
	}))
	defer server.Close()

	_, err := Fetch(context.Background(), server.URL, FetchOptions{})
	if err == nil {
		t.Fatal("Fetch to loopback succeeded, want SSRF error")
	}
	if !strings.Contains(err.Error(), "loopback") {
		t.Fatalf("error = %v, want loopback rejection", err)
	}
}

func TestSSRFRegressionSearchRejectsUnsafeEndpoints(t *testing.T) {
	cases := []struct {
		backend string
		url     string
		key     string
	}{
		{BackendSearXNG, "http://127.0.0.1:8080", ""},
		{BackendSearXNG, "http://169.254.169.254/", ""},
		{BackendBrave, "http://10.0.0.1/search", "explicit"},
		{BackendTavily, "http://192.168.1.2/search", "explicit"},
		{BackendDuckDuckGo, "http://[::ffff:127.0.0.1]/", ""},
	}
	for _, tc := range cases {
		if _, err := NewSearcher(tc.backend, tc.url, tc.key, nil); err == nil {
			t.Fatalf("NewSearcher(%q, %q) allowed an unsafe endpoint", tc.backend, tc.url)
		}
	}

	direct := &DuckDuckGoSearcher{Endpoint: "http://127.0.0.1:9/"}
	if _, err := direct.Search(context.Background(), "query", 1); err == nil {
		t.Fatal("direct searcher with nil client allowed loopback")
	}
}

func TestSSRFRegressionSearchEnvKeysNotSentToCustomEndpoints(t *testing.T) {
	t.Setenv(EnvBraveAPIKey, "brave-env-secret")
	t.Setenv(EnvTavilyAPIKey, "tavily-env-secret")

	var braveToken, tavilyAuth, tavilyAPIKey string
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/brave":
			braveToken = r.Header.Get("X-Subscription-Token")
			io.WriteString(w, `{"web":{"results":[]}}`)
		case "/tavily":
			tavilyAuth = r.Header.Get("Authorization")
			var payload map[string]any
			body, _ := io.ReadAll(r.Body)
			if err := json.Unmarshal(body, &payload); err == nil {
				if v, ok := payload["api_key"].(string); ok {
					tavilyAPIKey = v
				}
			}
			io.WriteString(w, `{"results":[]}`)
		default:
			http.NotFound(w, r)
		}
	}))
	defer server.Close()

	brave, err := NewSearcher(BackendBrave, server.URL+"/brave", "", server.Client())
	if err != nil {
		t.Fatalf("NewSearcher brave: %v", err)
	}
	if _, err := brave.Search(context.Background(), "q", 1); err != nil {
		t.Fatalf("brave Search: %v", err)
	}
	if braveToken != "" {
		t.Fatalf("brave env key leaked to custom endpoint: %q", braveToken)
	}

	tavily, err := NewSearcher(BackendTavily, server.URL+"/tavily", "", server.Client())
	if err != nil {
		t.Fatalf("NewSearcher tavily: %v", err)
	}
	if _, err := tavily.Search(context.Background(), "q", 1); err != nil {
		t.Fatalf("tavily Search: %v", err)
	}
	if tavilyAuth != "" || tavilyAPIKey != "" {
		t.Fatalf("tavily env key leaked: auth=%q api_key=%q", tavilyAuth, tavilyAPIKey)
	}
}

func TestSSRFRegressionMappedIPv6(t *testing.T) {
	if err := CheckSafeURL("http://[::ffff:127.0.0.1]:443/"); err == nil {
		t.Fatal("mapped loopback was allowed")
	}
	if err := CheckSafeURL("http://[::ffff:8.8.8.8]:443/"); err != nil {
		t.Fatalf("mapped public address rejected: %v", err)
	}
}

func TestSSRFRegressionSafeDialErrorWrapsAddress(t *testing.T) {
	_, err := SafeDialContext(context.Background(), "tcp", "169.254.169.254:80")
	if err == nil {
		t.Fatal("expected error")
	}
	if !strings.Contains(err.Error(), "169.254.169.254") {
		t.Fatalf("error = %v, want address in message", err)
	}
}

func TestSSRFRegressionCheckSafeURLWithPortAndUserInfo(t *testing.T) {
	if err := CheckSafeURL("http://user:pass@127.0.0.1:8080/"); err == nil {
		t.Fatal("expected loopback rejection with userinfo")
	}
	if err := CheckSafeURL(fmt.Sprintf("https://example.com:%d/", 443)); err != nil {
		t.Fatalf("public URL with port rejected: %v", err)
	}
}
