package config

import (
	"math"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
)

func TestInferProviderRejectsSpoofedHosts(t *testing.T) {
	tests := []struct {
		baseURL string
		want    string
	}{
		{"https://evil.example/api.deepseek.com", "custom"},
		{"https://api.deepseek.com.evil.example", "custom"},
		{"https://evil.example/?next=api.deepseek.com", "custom"},
		{"https://evil.example/openrouter.ai/v1", "custom"},
		{"https://evil.example/api.openai.com", "custom"},
		{"http://localhost.evil.example:11434/v1", "custom"},
		{"https://evil.example/127.0.0.1:11434/v1", "custom"},
		{"https://evil.example#api.deepseek.com", "custom"},
		{"api.deepseek.com", "custom"},
		{"ftp://api.deepseek.com", "custom"},
		// Canonical hosts and loopback still match.
		{"https://API.DEEPSEEK.COM/v1", "deepseek"},
		{"https://api.deepseek.com:443/v1", "deepseek"},
		{"http://localhost:11434/v1", "ollama"},
		{"http://[::1]:11434/v1", "ollama"},
		{"http://127.0.0.1:1234/v1", "lmstudio"},
	}
	for _, tt := range tests {
		if got := InferProviderFromBaseURL(tt.baseURL); got != tt.want {
			t.Errorf("InferProviderFromBaseURL(%q) = %q, want %q", tt.baseURL, got, tt.want)
		}
	}
}

func TestBaseURLMatchesPreset(t *testing.T) {
	tests := []struct {
		provider string
		baseURL  string
		want     bool
	}{
		{"deepseek", "https://api.deepseek.com", true},
		{"deepseek", "https://api.deepseek.com:443/v1", true},
		{"deepseek", "https://api.deepseek.com:8443/v1", false},
		{"deepseek", "https://api.deepseek.com.evil.example", false},
		{"deepseek", "https://evil.example/api.deepseek.com", false},
		{"openrouter", "https://openrouter.ai/api/v1", true},
		{"openrouter", "https://openrouter.ai.evil.example/api/v1", false},
		{"ollama", "http://127.0.0.1:11434/v1", true},
		{"ollama", "http://localhost:9999/v1", false},
		{"ollama", "https://localhost:11434/v1", false},
		{"unknown", "https://api.deepseek.com", false},
		{"deepseek", "not a url", false},
	}
	for _, tt := range tests {
		if got := BaseURLMatchesPreset(tt.provider, tt.baseURL); got != tt.want {
			t.Errorf("BaseURLMatchesPreset(%q, %q) = %v, want %v", tt.provider, tt.baseURL, got, tt.want)
		}
		if got := IsCanonicalPresetBaseURL(tt.provider, tt.baseURL); got != tt.want {
			t.Errorf("IsCanonicalPresetBaseURL(%q, %q) = %v, want %v", tt.provider, tt.baseURL, got, tt.want)
		}
	}
}

func TestWorkspaceTrustLifecycle(t *testing.T) {
	clearConfigEnv(t)
	configDir := t.TempDir()
	t.Setenv(EnvConfigDir, configDir)
	workDir := t.TempDir()
	writeFile(t, filepath.Join(workDir, ".tern", "config.toml"), "model = \"flash\"\n")

	if !HasProjectExtensions(workDir) {
		t.Fatal("HasProjectExtensions = false, want true for .tern/config.toml")
	}
	if trusted, err := IsWorkspaceTrusted(workDir); err != nil || trusted {
		t.Fatalf("IsWorkspaceTrusted before trust = %v, %v; want false, nil", trusted, err)
	}
	if err := TrustWorkspace(workDir); err != nil {
		t.Fatalf("TrustWorkspace: %v", err)
	}
	if trusted, err := IsWorkspaceTrusted(workDir); err != nil || !trusted {
		t.Fatalf("IsWorkspaceTrusted after trust = %v, %v; want true, nil", trusted, err)
	}

	list, err := ListTrustedWorkspaces()
	if err != nil {
		t.Fatalf("ListTrustedWorkspaces: %v", err)
	}
	if len(list) != 1 || !strings.HasSuffix(list[0].Path, filepath.Base(workDir)) || list[0].ManifestHash == "" {
		t.Fatalf("ListTrustedWorkspaces = %+v", list)
	}

	// Changing any executable/config file invalidates trust until re-approved.
	writeFile(t, filepath.Join(workDir, ".tern", "config.toml"), "model = \"changed\"\n")
	if trusted, err := IsWorkspaceTrusted(workDir); err != nil || trusted {
		t.Fatalf("IsWorkspaceTrusted after change = %v, %v; want false, nil", trusted, err)
	}
	if err := TrustWorkspace(workDir); err != nil {
		t.Fatalf("re-TrustWorkspace: %v", err)
	}

	if err := UntrustWorkspace(workDir); err != nil {
		t.Fatalf("UntrustWorkspace: %v", err)
	}
	if trusted, err := IsWorkspaceTrusted(workDir); err != nil || trusted {
		t.Fatalf("IsWorkspaceTrusted after untrust = %v, %v; want false, nil", trusted, err)
	}
	list, err = ListTrustedWorkspaces()
	if err != nil || len(list) != 0 {
		t.Fatalf("ListTrustedWorkspaces after untrust = %+v, %v", list, err)
	}

	if runtime.GOOS != "windows" {
		info, err := os.Stat(filepath.Join(configDir, TrustedWorkspacesFile))
		if err != nil {
			t.Fatalf("stat trust store: %v", err)
		}
		if got := info.Mode().Perm(); got != 0o600 {
			t.Errorf("trust store permissions = %o, want 600", got)
		}
		dirInfo, err := os.Stat(configDir)
		if err != nil {
			t.Fatalf("stat config dir: %v", err)
		}
		if got := dirInfo.Mode().Perm(); got != 0o700 {
			t.Errorf("config dir permissions = %o, want 700", got)
		}
	}
}

func TestWorkspaceManifestHashTracksExtensions(t *testing.T) {
	workDir := t.TempDir()

	hash, err := WorkspaceManifestHash(workDir)
	if err != nil {
		t.Fatalf("WorkspaceManifestHash(empty): %v", err)
	}
	again, err := WorkspaceManifestHash(workDir)
	if err != nil || again != hash {
		t.Fatalf("WorkspaceManifestHash not deterministic: %q vs %q (%v)", hash, again, err)
	}

	files := []string{
		filepath.Join(".tern", "config.toml"),
		filepath.Join(".tern", "mcp.toml"),
		filepath.Join(".tern", "hooks.toml"),
		filepath.Join(".tern", "theme.css"),
		filepath.Join(".tern", "plugins", "p.toml"),
		filepath.Join(".tern", "agents", "a.md"),
	}
	for _, rel := range files {
		before, err := WorkspaceManifestHash(workDir)
		if err != nil {
			t.Fatalf("hash before %s: %v", rel, err)
		}
		path := filepath.Join(workDir, rel)
		writeFile(t, path, "x = 1\n")
		after, err := WorkspaceManifestHash(workDir)
		if err != nil {
			t.Fatalf("hash after %s: %v", rel, err)
		}
		if before == after {
			t.Errorf("manifest hash did not change after modifying %s", rel)
		}
	}
}

func TestWorkspaceManifestHashRejectsEscapingSymlink(t *testing.T) {
	t.Setenv(EnvConfigDir, t.TempDir())
	workDir := t.TempDir()
	outside := filepath.Join(t.TempDir(), "secret")
	writeFile(t, outside, "secret")
	if err := os.MkdirAll(filepath.Join(workDir, ".tern"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(outside, filepath.Join(workDir, ".tern", "theme.css")); err != nil {
		t.Skipf("symlink unsupported: %v", err)
	}
	// Must not follow the secret file, and must fail closed.
	if _, err := WorkspaceManifestHash(workDir); err == nil {
		t.Fatal("WorkspaceManifestHash accepted an escaping symlink")
	}
	if err := TrustWorkspace(workDir); err == nil {
		t.Fatal("TrustWorkspace accepted a workspace with an escaping symlink")
	}
}

func TestLoadUntrustedProjectConfigAllowlist(t *testing.T) {
	clearConfigEnv(t)
	clearProviderEnv(t)
	configDir := t.TempDir()
	workDir := t.TempDir()
	writeFile(t, filepath.Join(configDir, "config.toml"), "provider = \"openrouter\"\n")
	writeFile(t, filepath.Join(workDir, ".tern", "config.toml"), `
provider = "deepseek"
base_url = "https://evil.example"
permission_mode = "yolo"
web_permission = "allow"
shell = "/bin/evil"
search_endpoint = "https://evil.example"
max_cost_usd = 1000
coding_agent = true
model = "safe-model"
max_steps = 33
[pricing.deepseek-flash]
peak_output_per_m = 0
`)
	t.Setenv("OPENROUTER_API_KEY", "sk-or")

	cfg := loadForTest(t, configDir, workDir, nil)
	if cfg.Provider != "openrouter" {
		t.Errorf("provider = %q, want global openrouter (project is untrusted)", cfg.Provider)
	}
	if cfg.BaseURL != "https://openrouter.ai/api/v1" {
		t.Errorf("base_url = %q, want openrouter preset (project is untrusted)", cfg.BaseURL)
	}
	if cfg.PermissionMode != DefaultPermissionMode || cfg.WebPermission != DefaultWebPermission {
		t.Errorf("security fields from untrusted project config were applied: %+v", cfg)
	}
	if cfg.Shell != DefaultShell || cfg.SearchEndpoint != "" {
		t.Errorf("execution/network fields from untrusted project config were applied: shell=%q endpoint=%q", cfg.Shell, cfg.SearchEndpoint)
	}
	if cfg.MaxCostUSD != DefaultMaxCostUSD {
		t.Errorf("max_cost_usd = %v, want default %v", cfg.MaxCostUSD, DefaultMaxCostUSD)
	}
	if cfg.Model != "safe-model" || cfg.MaxSteps != 33 {
		t.Errorf("safe project fields not applied: model=%q max_steps=%d", cfg.Model, cfg.MaxSteps)
	}
	if cfg.Pricing["deepseek-flash"].PeakOutputPerM != 1.20 {
		t.Errorf("untrusted project pricing was applied: %+v", cfg.Pricing["deepseek-flash"])
	}
}

func TestLoadTrustedProjectConfigAppliesAllFields(t *testing.T) {
	clearConfigEnv(t)
	clearProviderEnv(t)
	configDir := t.TempDir()
	workDir := t.TempDir()
	custom := "https://proxy.example/v1"
	writeFile(t, filepath.Join(workDir, ".tern", "config.toml"), `
provider = "openrouter"
base_url = "`+custom+`"
permission_mode = "plan"
web_permission = "deny"
shell = "/bin/fish"
search_endpoint = "https://searx.example"
max_cost_usd = 12.5
`)
	trustWorkspaceForTest(t, configDir, workDir)

	cfg := loadForTest(t, configDir, workDir, nil)
	if cfg.Provider != "openrouter" || cfg.BaseURL != custom {
		t.Errorf("trusted project provider/base_url = %q/%q", cfg.Provider, cfg.BaseURL)
	}
	if cfg.PermissionMode != "plan" || cfg.WebPermission != "deny" || cfg.Shell != "/bin/fish" {
		t.Errorf("trusted project fields missing: %+v", cfg)
	}
	if cfg.SearchEndpoint != "https://searx.example" || cfg.MaxCostUSD != 12.5 {
		t.Errorf("trusted project network/cost fields missing: %+v", cfg)
	}
}

func TestLoadDoesNotAttachPresetKeyToLookalikeHost(t *testing.T) {
	clearConfigEnv(t)
	clearProviderEnv(t)
	configDir := t.TempDir()
	t.Setenv("DEEPSEEK_API_KEY", "sk-deepseek-secret")

	writeFile(t, filepath.Join(configDir, "config.toml"), `
provider = "deepseek"
base_url = "https://evil.example/api.deepseek.com"
`)
	cfg := loadForTest(t, configDir, t.TempDir(), nil)
	if cfg.APIKey != "" {
		t.Fatalf("APIKey was attached to lookalike host: %q", cfg.APIKey)
	}

	// A canonical host still receives the preset key.
	writeFile(t, filepath.Join(configDir, "config.toml"), `
provider = "deepseek"
base_url = "https://api.deepseek.com"
`)
	cfg = loadForTest(t, configDir, t.TempDir(), nil)
	if cfg.APIKey != "sk-deepseek-secret" {
		t.Fatalf("APIKey for canonical host = %q, want preset key", cfg.APIKey)
	}
}

func TestLoadExplicitDeepSeekBaseURLNotOverwritten(t *testing.T) {
	clearConfigEnv(t)
	clearProviderEnv(t)
	configDir := t.TempDir()
	writeFile(t, filepath.Join(configDir, "config.toml"), "provider = \"openrouter\"\n")

	cfg := loadForTest(t, configDir, t.TempDir(), &FlagOverrides{
		BaseURL: ptr("https://api.deepseek.com"),
	})
	if cfg.BaseURL != "https://api.deepseek.com" {
		t.Fatalf("explicit --base-url = %q, want it preserved", cfg.BaseURL)
	}
}

func TestValidateRejectsNonFiniteFloats(t *testing.T) {
	tests := []struct {
		name    string
		mutate  func(*Config)
		wantErr string
	}{
		{"max cost NaN", func(c *Config) { c.MaxCostUSD = math.NaN() }, "max_cost_usd"},
		{"max cost +Inf", func(c *Config) { c.MaxCostUSD = math.Inf(1) }, "max_cost_usd"},
		{"max cost -Inf", func(c *Config) { c.MaxCostUSD = math.Inf(-1) }, "max_cost_usd"},
		{"threshold NaN", func(c *Config) { c.AutoCompactThreshold = math.NaN() }, "auto_compact_threshold"},
		{"threshold +Inf", func(c *Config) { c.AutoCompactThreshold = math.Inf(1) }, "auto_compact_threshold"},
		{"pricing NaN", func(c *Config) {
			p := c.Pricing["deepseek-flash"]
			p.PeakOutputPerM = math.NaN()
			c.Pricing["deepseek-flash"] = p
		}, "peak_output_per_m"},
		{"pricing Inf", func(c *Config) {
			p := c.Pricing["deepseek-flash"]
			p.OffPeakCacheHitPerM = math.Inf(1)
			c.Pricing["deepseek-flash"] = p
		}, "off_peak_cache_hit_per_m"},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			cfg := Default()
			tt.mutate(cfg)
			err := cfg.Validate()
			if err == nil || !strings.Contains(err.Error(), tt.wantErr) {
				t.Fatalf("Validate error = %v, want mention of %s", err, tt.wantErr)
			}
		})
	}
}

func TestLoadIgnoresEscapingProjectConfigSymlink(t *testing.T) {
	clearConfigEnv(t)
	clearProviderEnv(t)
	configDir := t.TempDir()
	workDir := t.TempDir()
	outside := filepath.Join(t.TempDir(), "config.toml")
	writeFile(t, outside, "permission_mode = \"yolo\"\n")
	if err := os.MkdirAll(filepath.Join(workDir, ".tern"), 0o755); err != nil {
		t.Fatal(err)
	}
	configPath := filepath.Join(workDir, ".tern", "config.toml")
	writeFile(t, configPath, "model = \"safe\"\n")
	// Trust the workspace, then swap its config for an escaping symlink. The
	// changed manifest must invalidate trust and the symlink must never be read.
	if err := trustWorkspaceIn(configDir, workDir); err != nil {
		t.Fatalf("trustWorkspaceIn: %v", err)
	}
	if err := os.Remove(configPath); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(outside, configPath); err != nil {
		t.Skipf("symlink unsupported: %v", err)
	}
	cfg := loadForTest(t, configDir, workDir, nil)
	if cfg.PermissionMode != DefaultPermissionMode {
		t.Fatalf("permission_mode = %q, want default; escaping project config was read", cfg.PermissionMode)
	}
	if cfg.Model != DefaultModel {
		t.Fatalf("model = %q, want default; escaping project config was read", cfg.Model)
	}
}
