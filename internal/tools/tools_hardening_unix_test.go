//go:build !windows

package tools

import (
	"context"
	"encoding/json"
	"path/filepath"
	"syscall"
	"testing"
	"time"
)

// TestReadAndEditRejectFIFO ensures a named pipe can never hang a tool waiting
// for a writer. The tools must reject it before opening.
func TestReadAndEditRejectFIFO(t *testing.T) {
	dir := t.TempDir()
	env := testEnv(t, dir)
	fifo := filepath.Join(dir, "pipe")
	if err := syscall.Mkfifo(fifo, 0o600); err != nil {
		t.Skipf("mkfifo unavailable: %v", err)
	}

	runWithDeadline := func(name string, tool Tool, args map[string]any, wantErr bool) {
		t.Helper()
		raw, err := json.Marshal(args)
		if err != nil {
			t.Fatal(err)
		}
		done := make(chan error, 1)
		go func() {
			_, err := tool.Execute(context.Background(), env, raw)
			done <- err
		}()
		select {
		case err := <-done:
			if wantErr && err == nil {
				t.Fatalf("%s accepted a FIFO", name)
			}
		case <-time.After(2 * time.Second):
			t.Fatalf("%s hung on a FIFO", name)
		}
	}

	runWithDeadline("read", NewReadTool(), map[string]any{"path": "pipe"}, true)
	runWithDeadline("edit", NewEditTool(), map[string]any{
		"path": "pipe", "old_string": "x", "new_string": "y",
	}, true)
	runWithDeadline("multi_edit", NewMultiEditTool(), map[string]any{
		"path":  "pipe",
		"edits": []map[string]any{{"old_string": "x", "new_string": "y"}},
	}, true)
	// grep may legitimately skip an unreadable non-regular file; the contract
	// is that it returns instead of blocking forever.
	runWithDeadline("grep", NewGrepTool(true), map[string]any{
		"pattern": "x", "path": "pipe",
	}, false)
}
