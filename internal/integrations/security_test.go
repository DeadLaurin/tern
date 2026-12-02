package integrations

import (
	"context"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
)

func writeFile(t *testing.T, path string, data []byte) {
	t.Helper()
	if err := os.WriteFile(path, data, 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestDiffRejectsSymlinkAndTraversal(t *testing.T) {
	ctx := context.Background()
	repoDir, _ := initTestRepo(t)

	outside := t.TempDir()
	secret := filepath.Join(outside, "secret.txt")
	writeFile(t, secret, []byte("TOP-SECRET\n"))

	link := filepath.Join(repoDir, "leak.txt")
	if err := os.Symlink(secret, link); err != nil {
		t.Skipf("symlinks unavailable: %v", err)
	}
	if _, err := Diff(ctx, repoDir, "leak.txt", false); err == nil {
		t.Fatal("Diff followed a symlink outside the workspace, want error")
	}

	// Work from a subdirectory so "../secret.txt" is untracked but resolves
	// outside the declared workspace root.
	sub := filepath.Join(repoDir, "sub")
	if err := os.Mkdir(sub, 0o755); err != nil {
		t.Fatal(err)
	}
	if _, err := Diff(ctx, sub, "../secret.txt", false); err == nil {
		t.Fatal("Diff accepted ../ traversal outside the workspace, want error")
	}
}

func TestDiffUntrackedSizeCap(t *testing.T) {
	ctx := context.Background()
	repoDir, _ := initTestRepo(t)

	var b strings.Builder
	b.WriteString("head\n")
	for b.Len() < 200*1024 {
		b.WriteString(strings.Repeat("x", 1024))
		b.WriteByte('\n')
	}
	b.WriteString("TAIL-MARKER\n")
	writeFile(t, filepath.Join(repoDir, "big.txt"), []byte(b.String()))

	diff, err := Diff(ctx, repoDir, "big.txt", false)
	if err != nil {
		t.Fatalf("Diff: %v", err)
	}
	if !strings.Contains(diff, "diff truncated") {
		t.Fatal("expected the untracked diff to be truncated")
	}
	if strings.Contains(diff, "TAIL-MARKER") {
		t.Fatal("Diff read beyond the 64 KiB cap")
	}
	if len(diff) > maxDiffBytes+256 {
		t.Fatalf("diff length %d exceeds cap %d", len(diff), maxDiffBytes+256)
	}
}

func TestStatusPorcelainRenameWithSpaces(t *testing.T) {
	ctx := context.Background()
	repoDir, _ := initTestRepo(t)

	oldName := "old name.txt"
	newName := "new name.txt"
	writeFile(t, filepath.Join(repoDir, oldName), []byte("rename me\n"))
	if _, err := runCmd(ctx, defaultGitTimeout, repoDir, "git", "add", "--", oldName); err != nil {
		t.Fatal(err)
	}
	if _, err := runCmd(ctx, defaultGitTimeout, repoDir, "git", "commit", "-m", "add old name"); err != nil {
		t.Fatal(err)
	}
	if _, err := runCmd(ctx, defaultGitTimeout, repoDir, "git", "mv", "--", oldName, newName); err != nil {
		t.Fatalf("git mv: %v", err)
	}

	st := Status(ctx, repoDir)
	if len(st.Files) != 1 {
		t.Fatalf("expected 1 file, got %d: %+v", len(st.Files), st.Files)
	}
	fc := st.Files[0]
	if fc.Path != newName {
		t.Fatalf("Path = %q, want %q", fc.Path, newName)
	}
	if fc.OrigPath != oldName {
		t.Fatalf("OrigPath = %q, want %q", fc.OrigPath, oldName)
	}
	if fc.Status != "R" || !fc.Staged {
		t.Fatalf("unexpected rename change: %+v", fc)
	}
}

func TestUnstageOnUnbornBranch(t *testing.T) {
	ctx := context.Background()
	repoDir := t.TempDir()
	if _, err := runCmd(ctx, defaultGitTimeout, repoDir, "git", "init", "-b", "main"); err != nil {
		t.Fatal(err)
	}
	writeFile(t, filepath.Join(repoDir, "first.txt"), []byte("hello\n"))
	if err := Stage(ctx, repoDir, "first.txt"); err != nil {
		t.Fatal(err)
	}
	st := Status(ctx, repoDir)
	if st.StagedCount != 1 {
		t.Fatalf("StagedCount before unstage = %d, want 1", st.StagedCount)
	}
	// No HEAD exists yet: reset HEAD must fall back to rm --cached.
	if err := Unstage(ctx, repoDir, "first.txt"); err != nil {
		t.Fatalf("Unstage on unborn branch: %v", err)
	}
	st = Status(ctx, repoDir)
	if st.StagedCount != 0 {
		t.Fatalf("StagedCount after unstage = %d, want 0", st.StagedCount)
	}
	if len(st.Files) != 1 || !st.Files[0].Untracked {
		t.Fatalf("expected first.txt to be untracked, got %+v", st.Files)
	}
}

func TestValidPushBranch(t *testing.T) {
	valid := []string{"main", "feature/x", "fix-1", "a_b"}
	for _, branch := range valid {
		if !validPushBranch(branch) {
			t.Errorf("validPushBranch(%q) = false, want true", branch)
		}
	}
	invalid := []string{"", "HEAD", "-x", "--upload-pack=evil", "a b", "a\tb", "a\nb"}
	for _, branch := range invalid {
		if validPushBranch(branch) {
			t.Errorf("validPushBranch(%q) = true, want false", branch)
		}
	}
}

func TestRunCmdSeparatesStderr(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("uses sh")
	}
	ctx := context.Background()
	dir := t.TempDir()

	out, err := runCmd(ctx, defaultGitTimeout, dir, "sh", "-c", `echo 'warning: noisy' >&2; printf '{"ok":true}'`)
	if err != nil {
		t.Fatalf("runCmd: %v", err)
	}
	if out != `{"ok":true}` {
		t.Fatalf("stdout = %q, want JSON only (stderr leaked?)", out)
	}

	_, err = runCmd(ctx, defaultGitTimeout, dir, "sh", "-c", `echo 'boom happened' >&2; exit 3`)
	if err == nil {
		t.Fatal("expected error from failing command")
	}
	if !strings.Contains(err.Error(), "boom happened") {
		t.Fatalf("error %q does not include stderr", err)
	}
}

func installFakeWrangler(t *testing.T) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("uses a shell script")
	}
	binDir := t.TempDir()
	script := filepath.Join(binDir, "wrangler")
	if err := os.WriteFile(script, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", binDir)
	return binDir
}

func TestCloudflareRejectsUnsafeProjectName(t *testing.T) {
	ctx := context.Background()
	dir := t.TempDir()
	toml := "name = \"../evil/name\"\npages_build_output_dir = \"docs\"\n"
	writeFile(t, filepath.Join(dir, "wrangler.toml"), []byte(toml))

	st := DetectCloudflare(ctx, dir)
	if st.ProjectName != "" {
		t.Fatalf("ProjectName = %q, want empty after validation", st.ProjectName)
	}
	if st.Error == "" {
		t.Fatal("expected an error for an invalid Cloudflare project name")
	}
	if _, err := fetchLatestPagesDeployment(ctx, "acct", "token", "../evil"); err == nil {
		t.Fatal("fetchLatestPagesDeployment accepted an unsafe project name")
	}
}

func TestDeployCloudflareRejectsUnsafeOutputDir(t *testing.T) {
	installFakeWrangler(t)
	ctx := context.Background()

	dir := t.TempDir()
	outside := t.TempDir()
	toml := "name = \"tern-site\"\npages_build_output_dir = \"../outside\"\n"
	writeFile(t, filepath.Join(dir, "wrangler.toml"), []byte(toml))
	if _, err := DeployCloudflare(ctx, dir); err == nil {
		t.Fatal("DeployCloudflare accepted a pages dir outside the workspace")
	}

	// A symlinked output directory that escapes the workspace must also fail.
	link := filepath.Join(dir, "pages")
	if err := os.Symlink(outside, link); err != nil {
		t.Skipf("symlinks unavailable: %v", err)
	}
	toml = "name = \"tern-site\"\npages_build_output_dir = \"pages\"\n"
	writeFile(t, filepath.Join(dir, "wrangler.toml"), []byte(toml))
	if _, err := DeployCloudflare(ctx, dir); err == nil {
		t.Fatal("DeployCloudflare accepted a symlinked pages dir outside the workspace")
	}

	// Leading '-' could be parsed as a wrangler option.
	toml = "name = \"tern-site\"\npages_build_output_dir = \"-oops\"\n"
	writeFile(t, filepath.Join(dir, "wrangler.toml"), []byte(toml))
	if _, err := DeployCloudflare(ctx, dir); err == nil {
		t.Fatal("DeployCloudflare accepted an output dir starting with '-'")
	}
}

func TestDeployCloudflareRequiresWrangler(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("PATH semantics")
	}
	ctx := context.Background()
	dir := t.TempDir()
	toml := "name = \"tern-site\"\npages_build_output_dir = \"docs\"\n"
	writeFile(t, filepath.Join(dir, "wrangler.toml"), []byte(toml))
	t.Setenv("PATH", t.TempDir()) // no wrangler, no npx

	_, err := DeployCloudflare(ctx, dir)
	if err == nil {
		t.Fatal("expected an error when wrangler is not installed")
	}
	if !strings.Contains(err.Error(), "wrangler CLI not found") {
		t.Fatalf("error = %q, want actionable wrangler-not-found message", err)
	}
	if strings.Contains(err.Error(), "npx") {
		t.Fatalf("error mentions the removed npx fallback: %q", err)
	}
}
