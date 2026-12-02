package permission

import (
	"os"
	"path/filepath"
	"runtime"
	"testing"
)

func TestReadOnlyBashRejectsSecurityBypasses(t *testing.T) {
	rejected := []string{
		// Wrappers and path prefixes.
		"env sh -c id",
		"env FOO=bar cat /etc/passwd",
		"./cat /etc/passwd",
		"/bin/cat /etc/passwd",
		"/tmp/git status",
		"/usr/bin/cat /etc/passwd",
		"sudo cat /etc/passwd",
		"command cat /etc/passwd",
		"nohup cat /etc/passwd",
		// Compound commands and redirections.
		"git status && id",
		"git status; id",
		"git status | id",
		"git status || id",
		"git status &",
		"cat a > b",
		"cat a >> b",
		"cat a >| b",
		"cat a &> b",
		"cat a <> b",
		"cat < a",
		"echo $(id)",
		"echo `id`",
		"cat <(id)",
		"cat >(id)",
		// Quoted/escaped dangerous flags.
		`find . "-delete"`,
		`find . '-de'lete`,
		`find . "-exec" rm {} \;`,
		`find . "-fprint" out.txt`,
		`sed "-i" 's/a/b/' file`,
		`sed "-ni" 's/a/b/' file`,
		`sed "-Ei" 's/a/b/' file`,
		`sed "--in-place" 's/a/b/' file`,
		`sed 's/a/b/e' file`,
		`sed -e's/a/b/e' file`,
		`sed -ne's/a/b/e' file`,
		`sed -e'1w out.txt' file`,
		`sed 's/a/b/w out.txt' file`,
		`sed '1w out.txt' file`,
		`sed '1e id' file`,
		`sed '/needle/e id' file`,
		`sed '1{ e id }' file`,
		`sed '1{ s/a/b/e }' file`,
		`sed '1{ w out.txt }' file`,
		`sort "-o" out.txt in.txt`,
		`sort "-ro" out.txt in.txt`,
		`sort --output=out.txt in.txt`,
		// git global/subcommand escapes.
		"git -c core.fsmonitor=evil status",
		"git -ccore.fsmonitor=evil status",
		"git --config-env=core.fsmonitor=evil status",
		"git --exec-path=/tmp/evil status",
		"git --git-dir=/tmp/evil status",
		"git ls-remote --upload-pack=evil origin",
		"git ls-remote origin --upload-pack evil",
		"git log --output=x",
		"git reflog expire --expire=now --all",
		"git reflog delete HEAD@{0}",
		// go execution flags/subcommands.
		"go test ./...",
		"go test -race ./...",
		"go vet ./...",
		"go list -toolexec=evil ./...",
		"go list -vettool=evil ./...",
		"go list -o out ./...",
		"go env -w GOPATH=/tmp",
		"go env -u GOPATH",
		// ripgrep / yq.
		"rg --pre evil foo",
		"rg --pre=evil foo",
		"rg --pre-glob '*.go' foo",
		"yq -i '.a = 1' file.yaml",
		"yq --inplace '.a = 1' file.yaml",
		// Other file-writing flags.
		"sort --compress-program=evil in.txt",
		"tree -o out.txt .",
		"file -C -m magic",
		"file --compile -m magic",
		"date -s 2020-01-01",
		"date -us 2020-01-01",
		"date --set=2020-01-01",
		"git diff --ext-diff",
		"git cat-file --filters HEAD:file",
		"git show --textconv HEAD:file",
	}
	for _, cmd := range rejected {
		t.Run("reject/"+cmd, func(t *testing.T) {
			if IsReadOnlyBashCommand(cmd) {
				t.Fatalf("IsReadOnlyBashCommand(%q) = true, want false", cmd)
			}
		})
	}
}

func TestReadOnlyBashAllowsSafeForms(t *testing.T) {
	allowed := []string{
		"git status",
		"git -C /repo status",
		"git log --oneline -5",
		"cat 'file with spaces.txt'",
		"find . -name '*.go'",
		"sed -n '1,10p' file.txt",
		"sed -E 's/a/b/g' file.txt",
		"date -Is",
		"sort -n in.txt",
		"rg foo",
		"go version",
		"go list ./...",
		"go env GOPATH",
		"go doc fmt.Println",
		"env",
		"ls *.go",
	}
	for _, cmd := range allowed {
		t.Run("allow/"+cmd, func(t *testing.T) {
			if !IsReadOnlyBashCommand(cmd) {
				t.Fatalf("IsReadOnlyBashCommand(%q) = false, want true", cmd)
			}
		})
	}
}

func TestAllowBashRequiresEverySegment(t *testing.T) {
	tests := []struct {
		name    string
		allow   []string
		command string
		want    bool
	}{
		{"simple match", []string{"git status"}, "git status", true},
		{"extra safe segment", []string{"git status", "git diff"}, "git status && git diff", true},
		{"compound unallowed segment", []string{"git status"}, "git status && id", false},
		{"semicolon unallowed segment", []string{"git status"}, "git status; id", false},
		{"pipeline unallowed segment", []string{"git status"}, "git status | id", false},
		{"sudo is not stripped", []string{"git status"}, "sudo git status", false},
		{"doas is not stripped", []string{"git status"}, "doas git status", false},
		{"env is not stripped", []string{"git status"}, "env git status", false},
		{"whole command pattern does not cross separators", []string{"git status && id"}, "git status && id", false},
		{"wildcard does not cross separators", []string{"git status*"}, "git status && id", false},
		{"redirection rejects", []string{"git status"}, "git status > /tmp/out", false},
		{"append redirection rejects", []string{"git status"}, "git status >> /tmp/out", false},
		{"background rejects", []string{"git status"}, "git status &", false},
		{"command substitution rejects", []string{"git status"}, "git status $(id)", false},
		{"backtick substitution rejects", []string{"git status"}, "git status `id`", false},
		{"process substitution rejects", []string{"git status"}, "git status <(id)", false},
		{"dynamic flag rejects", []string{"git *"}, "git $FLAG status", false},
		{"quoted allowed command", []string{"git status"}, `"git" "status"`, true},
		{"nested wrapper must also match", []string{"sh -c *"}, "sh -c 'id'", false},
		{"nested wrapper both match", []string{"sh -c *", "id"}, "sh -c 'id'", true},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			_, got := matchAllowBash(tt.allow, tt.command)
			if got != tt.want {
				t.Fatalf("matchAllowBash(%v, %q) = %v, want %v", tt.allow, tt.command, got, tt.want)
			}
		})
	}
}

func TestDenyBashInspectsNestedCommandsAndPrefixes(t *testing.T) {
	patterns := []string{"curl *", "evil *"}
	tests := []struct {
		command string
		want    bool
	}{
		{"curl x", true},
		{"sudo curl x", true},
		{"sudo -u root curl x", true},
		{"env VAR=1 curl x", true},
		{"env -u VAR curl x", true},
		{"echo ok && curl x", true},
		{"sh -c 'curl x'", true},
		{"bash -lc 'curl x'", true},
		{"eval 'curl x'", true},
		{"xargs curl x", true},
		{"xargs -n 1 curl x", true},
		{"xargs -I{} curl x", true},
		{"find . -exec curl x {} \\;", true},
		{"echo ok", false},
		{"sudo echo ok", false},
	}
	for _, tt := range tests {
		t.Run(tt.command, func(t *testing.T) {
			if _, got := matchAnyBash(patterns, tt.command); got != tt.want {
				t.Fatalf("matchAnyBash(%v, %q) = %v, want %v", patterns, tt.command, got, tt.want)
			}
		})
	}
}

func TestDefaultDenyWrapperPrefixes(t *testing.T) {
	denied := []string{
		"sudo -u root rm -rf /",
		"sudo --user=root rm -rf /",
		"sudo --preserve-env rm -rf /",
		"doas -u root rm -rf /",
		"env VAR=1 rm -rf /",
		"env -u VAR rm -rf /",
		"env sh -c 'rm -rf /'",
		"exec -c rm -rf /",
		"exec -a fake rm -rf /",
		"command -p rm -rf /",
		"nohup -- rm -rf /",
		"sudo sh -c 'rm -rf /'",
		"sh -lc 'rm -rf /'",
		"bash --noprofile --norc -c 'rm -rf /'",
		"sh -o pipefail -c 'rm -rf /'",
		"eval 'rm -rf /'",
		"xargs -n 1 rm -rf /",
		"find . -exec rm -rf / {} \\;",
		"busybox rm -rf /",
		"/bin/busybox rm -rf /",
		"rm -rf /.",
		"rm -rf /tmp/../etc",
		"rm -rf /tmp/../etc/passwd",
		"rm -rf //",
	}
	for _, cmd := range denied {
		t.Run("deny/"+cmd, func(t *testing.T) {
			if reason, ok := DefaultBashDenyReason(cmd); !ok {
				t.Fatalf("expected %q to be denied", cmd)
			} else if reason == "" {
				t.Fatalf("expected a non-empty reason for %q", cmd)
			}
		})
	}

	allowed := []string{
		"rm -rf /tmp/build",
		"rm -rf /home/user/project/dist",
		"rm -rf ./build",
		"sudo -u root rm -rf /tmp/build",
	}
	for _, cmd := range allowed {
		t.Run("allow/"+cmd, func(t *testing.T) {
			if reason, ok := DefaultBashDenyReason(cmd); ok {
				t.Fatalf("expected %q to be allowed, got deny: %s", cmd, reason)
			}
		})
	}
}

func TestIsProtectedTargetCleaning(t *testing.T) {
	fixedHome(t)
	protected := []string{
		"/",
		"//",
		"/.",
		"/./",
		"/tmp/../etc",
		"/tmp/../etc/passwd",
		"/tmp/../",
		"~",
		"~/",
		"~/*",
		"$HOME",
		"${HOME}",
		"$HOME/*",
		"/etc",
		"/etc/*",
		"/etc/**",
		"/usr/local/bin",
		"/var/log/system.log",
	}
	for _, p := range protected {
		t.Run("protected/"+p, func(t *testing.T) {
			if !isProtectedTarget(p) {
				t.Fatalf("isProtectedTarget(%q) = false, want true", p)
			}
		})
	}

	allowed := []string{
		"/tmp/build",
		"/home/user/project",
		"~/code",
		"$HOME/code",
	}
	for _, p := range allowed {
		t.Run("allowed/"+p, func(t *testing.T) {
			if isProtectedTarget(p) {
				t.Fatalf("isProtectedTarget(%q) = true, want false", p)
			}
		})
	}

	if runtime.GOOS == "darwin" {
		for _, p := range []string{"/ETC/passwd", "/Private/etc/passwd"} {
			if !isProtectedTarget(p) {
				t.Fatalf("isProtectedTarget(%q) = false, want true on darwin", p)
			}
		}
	}
	if reason, ok := DefaultBashDenyReason("rm -rf /tmp/../etc"); !ok {
		t.Fatal("rm -rf /tmp/../etc should be denied")
	} else if reason == "" {
		t.Fatal("expected a deny reason")
	}
}

func TestWorkspaceSymlinkContainment(t *testing.T) {
	root := t.TempDir()
	ws := filepath.Join(root, "ws")
	outside := filepath.Join(root, "outside")
	if err := os.MkdirAll(ws, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(outside, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(outside, filepath.Join(ws, "escape")); err != nil {
		t.Skipf("symlink not supported: %v", err)
	}
	e := New(Policy{Mode: ModeAutoEdit, WorkDir: ws})
	for _, path := range []string{
		"escape/new.txt",
		filepath.Join(ws, "escape", "new.txt"),
	} {
		d := e.Check(CheckRequest{ToolName: "write", Path: path, WorkDir: ws})
		if d.IsAllow() {
			t.Fatalf("auto-edit allowed write through escaping symlink %q: %v", path, d)
		}
	}

	inside := filepath.Join(ws, "inside.txt")
	if d := e.Check(CheckRequest{ToolName: "write", Path: inside, WorkDir: ws}); !d.IsAllow() {
		t.Fatalf("auto-edit should allow a normal workspace file: %v", d)
	}
}

func TestSensitiveWriteThroughSymlink(t *testing.T) {
	root := t.TempDir()
	ws := filepath.Join(root, "ws")
	if err := os.MkdirAll(ws, 0o755); err != nil {
		t.Fatal(err)
	}
	target := filepath.Join(ws, "passwd-link")
	if err := os.Symlink("/etc/passwd", target); err != nil {
		t.Skipf("symlink not supported: %v", err)
	}
	e := New(Policy{Mode: ModeYolo, WorkDir: ws})
	if d := e.Check(CheckRequest{ToolName: "write", Path: "passwd-link", WorkDir: ws}); !d.IsDeny() {
		t.Fatalf("write through symlink to /etc/passwd = %v, want deny", d)
	}

	dirLink := filepath.Join(ws, "etc-dir")
	if err := os.Symlink("/etc", dirLink); err != nil {
		t.Skipf("symlink not supported: %v", err)
	}
	if d := e.Check(CheckRequest{ToolName: "write", Path: "etc-dir/passwd", WorkDir: ws}); !d.IsDeny() {
		t.Fatalf("write through symlink to /etc = %v, want deny", d)
	}
}

func TestSensitivePathCaseFolding(t *testing.T) {
	if runtime.GOOS != "darwin" {
		t.Skip("case-insensitive path matching is a darwin/windows guarantee")
	}
	e := New(Policy{Mode: ModeYolo, WorkDir: t.TempDir()})
	for _, p := range []string{"/ETC/passwd", "/Private/etc/passwd"} {
		if d := e.Check(CheckRequest{ToolName: "write", Path: p}); !d.IsDeny() {
			t.Fatalf("write to %q = %v, want deny", p, d)
		}
	}
}

func TestWorkspaceSymlinkDotDotContainment(t *testing.T) {
	root := t.TempDir()
	ws := filepath.Join(root, "ws")
	outside := filepath.Join(root, "outside")
	sibling := filepath.Join(root, "sibling")
	for _, dir := range []string{ws, outside, sibling} {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Symlink(outside, filepath.Join(ws, "escape")); err != nil {
		t.Skipf("symlink not supported: %v", err)
	}
	e := New(Policy{Mode: ModeAutoEdit, WorkDir: ws})
	for _, path := range []string{
		"escape/../sibling/evil.txt",
		ws + string(filepath.Separator) + "escape/../sibling/evil.txt",
	} {
		d := e.Check(CheckRequest{ToolName: "write", Path: path, WorkDir: ws})
		if d.IsAllow() {
			t.Fatalf("auto-edit allowed write through symlink/.. escape %q: %v", path, d)
		}
	}
}

func TestSensitiveWriteThroughSymlinkDotDot(t *testing.T) {
	root := t.TempDir()
	ws := filepath.Join(root, "ws")
	if err := os.MkdirAll(ws, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink("/etc", filepath.Join(ws, "etclink")); err != nil {
		t.Skipf("symlink not supported: %v", err)
	}
	e := New(Policy{Mode: ModeYolo, WorkDir: ws})
	if d := e.Check(CheckRequest{ToolName: "write", Path: "etclink/../etc/passwd", WorkDir: ws}); !d.IsDeny() {
		t.Fatalf("write through symlink/.. to /etc/passwd = %v, want deny", d)
	}
}

func TestProtectedTargetSymlinkDotDot(t *testing.T) {
	root := t.TempDir()
	link := filepath.Join(root, "etclink")
	if err := os.Symlink("/etc", link); err != nil {
		t.Skipf("symlink not supported: %v", err)
	}
	path := link + string(filepath.Separator) + ".." + string(filepath.Separator) + "etc" + string(filepath.Separator) + "passwd"
	if !isProtectedTarget(path) {
		t.Fatalf("isProtectedTarget(%q) = false, want true", path)
	}
}
