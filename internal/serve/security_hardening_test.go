package serve

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/tern-agent/tern/internal/agent"
	"github.com/tern-agent/tern/internal/config"
	"github.com/tern-agent/tern/internal/provider"
	"github.com/tern-agent/tern/internal/session"
	"github.com/tern-agent/tern/internal/subagent"
)

func sendJSONWithHeaders(t *testing.T, client *http.Client, method, rawURL string, body any, headers map[string]string) *http.Response {
	t.Helper()
	var reader io.Reader
	if body != nil {
		data, err := json.Marshal(body)
		if err != nil {
			t.Fatalf("marshal body: %v", err)
		}
		reader = bytes.NewReader(data)
	}
	req, err := http.NewRequest(method, rawURL, reader)
	if err != nil {
		t.Fatalf("new request: %v", err)
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	for k, v := range headers {
		req.Header.Set(k, v)
	}
	resp, err := client.Do(req)
	if err != nil {
		t.Fatalf("%s %s: %v", method, rawURL, err)
	}
	return resp
}

func TestCSRFProtections(t *testing.T) {
	env := newTestEnv(t, testEnvOptions{})
	client := &http.Client{Timeout: 5 * time.Second}

	// Cross-origin Origin header is rejected.
	resp := sendJSONWithHeaders(t, client, http.MethodPost, env.http.URL+"/api/model",
		map[string]string{"model": "deepseek-flash"}, map[string]string{"Origin": "https://evil.example"})
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("cross-origin POST = %d, want 403", resp.StatusCode)
	}

	// Cross-site Fetch Metadata is rejected, including same-site.
	for _, site := range []string{"cross-site", "same-site"} {
		resp = sendJSONWithHeaders(t, client, http.MethodPost, env.http.URL+"/api/model",
			map[string]string{"model": "deepseek-flash"}, map[string]string{"Sec-Fetch-Site": site})
		_ = resp.Body.Close()
		if resp.StatusCode != http.StatusForbidden {
			t.Fatalf("Sec-Fetch-Site=%s POST = %d, want 403", site, resp.StatusCode)
		}
	}

	// Non-JSON body on a mutating endpoint is rejected.
	req, _ := http.NewRequest(http.MethodPost, env.http.URL+"/api/model", strings.NewReader(`{"model":"deepseek-flash"}`))
	req.Header.Set("Content-Type", "text/plain")
	resp, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusUnsupportedMediaType {
		t.Fatalf("text/plain POST = %d, want 415", resp.StatusCode)
	}

	// Same-origin with matching Origin succeeds.
	u, _ := http.NewRequest(http.MethodGet, env.http.URL+"/api/status", nil)
	origin := "http://" + u.URL.Host
	resp = sendJSONWithHeaders(t, client, http.MethodPost, env.http.URL+"/api/model",
		map[string]string{"model": "deepseek-flash"}, map[string]string{
			"Origin":         origin,
			"Sec-Fetch-Site": "same-origin",
		})
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("same-origin POST = %d, want 200", resp.StatusCode)
	}

	// A request with no body still only needs same-origin semantics.
	resp = sendJSONWithHeaders(t, client, http.MethodPost, env.http.URL+"/api/cancel", nil,
		map[string]string{"Sec-Fetch-Site": "none"})
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusConflict {
		t.Fatalf("empty-body POST = %d, want 409 (no turn)", resp.StatusCode)
	}
}

func TestHostHeaderRejectsDNSRebinding(t *testing.T) {
	env := newTestEnv(t, testEnvOptions{})
	client := &http.Client{Timeout: 5 * time.Second}

	req, err := http.NewRequest(http.MethodGet, env.http.URL+"/api/status", nil)
	if err != nil {
		t.Fatal(err)
	}
	req.Host = "rebind.evil.example"
	resp, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("rebound Host = %d, want 403", resp.StatusCode)
	}

	// Loopback host strings remain valid.
	for _, h := range []string{"localhost", "127.0.0.1"} {
		req, _ = http.NewRequest(http.MethodGet, env.http.URL+"/api/status", nil)
		req.Host = h
		resp, err = client.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		_ = resp.Body.Close()
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("Host=%s = %d, want 200", h, resp.StatusCode)
		}
	}
}

func TestLoginRateLimit(t *testing.T) {
	env := newTestEnv(t, testEnvOptions{password: "correct-horse"})
	client := newJarClient(t)

	for i := 0; i < loginMaxFailures; i++ {
		resp, _ := doJSON(t, client, http.MethodPost, env.http.URL+"/api/login", map[string]string{"password": "wrong"})
		if resp.StatusCode != http.StatusUnauthorized {
			t.Fatalf("attempt %d = %d, want 401", i+1, resp.StatusCode)
		}
	}
	resp, body := doJSON(t, client, http.MethodPost, env.http.URL+"/api/login", map[string]string{"password": "correct-horse"})
	if resp.StatusCode != http.StatusTooManyRequests {
		t.Fatalf("locked-out login = %d, want 429 (%v)", resp.StatusCode, body)
	}
	if resp.Header.Get("Retry-After") == "" {
		t.Fatal("429 response missing Retry-After")
	}
}

func TestSSEClosedOnLogout(t *testing.T) {
	env := newTestEnv(t, testEnvOptions{password: "correct-horse"})
	client := newJarClient(t)
	resp, _ := doJSON(t, client, http.MethodPost, env.http.URL+"/api/login", map[string]string{"password": "correct-horse"})
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("login = %d", resp.StatusCode)
	}

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	req, _ := http.NewRequestWithContext(ctx, http.MethodGet, env.http.URL+"/api/events", nil)
	sseResp, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	if sseResp.StatusCode != http.StatusOK {
		t.Fatalf("SSE = %d, want 200", sseResp.StatusCode)
	}
	events := readSSE(sseResp.Body)
	go func() { <-ctx.Done(); _ = sseResp.Body.Close() }()

	resp, _ = doJSON(t, client, http.MethodPost, env.http.URL+"/api/logout", nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("logout = %d", resp.StatusCode)
	}

	deadline := time.After(5 * time.Second)
	for {
		select {
		case _, ok := <-events:
			if !ok {
				return
			}
		case <-deadline:
			t.Fatal("SSE stream stayed open after logout")
		}
	}
}

func TestThemeCSSRequiresAuth(t *testing.T) {
	env := newTestEnv(t, testEnvOptions{password: "correct-horse"})
	client := newJarClient(t)

	resp, _ := doJSON(t, client, http.MethodGet, env.http.URL+"/theme.css", nil)
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("unauthenticated /theme.css = %d, want 401", resp.StatusCode)
	}

	resp, _ = doJSON(t, client, http.MethodPost, env.http.URL+"/api/login", map[string]string{"password": "correct-horse"})
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("login = %d", resp.StatusCode)
	}
	resp, _ = doJSON(t, client, http.MethodGet, env.http.URL+"/theme.css", nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("authenticated /theme.css = %d, want 200", resp.StatusCode)
	}
}

func TestSetProviderRefusesSavedKeyForCustomBaseURL(t *testing.T) {
	env := newTestEnv(t, testEnvOptions{})
	configDir := t.TempDir()
	if err := config.SaveAPIKeyForProvider(configDir, "openrouter", "sk-secret-saved"); err != nil {
		t.Fatalf("save key: %v", err)
	}
	env.server.GlobalConfigDir = configDir

	var mu sync.Mutex
	var gotKey string
	called := false
	env.server.OnConfigureProvider = func(providerName, baseURL, apiKey, model string) error {
		mu.Lock()
		called = true
		gotKey = apiKey
		mu.Unlock()
		return nil
	}
	client := &http.Client{Timeout: 5 * time.Second}

	resp := sendJSONWithHeaders(t, client, http.MethodPost, env.http.URL+"/api/provider", map[string]string{
		"provider": "openrouter",
		"base_url": "https://evil.example/v1",
	}, nil)
	body, _ := io.ReadAll(resp.Body)
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("custom base_url without key = %d (%s), want 400", resp.StatusCode, body)
	}
	mu.Lock()
	if called || gotKey != "" {
		t.Fatalf("configure callback called=%v key=%q, want not called", called, gotKey)
	}
	mu.Unlock()

	// The canonical preset URL may reuse the stored credential.
	preset, _ := config.LookupProvider("openrouter")
	resp = sendJSONWithHeaders(t, client, http.MethodPost, env.http.URL+"/api/provider", map[string]string{
		"provider": "openrouter",
		"base_url": preset.BaseURL,
	}, nil)
	body, _ = io.ReadAll(resp.Body)
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("canonical base_url = %d (%s), want 200", resp.StatusCode, body)
	}
	mu.Lock()
	defer mu.Unlock()
	if !called || gotKey != "sk-secret-saved" {
		t.Fatalf("canonical callback key = %q called=%v, want saved key", gotKey, called)
	}
}

func TestApproveUnknownIDDoesNotStrandPending(t *testing.T) {
	env := newTestEnv(t, testEnvOptions{})
	client := &http.Client{Timeout: 5 * time.Second}

	var wg sync.WaitGroup
	results := make(chan bool, 2)
	for i := 0; i < 2; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			ok, _ := env.server.onApprove(context.Background(), agent.ApprovalRequest{ToolName: "bash", Command: "echo"})
			results <- ok
		}()
	}

	// Wait until both approvals are registered; the second must not overwrite
	// the first.
	deadline := time.Now().Add(5 * time.Second)
	var ids []string
	for time.Now().Before(deadline) {
		env.server.mu.Lock()
		ids = append(ids[:0], env.server.approvalOrder...)
		env.server.mu.Unlock()
		if len(ids) == 2 {
			break
		}
		time.Sleep(5 * time.Millisecond)
	}
	if len(ids) != 2 {
		t.Fatalf("live approvals = %v, want 2", ids)
	}

	resp, _ := doJSON(t, client, http.MethodPost, env.http.URL+"/api/approve", map[string]string{
		"id": "does-not-exist", "decision": "allow_turn",
	})
	if resp.StatusCode != http.StatusNotFound {
		t.Fatalf("unknown approve = %d, want 404", resp.StatusCode)
	}
	env.server.mu.Lock()
	remaining := len(env.server.approvals)
	pending := env.server.pending
	env.server.mu.Unlock()
	if remaining != 2 || pending == nil {
		t.Fatalf("after 404 approvals=%d pending=%v, want both intact", remaining, pending)
	}

	for _, id := range ids {
		resp, _ = doJSON(t, client, http.MethodPost, env.http.URL+"/api/approve", map[string]string{
			"id": id, "decision": "deny",
		})
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("approve %s = %d, want 200", id, resp.StatusCode)
		}
	}

	done := make(chan struct{})
	go func() { wg.Wait(); close(done) }()
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		t.Fatal("approval goroutines did not resolve")
	}
	close(results)
}

func TestConcurrentMutationsDuringTurnDoNotDeadlock(t *testing.T) {
	env := newTestEnv(t, testEnvOptions{})
	client := newJarClient(t)

	env.mock.QueueScript(toolCallScript(t, "race.txt", "hello")...)
	env.mock.QueueScript(providerTextTurn("done")...)

	resp, _ := doJSON(t, client, http.MethodPost, env.http.URL+"/api/prompt", map[string]string{"text": "write a file"})
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("prompt = %d", resp.StatusCode)
	}
	pending := waitForApproval(t, client, env.http.URL)

	var wg sync.WaitGroup
	for _, endpoint := range []struct {
		path string
		body map[string]string
	}{
		{"/api/model", map[string]string{"model": "deepseek-flash"}},
		{"/api/compact", map[string]string{}},
		{"/api/permission", map[string]string{"mode": "yolo"}},
		{"/api/model", map[string]string{"effort": "low"}},
	} {
		for i := 0; i < 3; i++ {
			wg.Add(1)
			go func(path string, body map[string]string) {
				defer wg.Done()
				r, _ := doJSON(t, &http.Client{Timeout: 5 * time.Second}, http.MethodPost, env.http.URL+path, body)
				if r.StatusCode != http.StatusConflict {
					t.Errorf("POST %s during turn = %d, want 409", path, r.StatusCode)
				}
			}(endpoint.path, endpoint.body)
		}
	}
	wg.Wait()

	// The turn must still be resolvable; a deadlock or lost pending approval
	// shows up as a 404 here.
	resp, _ = doJSON(t, client, http.MethodPost, env.http.URL+"/api/approve", map[string]string{
		"id": pending["id"].(string), "decision": "allow",
	})
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("approve after concurrent mutations = %d", resp.StatusCode)
	}
	waitForIdle(t, client, env.http.URL)
}

func TestPermissionUpdatesSubagents(t *testing.T) {
	env := newTestEnv(t, testEnvOptions{})
	mgr := subagent.NewManager(subagent.Config{WorkDir: env.workDir})
	env.server.Subagents = mgr
	client := &http.Client{Timeout: 5 * time.Second}

	resp := sendJSONWithHeaders(t, client, http.MethodPost, env.http.URL+"/api/permission",
		map[string]string{"mode": "yolo"}, nil)
	body, _ := io.ReadAll(resp.Body)
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("permission = %d (%s)", resp.StatusCode, body)
	}
	perm := mgr.Config().Permission
	if perm == nil || perm.Mode().String() != "yolo" {
		t.Fatalf("subagent permission = %v, want yolo", perm)
	}
}

func TestDeleteActiveSessionRejected(t *testing.T) {
	env := newTestEnv(t, testEnvOptions{})
	client := &http.Client{Timeout: 5 * time.Second}

	resp, body := doJSON(t, client, http.MethodGet, env.http.URL+"/api/sessions", nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("sessions = %d", resp.StatusCode)
	}
	id, _ := body["current"].(string)
	if id == "" {
		t.Fatal("no current session id")
	}
	resp, _ = doJSON(t, client, http.MethodDelete, env.http.URL+"/api/sessions?id="+id, nil)
	if resp.StatusCode != http.StatusConflict {
		t.Fatalf("delete active session = %d, want 409", resp.StatusCode)
	}
}

func TestPromptAcceptsLargerImagePayload(t *testing.T) {
	env := newTestEnv(t, testEnvOptions{})
	client := &http.Client{Timeout: 20 * time.Second}
	env.mock.QueueScript(providerTextTurn("ok")...)

	// ~2 MiB base64 data URL: over the old 1 MiB cap, under the new 20 MiB one.
	image := "data:image/png;base64," + strings.Repeat("A", 2<<20)
	resp := sendJSONWithHeaders(t, client, http.MethodPost, env.http.URL+"/api/prompt", map[string]any{
		"text":   "look at this",
		"images": []string{image},
	}, nil)
	body, _ := io.ReadAll(resp.Body)
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("large prompt = %d (%s), want 200", resp.StatusCode, body)
	}
	waitForIdle(t, client, env.http.URL)
}

func providerTextTurn(text string) []provider.StreamEvent {
	return []provider.StreamEvent{
		{Type: provider.EventTextDelta, Text: text},
		{Type: provider.EventDone},
	}
}

func TestSecurityHeaders(t *testing.T) {
	env := newTestEnv(t, testEnvOptions{})
	req := httptest.NewRequest(http.MethodGet, "/", nil)
	rec := httptest.NewRecorder()
	env.server.Handler().ServeHTTP(rec, req)
	if got := rec.Header().Get("X-Frame-Options"); got != "DENY" {
		t.Fatalf("X-Frame-Options = %q", got)
	}
	if got := rec.Header().Get("X-Content-Type-Options"); got != "nosniff" {
		t.Fatalf("X-Content-Type-Options = %q", got)
	}
	if got := rec.Header().Get("Referrer-Policy"); got != "no-referrer" {
		t.Fatalf("Referrer-Policy = %q", got)
	}
	csp := rec.Header().Get("Content-Security-Policy")
	for _, want := range []string{"frame-ancestors 'none'", "object-src 'none'", "base-uri 'none'", "connect-src 'self'"} {
		if !strings.Contains(csp, want) {
			t.Fatalf("CSP %q missing %q", csp, want)
		}
	}
}

func TestActivateSessionResetsApprovalState(t *testing.T) {
	env := newTestEnv(t, testEnvOptions{})
	env.server.mu.Lock()
	env.server.sessionAllowAll = true
	env.server.turnAutoApprove = true
	env.server.mu.Unlock()

	sess, err := env.server.Store.Create(session.SessionMeta{WorkDir: env.workDir})
	if err != nil {
		t.Fatal(err)
	}
	env.server.activateSession(sess)

	env.server.mu.Lock()
	allow, turn := env.server.sessionAllowAll, env.server.turnAutoApprove
	env.server.mu.Unlock()
	if allow || turn {
		t.Fatalf("approval flags after switch = (%v,%v), want false,false", allow, turn)
	}
}
