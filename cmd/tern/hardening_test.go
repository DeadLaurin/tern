package main

import (
	"archive/tar"
	"archive/zip"
	"bytes"
	"compress/gzip"
	"context"
	"io"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/tern-agent/tern/internal/config"
	"github.com/tern-agent/tern/internal/provider"
	"github.com/tern-agent/tern/internal/session"
)

// lockedBuffer is safe to read while a server goroutine writes to it.
type lockedBuffer struct {
	mu sync.Mutex
	b  bytes.Buffer
}

func (b *lockedBuffer) Write(p []byte) (int, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.b.Write(p)
}

func (b *lockedBuffer) String() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.b.String()
}

func waitForContent(t *testing.T, buf *lockedBuffer, want string, timeout time.Duration) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		if strings.Contains(buf.String(), want) {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for %q in output:\n%s", want, buf.String())
}

func writeLine(t *testing.T, w io.Writer, line string) {
	t.Helper()
	done := make(chan error, 1)
	go func() {
		_, err := io.WriteString(w, line+"\n")
		done <- err
	}()
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("write rpc line: %v", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("rpc read loop stopped reading input")
	}
}

// rpcBlockingProvider starts a turn and waits for cancellation.
type rpcBlockingProvider struct {
	once    sync.Once
	started chan struct{}
}

func newRPCBlockingProvider() *rpcBlockingProvider {
	return &rpcBlockingProvider{started: make(chan struct{})}
}

func (p *rpcBlockingProvider) ModelInfo(model string) provider.ModelCapabilities {
	return provider.DefaultModelCapabilities(model)
}

func (p *rpcBlockingProvider) Stream(ctx context.Context, req provider.ChatRequest) (<-chan provider.StreamEvent, error) {
	p.once.Do(func() { close(p.started) })
	ch := make(chan provider.StreamEvent)
	go func() {
		defer close(ch)
		<-ctx.Done()
	}()
	return ch, nil
}

func TestRPCReadLoopStaysResponsiveWhileTurnActive(t *testing.T) {
	o := testRunOptions(t)
	inR, inW := io.Pipe()
	defer inW.Close()
	out := &lockedBuffer{}
	o.In = inR
	o.Out = out
	o.Err = &lockedBuffer{}
	prov := newRPCBlockingProvider()
	o.Provider = prov
	o.Args = []string{"--rpc"}

	done := make(chan int, 1)
	go func() { done <- runWithOptions(o) }()

	writeLine(t, inW, `{"id":"1","method":"prompt","params":{"text":"hold"}}`)
	select {
	case <-prov.started:
	case <-time.After(5 * time.Second):
		t.Fatal("rpc turn did not start")
	}

	// Compact takes the agent run lock. It must fail fast instead of
	// deadlocking the read loop while the prompt is active.
	writeLine(t, inW, `{"id":"2","method":"compact"}`)
	waitForContent(t, out, `"id":"2"`, 2*time.Second)
	if !strings.Contains(out.String(), "cannot compact while a prompt is running") {
		t.Fatalf("compact was not rejected while a prompt was active:\n%s", out.String())
	}

	// Cancel must still be processed immediately.
	writeLine(t, inW, `{"id":"3","method":"cancel"}`)
	waitForContent(t, out, `"id":"3"`, 2*time.Second)
	if !strings.Contains(out.String(), `"cancelled":true`) {
		t.Fatalf("cancel response missing:\n%s", out.String())
	}

	writeLine(t, inW, `{"id":"4","method":"quit"}`)
	waitForContent(t, out, `"id":"4"`, 5*time.Second)
	_ = inW.Close()
	select {
	case code := <-done:
		if code != 0 {
			t.Fatalf("rpc exited with %d", code)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("rpc did not exit after quit")
	}
}

func TestUndoNeverUsesAnotherWorkspaceSession(t *testing.T) {
	o := testRunOptions(t)
	store, err := session.NewStore(os.Getenv("TERN_DATA_DIR"))
	if err != nil {
		t.Fatal(err)
	}
	otherWork := t.TempDir()
	if _, err := store.Create(session.SessionMeta{Model: "test", WorkDir: otherWork}); err != nil {
		t.Fatalf("create other-workspace session: %v", err)
	}

	o.Args = []string{"undo"}
	if code := runWithOptions(o); code != 1 {
		t.Fatalf("undo exit = %d, want 1 (stderr: %s)", code, o.Err.(*bytes.Buffer).String())
	}
	if !strings.Contains(o.Err.(*bytes.Buffer).String(), "no session found") {
		t.Fatalf("undo did not report a missing workspace session: %s", o.Err.(*bytes.Buffer).String())
	}
}

func TestUninstallPurgeRejectsUnsafeDirectories(t *testing.T) {
	home, err := os.UserHomeDir()
	if err != nil {
		t.Fatal(err)
	}
	nonTern := t.TempDir()
	cases := []struct {
		name string
		path string
	}{
		{"filesystem root", string(filepath.Separator)},
		{"home", home},
		{"current directory", "."},
		{"parent directory", ".."},
		{"non-tern directory", nonTern},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			configDir := filepath.Join(t.TempDir(), "tern-config")
			dataDir := filepath.Join(t.TempDir(), "tern-data")
			if err := os.MkdirAll(configDir, 0o700); err != nil {
				t.Fatal(err)
			}
			if err := os.MkdirAll(dataDir, 0o700); err != nil {
				t.Fatal(err)
			}
			t.Setenv("TERN_CONFIG_DIR", configDir)
			t.Setenv("TERN_DATA_DIR", dataDir)
			if tc.name == "non-tern directory" {
				t.Setenv("TERN_CONFIG_DIR", tc.path)
			} else {
				t.Setenv("TERN_DATA_DIR", tc.path)
			}

			binary := filepath.Join(t.TempDir(), "tern")
			if err := os.WriteFile(binary, []byte("fake"), 0o755); err != nil {
				t.Fatal(err)
			}
			err := performUninstall(uninstallOptions{
				Yes:        true,
				Purge:      true,
				DryRun:     true,
				In:         strings.NewReader(""),
				Out:        io.Discard,
				Err:        io.Discard,
				Executable: binary,
			})
			if err == nil {
				t.Fatalf("purge accepted unsafe directory %q", tc.path)
			}
			if !strings.Contains(err.Error(), "refusing") {
				t.Fatalf("unexpected purge error: %v", err)
			}
		})
	}
}

func TestUpdateRejectsInvalidRepoAndDowngrade(t *testing.T) {
	badRepos := []string{
		"",
		"owner",
		"owner/repo/extra",
		"../owner/repo",
		"owner/repo?ref=main",
		"owner/re po",
	}
	for _, repo := range badRepos {
		if err := validateUpdateRepo(repo); err == nil {
			t.Fatalf("validateUpdateRepo(%q) accepted an invalid repository", repo)
		}
	}
	for _, repo := range []string{"owner/repo", "DeadLaurin/tern", "a_b.c-d/e_f.g"} {
		if err := validateUpdateRepo(repo); err != nil {
			t.Fatalf("validateUpdateRepo(%q) rejected a valid repository: %v", repo, err)
		}
	}
	for _, tag := range []string{"../v1", "v1/../../x", "v1?x=1", "v1 tag"} {
		if err := validateReleaseTag(tag); err == nil {
			t.Fatalf("validateReleaseTag(%q) accepted an invalid tag", tag)
		}
	}
	for _, tag := range []string{"v1.2.3", "v1.2.3-rc.1", "1.2.3+build"} {
		if err := validateReleaseTag(tag); err != nil {
			t.Fatalf("validateReleaseTag(%q) rejected a valid tag: %v", tag, err)
		}
	}

	target := filepath.Join(t.TempDir(), "tern")
	if err := os.WriteFile(target, []byte("current"), 0o755); err != nil {
		t.Fatal(err)
	}
	tag, updated, err := performUpdateFromRelease(context.Background(), updateOptions{
		Repo:           "owner/repo",
		CurrentVersion: "v2.0.0",
		TargetPath:     target,
		GOOS:           "linux",
		GOARCH:         "amd64",
	}, releaseInfo{Tag: "v1.0.0"})
	if err != nil {
		t.Fatalf("downgrade check returned error: %v", err)
	}
	if updated || tag != "v1.0.0" {
		t.Fatalf("downgrade was applied: tag=%q updated=%v", tag, updated)
	}
	body, err := os.ReadFile(target)
	if err != nil || string(body) != "current" {
		t.Fatalf("target modified during refused downgrade: %q (err %v)", body, err)
	}
}

func TestUpdateRejectsOversizedArchiveEntries(t *testing.T) {
	oldLimit := maxUpdateBinarySize
	maxUpdateBinarySize = 64
	t.Cleanup(func() { maxUpdateBinarySize = oldLimit })

	payload := bytes.Repeat([]byte("x"), int(maxUpdateBinarySize)+1)

	var zipBuf bytes.Buffer
	zw := zip.NewWriter(&zipBuf)
	w, err := zw.Create("tern")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := w.Write(payload); err != nil {
		t.Fatal(err)
	}
	if err := zw.Close(); err != nil {
		t.Fatal(err)
	}
	if _, _, err := extractZipBinary(zipBuf.Bytes(), "tern"); err == nil || !strings.Contains(err.Error(), "too large") {
		t.Fatalf("oversized zip entry was not rejected: %v", err)
	}

	var tarGz bytes.Buffer
	gz := gzip.NewWriter(&tarGz)
	tw := tar.NewWriter(gz)
	if err := tw.WriteHeader(&tar.Header{
		Name:     "tern",
		Mode:     0o755,
		Size:     int64(len(payload)),
		Typeflag: tar.TypeReg,
	}); err != nil {
		t.Fatal(err)
	}
	if _, err := tw.Write(payload); err != nil {
		t.Fatal(err)
	}
	if err := tw.Close(); err != nil {
		t.Fatal(err)
	}
	if err := gz.Close(); err != nil {
		t.Fatal(err)
	}
	if _, _, err := extractTarBinary(tarGz.Bytes(), "tern"); err == nil || !strings.Contains(err.Error(), "too large") {
		t.Fatalf("oversized tar entry was not rejected: %v", err)
	}
}

func TestServeSecureDefaultsAndAuth(t *testing.T) {
	opts, err := parseServeArgs(nil)
	if err != nil {
		t.Fatal(err)
	}
	if opts.Host != "127.0.0.1" {
		t.Fatalf("default serve host = %q, want 127.0.0.1", opts.Host)
	}
	if password, enabled, generated, err := resolveServeAuth(opts, ""); err != nil || enabled || generated || password != "" {
		t.Fatalf("loopback auth default = (%q,%v,%v,%v), want disabled", password, enabled, generated, err)
	}

	lanOpts, err := parseServeArgs([]string{"--host", "0.0.0.0"})
	if err != nil {
		t.Fatal(err)
	}
	password, enabled, generated, err := resolveServeAuth(lanOpts, "")
	if err != nil || !enabled || !generated || password == "" {
		t.Fatalf("non-loopback bind did not auto-enable auth: (%q,%v,%v,%v)", password, enabled, generated, err)
	}

	noAuthOpts, err := parseServeArgs([]string{"--host", "0.0.0.0", "--no-auth"})
	if err != nil {
		t.Fatal(err)
	}
	if password, enabled, generated, err := resolveServeAuth(noAuthOpts, ""); err != nil || enabled || generated || password != "" {
		t.Fatalf("--no-auth did not disable auth: (%q,%v,%v,%v)", password, enabled, generated, err)
	}

	var banner bytes.Buffer
	cfg := config.Default()
	printServeBanner(&banner, "test", 7433, "0.0.0.0", "user-supplied-secret", true, false, cfg, "sess")
	if strings.Contains(banner.String(), "user-supplied-secret") {
		t.Fatalf("banner echoed the user-supplied password:\n%s", banner.String())
	}
	if !strings.Contains(banner.String(), "configured") {
		t.Fatalf("banner missing configured marker:\n%s", banner.String())
	}

	banner.Reset()
	printServeBanner(&banner, "test", 7433, "0.0.0.0", "generated-secret", true, true, cfg, "sess")
	if !strings.Contains(banner.String(), "generated-secret") || !strings.Contains(banner.String(), "generated") {
		t.Fatalf("banner omitted a generated one-time password:\n%s", banner.String())
	}
}

func TestRuntimeSkipsUntrustedProjectExtensions(t *testing.T) {
	root := t.TempDir()
	configDir := filepath.Join(root, "tern-config")
	dataDir := filepath.Join(root, "tern-data")
	workDir := filepath.Join(root, "work")
	ternDir := filepath.Join(workDir, ".tern")
	pluginDir := filepath.Join(ternDir, "plugins", "demo")
	for _, dir := range []string{configDir, dataDir, pluginDir} {
		if err := os.MkdirAll(dir, 0o700); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(ternDir, "mcp.toml"), []byte(`[[servers]]
name = "project-server"
command = "/nonexistent/tern-test-server"
`), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(ternDir, "hooks.toml"), []byte(`[[hooks]]
event = "after_tool"
command = "echo"
args = ["hook"]
`), 0o600); err != nil {
		t.Fatal(err)
	}
	manifest := `name = "demo"
[[tools]]
name = "probe"
description = "probe"
command = "echo"
read_only = true
`
	if err := os.WriteFile(filepath.Join(pluginDir, "plugin.toml"), []byte(manifest), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("TERN_CONFIG_DIR", configDir)
	t.Setenv("TERN_DATA_DIR", dataDir)

	cfg := config.Default()
	cfg.Model = "deepseek-flash"
	build := func() *Runtime {
		t.Helper()
		rt, err := BuildRuntime(RuntimeOptions{
			Context:   context.Background(),
			Config:    cfg,
			WorkDir:   workDir,
			Provider:  provider.NewMockProvider(),
			ConfigDir: configDir,
			DataDir:   dataDir,
		})
		if err != nil {
			t.Fatalf("BuildRuntime: %v", err)
		}
		return rt
	}

	untrusted := build()
	defer untrusted.Close()
	if len(untrusted.Extensions) != 0 || len(untrusted.Hooks.Hooks) != 0 || len(untrusted.MCP.Status()) != 0 {
		t.Fatalf("untrusted workspace loaded project extensions: extensions=%d hooks=%d mcp=%d",
			len(untrusted.Extensions), len(untrusted.Hooks.Hooks), len(untrusted.MCP.Status()))
	}
	foundWarning := false
	for _, warning := range untrusted.Warnings {
		if strings.Contains(warning, "not trusted") && strings.Contains(warning, "tern trust") {
			foundWarning = true
		}
	}
	if !foundWarning {
		t.Fatalf("untrusted workspace did not emit a trust warning: %v", untrusted.Warnings)
	}

	if err := config.TrustWorkspace(workDir); err != nil {
		t.Fatalf("TrustWorkspace: %v", err)
	}
	trusted := build()
	defer trusted.Close()
	if len(trusted.Extensions) != 1 || len(trusted.Hooks.Hooks) != 1 || len(trusted.MCP.Status()) != 1 {
		t.Fatalf("trusted workspace did not load project extensions: extensions=%d hooks=%d mcp=%d warnings=%v",
			len(trusted.Extensions), len(trusted.Hooks.Hooks), len(trusted.MCP.Status()), trusted.Warnings)
	}
	tool, ok := trusted.Registry.Get("ext_demo_probe")
	if !ok {
		t.Fatalf("project plugin tool was not registered")
	}
	if !tool.IsReadOnly() || !tool.IsParallelSafe() {
		t.Fatalf("trusted project plugin read_only flag was not honored: readonly=%v parallel=%v", tool.IsReadOnly(), tool.IsParallelSafe())
	}
}
