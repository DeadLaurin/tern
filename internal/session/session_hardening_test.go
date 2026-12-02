package session

import (
	"bytes"
	"errors"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/tern-agent/tern/internal/provider"
)

func TestLatestForWorkDirIsWorkspaceStrict(t *testing.T) {
	store, err := NewStore(t.TempDir())
	if err != nil {
		t.Fatalf("NewStore: %v", err)
	}
	root := t.TempDir()
	workA := filepath.Join(root, "a")
	workB := filepath.Join(root, "b")
	if err := os.MkdirAll(workA, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(workB, 0o755); err != nil {
		t.Fatal(err)
	}

	olderA := mustCreate(t, store, SessionMeta{Name: "a-old", Model: "m", WorkDir: workA})
	mustAppend(t, olderA, provider.Message{Role: provider.RoleUser, Content: "a old"})
	time.Sleep(5 * time.Millisecond)
	b := mustCreate(t, store, SessionMeta{Name: "b", Model: "m", WorkDir: workB})
	mustAppend(t, b, provider.Message{Role: provider.RoleUser, Content: "b"})
	time.Sleep(5 * time.Millisecond)
	// Touch the older A session so it is the newest overall, and also the
	// newest session for workA.
	mustAppend(t, olderA, provider.Message{Role: provider.RoleAssistant, Content: "a reply"})

	got, err := store.LatestForWorkDir(workA + string(filepath.Separator) + "." + string(filepath.Separator))
	if err != nil {
		t.Fatalf("LatestForWorkDir(workA): %v", err)
	}
	if got.ID() != olderA.ID() {
		t.Fatalf("LatestForWorkDir(workA) = %q, want %q", got.ID(), olderA.ID())
	}

	got, err = store.LatestForWorkDir(workB)
	if err != nil {
		t.Fatalf("LatestForWorkDir(workB): %v", err)
	}
	if got.ID() != b.ID() {
		t.Fatalf("LatestForWorkDir(workB) = %q, want %q", got.ID(), b.ID())
	}

	if _, err := store.LatestForWorkDir(filepath.Join(root, "missing")); !errors.Is(err, ErrSessionNotFound) {
		t.Fatalf("LatestForWorkDir(missing) error = %v, want ErrSessionNotFound", err)
	}

	// Latest keeps its documented cross-directory fallback for --continue.
	fallback, err := store.Latest(filepath.Join(root, "missing"))
	if err != nil {
		t.Fatalf("Latest fallback: %v", err)
	}
	if fallback.ID() != olderA.ID() {
		t.Fatalf("Latest fallback = %q, want newest overall %q", fallback.ID(), olderA.ID())
	}
}

func TestTruncatedTrailingJSONLRecoversAndPreservesTaint(t *testing.T) {
	store, err := NewStore(t.TempDir())
	if err != nil {
		t.Fatalf("NewStore: %v", err)
	}
	s := mustCreate(t, store, SessionMeta{Name: "truncated", Model: "m", WorkDir: "/repo"})
	mustAppend(t, s, provider.Message{Role: provider.RoleUser, Content: "hello"})
	if err := s.AppendMessageExternal(provider.Message{Role: provider.RoleTool, Content: "<untrusted>", ToolCallID: "c1"}, true); err != nil {
		t.Fatalf("AppendMessageExternal: %v", err)
	}
	if err := s.AppendUsage(provider.Usage{TotalTokens: 7}, 0.01, "h"); err != nil {
		t.Fatalf("AppendUsage: %v", err)
	}
	mustAppend(t, s, provider.Message{Role: provider.RoleAssistant, Content: "goodbye"})

	path := s.Path()
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	// Chop the final message record in half, leaving an unterminated fragment.
	content := bytes.TrimSuffix(raw, []byte("\n"))
	lastNL := bytes.LastIndexByte(content, '\n')
	if lastNL < 0 {
		t.Fatal("no newline in transcript")
	}
	tail := content[lastNL+1:]
	fragment := tail[:len(tail)/2]
	if err := os.WriteFile(path, append(content[:lastNL+1], fragment...), 0o600); err != nil {
		t.Fatal(err)
	}

	reopened, err := store.Open(s.ID())
	if err != nil {
		t.Fatalf("Open with truncated trailing line: %v", err)
	}
	msgs, flags := reopened.ReplayMessagesWithFlags()
	if len(msgs) != 2 {
		t.Fatalf("recovered messages = %d, want 2", len(msgs))
	}
	if !flags[1] {
		t.Fatalf("external taint lost on recovery: flags = %v", flags)
	}
	if msgs[1].Content != "<untrusted>" {
		t.Fatalf("tool message = %q", msgs[1].Content)
	}
	if _, cost := reopened.Usage(); cost != 0.01 {
		t.Fatalf("usage before truncated tail lost: cost = %v", cost)
	}

	// Appending after recovery must repair the fragment instead of gluing the
	// new record onto it.
	if err := reopened.AppendMessage(provider.Message{Role: provider.RoleUser, Content: "after repair"}); err != nil {
		t.Fatalf("append after truncated tail: %v", err)
	}
	reopenedAgain, err := store.Open(s.ID())
	if err != nil {
		t.Fatalf("reopen after repair: %v", err)
	}
	msgs, flags = reopenedAgain.ReplayMessagesWithFlags()
	if len(msgs) != 3 {
		t.Fatalf("messages after repair = %d, want 3", len(msgs))
	}
	if flags[0] || !flags[1] || flags[2] {
		t.Fatalf("external flags after repair = %v, want [false true false]", flags)
	}

	// Corrupt a terminated interior line: that is real damage, not a partial
	// append, and must still fail loudly.
	if err := os.WriteFile(path, []byte("{\"type\":\"message\"\n"+string(raw[lastNL+1:])), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := store.Open(s.ID()); err == nil {
		t.Fatal("expected corruption error for malformed terminated line")
	}
}

func TestReplayFallbackPreservesExternalFlags(t *testing.T) {
	store, err := NewStore(t.TempDir())
	if err != nil {
		t.Fatalf("NewStore: %v", err)
	}
	s := mustCreate(t, store, SessionMeta{Name: "fallback", Model: "m", WorkDir: "/repo"})
	mustAppend(t, s, provider.Message{Role: provider.RoleUser, Content: "trusted"})
	if err := s.AppendMessageExternal(provider.Message{Role: provider.RoleTool, Content: "untrusted"}, true); err != nil {
		t.Fatal(err)
	}

	// Damage the file after the session was opened so replay must use the
	// in-memory fallback.
	if err := os.WriteFile(s.Path(), []byte("not json\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	msgs, flags := s.ReplayMessagesWithFlags()
	if len(msgs) != 2 || len(flags) != 2 {
		t.Fatalf("fallback replay = %d messages, %d flags", len(msgs), len(flags))
	}
	if flags[0] || !flags[1] {
		t.Fatalf("fallback external flags = %v, want [false true]", flags)
	}
}

func TestSessionFileAndDirectoryPermissions(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX permissions are not meaningful on Windows")
	}
	base := t.TempDir()
	store, err := NewStore(base)
	if err != nil {
		t.Fatalf("NewStore: %v", err)
	}
	if info, err := os.Stat(store.Dir()); err != nil {
		t.Fatal(err)
	} else if perm := info.Mode().Perm(); perm != 0o700 {
		t.Fatalf("sessions dir perm = %04o, want 0700", perm)
	}

	s := mustCreate(t, store, SessionMeta{Name: "perm", Model: "m", WorkDir: "/repo"})
	if info, err := os.Stat(s.Path()); err != nil {
		t.Fatal(err)
	} else if perm := info.Mode().Perm(); perm != 0o600 {
		t.Fatalf("session file perm = %04o, want 0600", perm)
	}
	if err := s.AppendMessage(provider.Message{Role: provider.RoleUser, Content: "x"}); err != nil {
		t.Fatal(err)
	}
	if info, err := os.Stat(s.Path()); err != nil {
		t.Fatal(err)
	} else if perm := info.Mode().Perm(); perm != 0o600 {
		t.Fatalf("appended session file perm = %04o, want 0600", perm)
	}
}

func TestTotalUsageDepthTwoNotDoubleCounted(t *testing.T) {
	store, err := NewStore(t.TempDir())
	if err != nil {
		t.Fatalf("NewStore: %v", err)
	}
	parent := mustCreate(t, store, SessionMeta{Name: "parent", Model: "m", WorkDir: "/repo"})
	if err := parent.AppendUsage(provider.Usage{TotalTokens: 100}, 0.10, "p"); err != nil {
		t.Fatal(err)
	}
	child, err := parent.CreateChild("call-1", "agent-1", "scout", "child", "", "")
	if err != nil {
		t.Fatalf("CreateChild: %v", err)
	}
	if err := child.AppendUsage(provider.Usage{TotalTokens: 20}, 0.02, "c"); err != nil {
		t.Fatal(err)
	}
	grandchild, err := child.CreateChild("call-2", "agent-2", "scout", "grandchild", "", "")
	if err != nil {
		t.Fatalf("CreateChild depth 2: %v", err)
	}
	if err := grandchild.AppendUsage(provider.Usage{TotalTokens: 5}, 0.005, "g"); err != nil {
		t.Fatal(err)
	}

	if u, cost := grandchild.TotalUsage(); u.TotalTokens != 5 || cost != 0.005 {
		t.Fatalf("grandchild TotalUsage = %+v, %v", u, cost)
	}
	if u, cost := child.TotalUsage(); u.TotalTokens != 25 || cost != 0.025 {
		t.Fatalf("child TotalUsage = %+v, %v, want 25 tokens / 0.025", u, cost)
	}
	u, cost := parent.TotalUsage()
	if u.TotalTokens != 125 {
		t.Fatalf("parent TotalUsage tokens = %d, want 125 (no double counting)", u.TotalTokens)
	}
	if cost < 0.124999 || cost > 0.125001 {
		t.Fatalf("parent TotalUsage cost = %v, want 0.125", cost)
	}

	// The store-wide view must agree with the in-memory rollup.
	stats, err := store.Stats()
	if err != nil {
		t.Fatalf("Stats: %v", err)
	}
	if stats.TotalUsage.TotalTokens != 125 {
		t.Fatalf("Stats total tokens = %d, want 125", stats.TotalUsage.TotalTokens)
	}
	if len(stats.Sessions) != 1 || !strings.EqualFold(stats.Sessions[0].ID, parent.ID()) {
		t.Fatalf("unexpected stats sessions: %+v", stats.Sessions)
	}
}
