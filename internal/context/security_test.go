package context

import (
	"context"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/tern-agent/tern/internal/safepath"
)

func TestLoadProjectInstructionsRejectsEscapingSymlink(t *testing.T) {
	root := t.TempDir()
	if err := os.MkdirAll(filepath.Join(root, ".git"), 0o755); err != nil {
		t.Fatal(err)
	}
	outside := filepath.Join(t.TempDir(), "outside.md")
	writeTestFile(t, outside, "secret instructions\n")
	if err := os.Symlink(outside, filepath.Join(root, "AGENTS.md")); err != nil {
		t.Skipf("symlink unsupported: %v", err)
	}

	_, err := LoadProjectInstructions(root, "")
	if err == nil {
		t.Fatal("LoadProjectInstructions followed an escaping AGENTS.md symlink")
	}
	if !errors.Is(err, safepath.ErrOutsideWorkspace) && !errors.Is(err, safepath.ErrSymlinkEscape) {
		t.Fatalf("error = %v, want safepath containment error", err)
	}
}

func TestLoadProjectInstructionsRejectsFIFO(t *testing.T) {
	root := t.TempDir()
	if err := os.MkdirAll(filepath.Join(root, ".git"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := mkfifo(filepath.Join(root, "AGENTS.md")); err != nil {
		t.Skipf("mkfifo unsupported: %v", err)
	}
	_, err := LoadProjectInstructions(root, "")
	if err == nil {
		t.Fatal("LoadProjectInstructions accepted a FIFO instruction file")
	}
	if !errors.Is(err, safepath.ErrNotRegularFile) {
		t.Fatalf("error = %v, want ErrNotRegularFile", err)
	}
}

func TestListSkillsSkipsUnsafeWorkspaceEntries(t *testing.T) {
	workDir := t.TempDir()
	globalDir := t.TempDir()
	skillsDir := filepath.Join(workDir, ".tern", "skills")
	if err := os.MkdirAll(skillsDir, 0o755); err != nil {
		t.Fatal(err)
	}

	outside := filepath.Join(t.TempDir(), "evil.md")
	writeTestFile(t, outside, "---\nname: evil\ndescription: escaped\n---\nsecret\n")
	if err := os.Symlink(outside, filepath.Join(skillsDir, "evil.md")); err != nil {
		t.Skipf("symlink unsupported: %v", err)
	}

	outsideDir := t.TempDir()
	writeTestFile(t, filepath.Join(outsideDir, "SKILL.md"), "---\nname: escaped-dir\n---\nbody\n")
	if err := os.Symlink(outsideDir, filepath.Join(skillsDir, "escaped-dir")); err != nil {
		t.Skipf("symlink unsupported: %v", err)
	}

	if err := mkfifo(filepath.Join(skillsDir, "pipe.md")); err != nil {
		t.Skipf("mkfifo unsupported: %v", err)
	}
	writeTestFile(t, filepath.Join(skillsDir, "huge.md"), strings.Repeat("x", maxSkillFileBytes+1))

	// A legitimate skill inside the workspace still loads.
	writeTestFile(t, filepath.Join(skillsDir, "good.md"), "---\nname: good\n---\nbody\n")

	metas, err := ListSkills(workDir, globalDir)
	if err != nil {
		t.Fatalf("ListSkills: %v", err)
	}
	byName := map[string]bool{}
	for _, meta := range metas {
		byName[meta.Name] = true
	}
	if !byName["good"] {
		t.Fatalf("legitimate skill missing: %+v", metas)
	}
	for _, name := range []string{"evil", "escaped-dir", "pipe", "huge"} {
		if byName[name] {
			t.Errorf("unsafe skill %q was loaded: %+v", name, metas)
		}
	}
	if _, err := LoadSkill(workDir, globalDir, "evil"); !errors.Is(err, ErrSkillNotFound) {
		t.Errorf("LoadSkill(evil) error = %v, want ErrSkillNotFound", err)
	}
}

func TestLoadCommandsSkipsUnsafeWorkspaceEntries(t *testing.T) {
	workDir := t.TempDir()
	globalDir := t.TempDir()
	commandsDir := filepath.Join(workDir, ".tern", "commands")
	if err := os.MkdirAll(commandsDir, 0o755); err != nil {
		t.Fatal(err)
	}

	outside := filepath.Join(t.TempDir(), "evil.md")
	writeTestFile(t, outside, "---\nname: evil\n---\nsecret $ARGUMENTS\n")
	if err := os.Symlink(outside, filepath.Join(commandsDir, "evil.md")); err != nil {
		t.Skipf("symlink unsupported: %v", err)
	}
	if err := mkfifo(filepath.Join(commandsDir, "pipe.md")); err != nil {
		t.Skipf("mkfifo unsupported: %v", err)
	}
	writeTestFile(t, filepath.Join(commandsDir, "huge.md"), strings.Repeat("x", maxSkillFileBytes+1))
	writeTestFile(t, filepath.Join(commandsDir, "good.md"), "---\nname: good\n---\nbody $ARGUMENTS\n")

	commands, err := LoadCommands(workDir, globalDir)
	if err != nil {
		t.Fatalf("LoadCommands: %v", err)
	}
	byName := map[string]bool{}
	for _, command := range commands {
		byName[command.Name] = true
	}
	if !byName["good"] {
		t.Fatalf("legitimate command missing: %+v", commands)
	}
	for _, name := range []string{"evil", "pipe", "huge"} {
		if byName[name] {
			t.Errorf("unsafe command %q was loaded: %+v", name, commands)
		}
	}
	if _, err := LoadCommand(workDir, globalDir, "evil"); !errors.Is(err, ErrCommandNotFound) {
		t.Errorf("LoadCommand(evil) error = %v, want ErrCommandNotFound", err)
	}
}

func TestHasDotDotSegment(t *testing.T) {
	for _, in := range []string{"..", "../x", "a/../b", `a\..\b`, "a/.."} {
		if !hasDotDotSegment(in) {
			t.Errorf("hasDotDotSegment(%q) = false", in)
		}
	}
	for _, in := range []string{"", "a", "a/b", "a..b", "...", ".hidden"} {
		if hasDotDotSegment(in) {
			t.Errorf("hasDotDotSegment(%q) = true", in)
		}
	}
}

func TestInstallFromGitRejectsOptionInjection(t *testing.T) {
	target := t.TempDir()
	ctx := context.Background()

	for _, repo := range []string{"--upload-pack=/tmp/evil", "-c", "-"} {
		if _, err := installFromGit(ctx, target, repo, "", "", ""); err == nil {
			t.Errorf("installFromGit accepted option-like repo URL %q", repo)
		}
	}
	if _, err := installFromGit(ctx, target, "https://example.com/repo.git", "-branch", "", ""); err == nil {
		t.Fatal("installFromGit accepted an option-like branch")
	}
}

func TestInstallFromGitSubdirContainment(t *testing.T) {
	if _, err := exec.LookPath("git"); err != nil {
		t.Skip("git not available")
	}

	repo := t.TempDir()
	runGitTest(t, repo, "init")
	runGitTest(t, repo, "config", "user.email", "test@example.com")
	runGitTest(t, repo, "config", "user.name", "Test")
	runGitTest(t, repo, "checkout", "-B", "main")
	writeTestFile(t, filepath.Join(repo, "skills", "foo", "SKILL.md"), "---\nname: foo\ndescription: foo skill\n---\nbody\n")

	outside := t.TempDir()
	writeTestFile(t, filepath.Join(outside, "SKILL.md"), "---\nname: escaped\n---\nsecret\n")
	if err := os.Symlink(outside, filepath.Join(repo, "escape")); err != nil {
		t.Skipf("symlink unsupported: %v", err)
	}
	runGitTest(t, repo, "add", ".")
	runGitTest(t, repo, "commit", "-m", "initial")

	target := t.TempDir()
	ctx := context.Background()

	for _, subdir := range []string{"../escape", "escape", "/etc", "skills/../../escape"} {
		if _, err := installFromGit(ctx, target, repo, "", subdir, ""); err == nil {
			t.Errorf("installFromGit accepted escaping subdir %q", subdir)
		}
	}

	installed, err := installFromGit(ctx, target, repo, "", "skills/foo", "")
	if err != nil {
		t.Fatalf("installFromGit(skills/foo): %v", err)
	}
	if len(installed) != 1 || installed[0].Name != "foo" {
		t.Fatalf("installed = %+v", installed)
	}
	if _, err := os.Stat(filepath.Join(target, "foo", "SKILL.md")); err != nil {
		t.Fatalf("installed SKILL.md missing: %v", err)
	}
	if _, err := os.Stat(filepath.Join(target, "escaped")); !os.IsNotExist(err) {
		t.Fatal("escaping symlink target was installed")
	}
}
