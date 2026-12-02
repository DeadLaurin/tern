package ext

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

// helperMCPStdioHoldStdout starts a grandchild that inherits stdout (keeping
// the parent's stdout pipe open) and then never answers JSON-RPC requests.
// It reproduces the deadlock where killing only the direct child leaves
// readResponse blocked forever.
func helperMCPStdioHoldStdout() {
	child := exec.Command(os.Args[0], helperModeSleep)
	child.Env = append(os.Environ(), "HOOK_SLEEP_MS=60000")
	child.Stdout = os.Stdout
	child.Stderr = os.Stderr
	_ = child.Start()
	// Read stdin forever but never respond; the test kills the whole group.
	_, _ = io.Copy(io.Discard, os.Stdin)
	os.Exit(0)
}

func TestMCPStdioKillsProcessGroupOnTimeout(t *testing.T) {
	client, err := NewClient(ServerConfig{
		Name:      "hold",
		Transport: TransportStdio,
		Command:   os.Args[0],
		Env:       []string{helperEnv + "=1", "GO_HELPER_MODE=" + helperModeMCPHold},
		Timeout:   500 * time.Millisecond,
	})
	if err != nil {
		t.Fatalf("NewClient: %v", err)
	}
	defer client.Close()

	done := make(chan error, 1)
	go func() {
		done <- client.Initialize(context.Background())
	}()

	select {
	case err := <-done:
		if err == nil {
			t.Fatal("Initialize succeeded, want timeout")
		}
	case <-time.After(10 * time.Second):
		t.Fatal("Initialize deadlocked: child holding stdout was not killed")
	}

	// Close must not block waiting for the (already killed) process group, and
	// the reaper must not leave the transport unusable forever.
	closeDone := make(chan error, 1)
	go func() { closeDone <- client.Close() }()
	select {
	case err := <-closeDone:
		if err != nil {
			t.Fatalf("Close: %v", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("Close deadlocked after killing the process group")
	}
}

func TestCommandTimedOutClassification(t *testing.T) {
	cases := []struct {
		name   string
		runErr error
		ctxErr error
		want   bool
	}{
		{"exit0 at deadline", nil, context.DeadlineExceeded, false},
		{"killed at deadline", errors.New("signal: killed"), context.DeadlineExceeded, true},
		{"exit0 canceled", nil, context.Canceled, false},
		{"running", errors.New("still running"), nil, false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if got := commandTimedOut(tc.runErr, tc.ctxErr); got != tc.want {
				t.Fatalf("commandTimedOut(%v, %v) = %v, want %v", tc.runErr, tc.ctxErr, got, tc.want)
			}
		})
	}
}

func TestCloneExtensionSourceRejectsLeadingDash(t *testing.T) {
	for _, src := range []string{"-uhttps://evil.example/repo", "--upload-pack=evil"} {
		if err := cloneExtensionSource(src, t.TempDir()); err == nil {
			t.Errorf("cloneExtensionSource(%q) succeeded, want rejection", src)
		} else if !strings.Contains(err.Error(), "starting with '-'") {
			t.Errorf("cloneExtensionSource(%q) error = %v, want option-injection rejection", src, err)
		}
	}
}

func TestCopyExtensionTreeRejectsSymlinks(t *testing.T) {
	src := t.TempDir()
	dst := t.TempDir()
	if err := os.WriteFile(filepath.Join(src, "plugin.toml"), []byte("name = \"x\"\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	secret := filepath.Join(t.TempDir(), "secret")
	if err := os.WriteFile(secret, []byte("secret"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(secret, filepath.Join(src, "leak")); err != nil {
		t.Skipf("symlinks unavailable: %v", err)
	}

	err := copyExtensionTree(src, dst)
	if err == nil {
		t.Fatal("copyExtensionTree copied a symlink, want rejection")
	}
	if !strings.Contains(err.Error(), "symlink") {
		t.Fatalf("error = %v, want symlink rejection", err)
	}
	if _, statErr := os.Lstat(filepath.Join(dst, "leak")); statErr == nil {
		t.Fatal("symlink was copied into the destination")
	}
}

func TestScaffoldPluginStrictNameValidation(t *testing.T) {
	parent := t.TempDir()
	valid := []string{"demo", "a1", "my-plugin", "under_score", "a-b_c9"}
	for _, name := range valid {
		dir, err := ScaffoldPlugin(parent, name, "")
		if err != nil {
			t.Fatalf("ScaffoldPlugin(%q): %v", name, err)
		}
		if filepath.Base(dir) != name {
			t.Fatalf("ScaffoldPlugin(%q) dir = %q", name, dir)
		}
	}

	invalid := []string{"", ".", "..", "../escape", "a/b", `a\b`, "-leading", "_leading", "Upper", "with space", "dot.name", "a;rm -rf /"}
	for _, name := range invalid {
		if _, err := ScaffoldPlugin(t.TempDir(), name, ""); err == nil {
			t.Errorf("ScaffoldPlugin(%q) succeeded, want rejection", name)
		}
	}
}

func TestScaffoldPluginQuotesManifestStrings(t *testing.T) {
	parent := t.TempDir()
	desc := "a \"quoted\" description\nwith a newline"
	dir, err := ScaffoldPlugin(parent, "quoted", desc)
	if err != nil {
		t.Fatalf("ScaffoldPlugin: %v", err)
	}
	data, err := os.ReadFile(filepath.Join(dir, PluginManifestFile))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(data), `description = "a \"quoted\" description\nwith a newline"`) {
		t.Fatalf("manifest description was not safely quoted:\n%s", data)
	}
}

type countingTransport struct {
	base  http.RoundTripper
	count *int32
}

func (c *countingTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	atomic.AddInt32(c.count, 1)
	base := c.base
	if base == nil {
		base = http.DefaultTransport
	}
	return base.RoundTrip(req)
}

func newMCPTestServer(t *testing.T) *httptest.Server {
	t.Helper()
	return httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			ID     json.RawMessage `json:"id"`
			Method string          `json:"method"`
		}
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		result := json.RawMessage(`{}`)
		switch req.Method {
		case "initialize":
			result = json.RawMessage(`{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"test","version":"1.0.0"}}`)
		case "tools/list":
			result = json.RawMessage(`{"tools":[{"name":"echo","description":"echo"}]}`)
		}
		w.Header().Set("Content-Type", "application/json")
		fmt.Fprintf(w, `{"jsonrpc":"2.0","id":%s,"result":%s}`, string(req.ID), string(result))
	}))
}

func TestMCPHTTPUsesConfiguredClient(t *testing.T) {
	srv := newMCPTestServer(t)
	defer srv.Close()

	t.Run("manager", func(t *testing.T) {
		var count int32
		client := &http.Client{Transport: &countingTransport{count: &count}}
		manager := NewManager(ServerConfig{Name: "remote", Transport: TransportHTTP, URL: srv.URL})
		manager.SetHTTPClient(client)
		if err := manager.Connect(context.Background()); err != nil {
			t.Fatalf("Connect: %v", err)
		}
		defer manager.Close()
		if atomic.LoadInt32(&count) == 0 {
			t.Fatal("Manager did not use the configured HTTP client")
		}
	})

	t.Run("server config", func(t *testing.T) {
		var count int32
		client, err := NewClient(ServerConfig{
			Name:       "remote",
			Transport:  TransportHTTP,
			URL:        srv.URL,
			HTTPClient: &http.Client{Transport: &countingTransport{count: &count}},
		})
		if err != nil {
			t.Fatalf("NewClient: %v", err)
		}
		defer client.Close()
		if _, err := client.ListTools(context.Background()); err != nil {
			t.Fatalf("ListTools: %v", err)
		}
		if atomic.LoadInt32(&count) == 0 {
			t.Fatal("Client did not use ServerConfig.HTTPClient")
		}
	})
}
