package tools

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
	"unicode/utf8"
)

func TestBoundedBufferNeverSplitsUTF8(t *testing.T) {
	cases := []struct {
		name  string
		max   int
		input string
	}{
		{name: "two byte runes", max: 7, input: strings.Repeat("é", 30)},
		{name: "three byte runes", max: 8, input: strings.Repeat("日", 30)},
		{name: "four byte runes", max: 9, input: strings.Repeat("🙂", 30)},
		{name: "mixed", max: 13, input: strings.Repeat("aé日🙂", 40)},
		{name: "tiny", max: 1, input: strings.Repeat("é日🙂", 10)},
		{name: "one byte", max: 3, input: "abcdef"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			b := newBoundedBuffer(tc.max)
			// Feed the data in awkward chunks so a multi-byte rune can straddle
			// write boundaries and truncation boundaries.
			data := []byte(tc.input)
			for i := 0; i < len(data); {
				n := 1 + (i % 5)
				if i+n > len(data) {
					n = len(data) - i
				}
				if _, err := b.Write(data[i : i+n]); err != nil {
					t.Fatal(err)
				}
				i += n
				if got := b.String(); !utf8.ValidString(got) {
					t.Fatalf("invalid UTF-8 after chunk at %d: %q", i, got)
				}
			}
			got := b.String()
			if !utf8.ValidString(got) {
				t.Fatalf("invalid UTF-8: %q", got)
			}
			if !strings.Contains(got, "dropped") && len([]byte(got)) > tc.max {
				t.Fatalf("buffer exceeds max without a drop marker: %q", got)
			}
		})
	}
}

func TestBoundedBufferRetainsRecentValidTail(t *testing.T) {
	b := newBoundedBuffer(5)
	if _, err := b.Write([]byte("ab日🙂")); err != nil {
		t.Fatal(err)
	}
	got := b.String()
	if !utf8.ValidString(got) {
		t.Fatalf("invalid UTF-8: %q", got)
	}
	if !strings.Contains(got, "🙂") {
		t.Fatalf("recent rune dropped: %q", got)
	}
}

func TestBoundedBufferByteAtATimeUTF8(t *testing.T) {
	for _, max := range []int{1, 2, 3, 4, 5, 7} {
		b := newBoundedBuffer(max)
		data := []byte(strings.Repeat("aé日🙂", 20))
		for i := range data {
			if _, err := b.Write(data[i : i+1]); err != nil {
				t.Fatal(err)
			}
			if got := b.String(); !utf8.ValidString(got) {
				t.Fatalf("max=%d invalid UTF-8 at byte %d: %q", max, i, got)
			}
		}
	}
}

func TestRunForegroundPreservesStatusFooter(t *testing.T) {
	env := ExecEnv{WorkDir: t.TempDir(), OutputCap: 32}
	tool := NewBashTool()
	defer tool.Close()

	res, err := run(t, tool, env, map[string]any{
		"command": `printf 'abcdefghij%.0s' 1 2 3 4 5 6 7 8 9 10; exit 7`,
	})
	if err != nil {
		t.Fatal(err)
	}
	if !res.IsError {
		t.Fatalf("expected IsError, got %#v", res)
	}
	if !strings.HasSuffix(res.Output, "(command exited with status 7)") {
		t.Fatalf("status footer was truncated: %q", res.Output)
	}
	if !strings.Contains(res.Output, "[... truncated: showing") {
		t.Fatalf("command output was not truncated: %q", res.Output)
	}
	if res.Metadata["exit_code"] != 7 {
		t.Fatalf("exit_code = %v, want 7", res.Metadata["exit_code"])
	}
}

func TestRunForegroundTimeoutFooterPreserved(t *testing.T) {
	env := ExecEnv{WorkDir: t.TempDir(), OutputCap: 8}
	tool := NewBashTool()
	defer tool.Close()

	res, err := run(t, tool, env, map[string]any{
		"command":         `printf 'abcdefghij%.0s' 1 2 3 4 5 6 7 8 9 10; sleep 5`,
		"timeout_seconds": 1,
	})
	if err != nil {
		t.Fatal(err)
	}
	if !res.IsError || res.Metadata["timed_out"] != true {
		t.Fatalf("expected timeout, got %#v", res)
	}
	if !strings.HasSuffix(res.Output, "timed out after 1s)") {
		t.Fatalf("timeout footer was truncated: %q", res.Output)
	}
}

func TestReadAndEditRejectOversizedFiles(t *testing.T) {
	dir := t.TempDir()
	env := testEnv(t, dir)

	bigRead := filepath.Join(dir, "big-read.txt")
	if err := os.WriteFile(bigRead, []byte("x"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Truncate(bigRead, maxReadFileBytes+1); err != nil {
		t.Fatal(err)
	}
	if _, err := run(t, NewReadTool(), env, map[string]any{"path": "big-read.txt"}); err == nil {
		t.Fatal("ReadTool accepted an oversized file")
	}

	bigEdit := filepath.Join(dir, "big-edit.txt")
	if err := os.WriteFile(bigEdit, []byte("x"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Truncate(bigEdit, maxEditFileBytes+1); err != nil {
		t.Fatal(err)
	}
	if _, err := run(t, NewEditTool(), env, map[string]any{
		"path": "big-edit.txt", "old_string": "x", "new_string": "y",
	}); err == nil {
		t.Fatal("EditTool accepted an oversized file")
	}
	if _, err := run(t, NewMultiEditTool(), env, map[string]any{
		"path":  "big-edit.txt",
		"edits": []map[string]any{{"old_string": "x", "new_string": "y"}},
	}); err == nil {
		t.Fatal("MultiEditTool accepted an oversized file")
	}
}

func TestGlobAndGrepHonorContextCancellation(t *testing.T) {
	dir := t.TempDir()
	for i := 0; i < 50; i++ {
		writeFile(t, filepath.Join(dir, "sub", "f"+string(rune('a'+i%26))+".txt"), "needle\n")
	}
	env := testEnv(t, dir)
	ctx, cancel := context.WithCancel(context.Background())
	cancel()

	rawGlob, _ := json.Marshal(map[string]any{"pattern": "**/*.txt"})
	if _, err := NewGlobTool().Execute(ctx, env, rawGlob); !errors.Is(err, context.Canceled) {
		t.Fatalf("glob error = %v, want context.Canceled", err)
	}

	rawGrep, _ := json.Marshal(map[string]any{"pattern": "needle"})
	if _, err := NewGrepTool(true).Execute(ctx, env, rawGrep); !errors.Is(err, context.Canceled) {
		t.Fatalf("grep error = %v, want context.Canceled", err)
	}

	readCtx, readCancel := context.WithCancel(context.Background())
	readCancel()
	rawRead, _ := json.Marshal(map[string]any{"path": "any.txt"})
	if _, err := NewReadTool().Execute(readCtx, env, rawRead); !errors.Is(err, context.Canceled) {
		t.Fatalf("read error = %v, want context.Canceled", err)
	}
}

func TestReadToolDoesNotBlockForever(t *testing.T) {
	// A regression guard: even if a FIFO test is unavailable, a tool call must
	// return promptly for a cancelled context.
	dir := t.TempDir()
	writeFile(t, filepath.Join(dir, "f.txt"), "hello\n")
	env := testEnv(t, dir)
	ctx, cancel := context.WithTimeout(context.Background(), 50*time.Millisecond)
	defer cancel()
	raw, _ := json.Marshal(map[string]any{"path": "f.txt"})
	if _, err := NewReadTool().Execute(ctx, env, raw); err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
}
