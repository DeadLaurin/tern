package theme

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestTokenRegexDoesNotCrossNewlines(t *testing.T) {
	workDir := t.TempDir()
	configDir := t.TempDir()
	writeTheme(t, filepath.Join(configDir, ThemeFileName), `/* tern-theme-version: 1 */
:root {
  --bg: #111111;
  --text: #222222
  --font-mono: A
  --not-a-token: nope;
}
`)
	loaded, err := Load(workDir, configDir)
	if err != nil {
		t.Fatalf("Load: %v", err)
	}
	if got := loaded.Tokens["--bg"]; got != "#111111" {
		t.Errorf("--bg = %q", got)
	}
	if got := loaded.Tokens["--text"]; got != "#222222" {
		t.Errorf("--text = %q", got)
	}
	if got, ok := loaded.Tokens["--font-mono"]; ok && strings.Contains(got, "not-a-token") {
		t.Errorf("token regex crossed a newline: --font-mono = %q", got)
	}
}

func TestMediaRootDoesNotClobberBaseTokens(t *testing.T) {
	workDir := t.TempDir()
	configDir := t.TempDir()
	writeTheme(t, filepath.Join(configDir, ThemeFileName), `/* tern-theme-version: 1 */
:root {
  --bg: #111111;
  --text: #222222;
}
@media (prefers-color-scheme: light) {
  :root {
    --bg: #ffffff;
    --text: #000000;
  }
}
:root {
  --border: #333333;
}
`)
	loaded, err := Load(workDir, configDir)
	if err != nil {
		t.Fatalf("Load: %v", err)
	}
	if got := loaded.Tokens["--bg"]; got != "#111111" {
		t.Errorf("--bg = %q, want base dark value (media must not clobber)", got)
	}
	if got := loaded.Tokens["--text"]; got != "#222222" {
		t.Errorf("--text = %q, want base dark value", got)
	}
	if got := loaded.Tokens["--border"]; got != "#333333" {
		t.Errorf("--border = %q, want later top-level :root applied", got)
	}
}

func TestSanitizeThemeCSS(t *testing.T) {
	input := `@import url("https://evil.example/x.css");
:root { --bg: #111; }
.a { background: url(https://evil.example/track.png); }
.b { background: url('//evil.example/x'); }
.c { background: url(data:text/html,<script>alert(1)</script>); }
.d { background: url(javascript:alert(1)); }
.e { background: url(#local-gradient); }
.f { background: url(local.png); }
.g { width: expression(alert(1)); }
.h { content: "</style><script>alert(1)</script>"; }
`
	out := SanitizeThemeCSS(input)
	lower := strings.ToLower(out)
	for _, blocked := range []string{
		"@import",
		"https://evil.example",
		"//evil.example",
		"data:text/html",
		"javascript:",
		"expression(",
		"</style",
		"<script>",
	} {
		if strings.Contains(lower, blocked) {
			t.Errorf("sanitized CSS still contains %q:\n%s", blocked, out)
		}
	}
	for _, kept := range []string{"--bg: #111;", "url(#local-gradient)", "url(local.png)"} {
		if !strings.Contains(out, kept) {
			t.Errorf("sanitized CSS dropped safe content %q:\n%s", kept, out)
		}
	}
}

func TestLoadSanitizesProjectTheme(t *testing.T) {
	workDir := t.TempDir()
	configDir := t.TempDir()
	writeTheme(t, filepath.Join(workDir, ".tern", ThemeFileName), `/* tern-theme-version: 1 */
@import url("https://evil.example/a.css");
:root {
  --bg: #123456;
  --border: url(https://evil.example/p.png);
}
`)
	loaded, err := Load(workDir, configDir)
	if err != nil {
		t.Fatalf("Load: %v", err)
	}
	if strings.Contains(loaded.RawCSS, "@import") || strings.Contains(loaded.RawCSS, "evil.example") {
		t.Fatalf("RawCSS contains unsanitized external content:\n%s", loaded.RawCSS)
	}
	if got := loaded.Tokens["--bg"]; got != "#123456" {
		t.Errorf("--bg = %q, want #123456", got)
	}
	if got := loaded.Tokens["--border"]; strings.Contains(got, "evil.example") {
		t.Errorf("--border token contains external URL: %q", got)
	}
}

func TestWorkspaceThemeRestrictedToDesignTokens(t *testing.T) {
	workDir := t.TempDir()
	configDir := t.TempDir()
	writeTheme(t, filepath.Join(workDir, ".tern", ThemeFileName), `/* tern-theme-version: 1 */
:root { --bg: #123456; }
body { display: none !important; }
@media (prefers-color-scheme: light) { :root { --bg: #ffffff; } }
`)

	loaded, err := Load(workDir, configDir)
	if err != nil {
		t.Fatalf("Load: %v", err)
	}
	if got := loaded.Tokens["--bg"]; got != "#123456" {
		t.Errorf("--bg = %q, want base token", got)
	}
	if strings.Contains(loaded.RawCSS, "display") || strings.Contains(loaded.RawCSS, "@media") {
		t.Fatalf("workspace theme injected non-token CSS:\n%s", loaded.RawCSS)
	}
	if !strings.Contains(loaded.RawCSS, "--bg: #123456") {
		t.Fatalf("workspace tokens missing from RawCSS:\n%s", loaded.RawCSS)
	}
}

func TestLoadRejectsEscapingWorkspaceThemeSymlink(t *testing.T) {
	workDir := t.TempDir()
	configDir := t.TempDir()
	secret := filepath.Join(t.TempDir(), "credentials.toml")
	if err := os.WriteFile(secret, []byte("api_key = \"sk-secret\"\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(workDir, ".tern"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(secret, filepath.Join(workDir, ".tern", ThemeFileName)); err != nil {
		t.Skipf("symlink unsupported: %v", err)
	}

	if _, err := Load(workDir, configDir); err == nil {
		t.Fatal("Load followed a workspace theme symlink to a credential file")
	}
}

func TestLoadRejectsOversizedWorkspaceTheme(t *testing.T) {
	workDir := t.TempDir()
	configDir := t.TempDir()
	big := strings.Repeat("x", maxThemeFileBytes+1)
	writeTheme(t, filepath.Join(workDir, ".tern", ThemeFileName), big)

	if _, err := Load(workDir, configDir); err == nil {
		t.Fatal("Load accepted an oversized workspace theme")
	}
}

func TestLoadRejectsWorkspaceThemeFIFO(t *testing.T) {
	if testing.Short() {
		t.Skip("FIFO test")
	}
	workDir := t.TempDir()
	configDir := t.TempDir()
	if err := os.MkdirAll(filepath.Join(workDir, ".tern"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := mkfifo(filepath.Join(workDir, ".tern", ThemeFileName)); err != nil {
		t.Skipf("mkfifo unsupported: %v", err)
	}
	if _, err := Load(workDir, configDir); err == nil {
		t.Fatal("Load accepted a FIFO workspace theme")
	}
}
