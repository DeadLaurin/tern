package safepath

import (
	"errors"
	"os"
	"path/filepath"
	"testing"
)

func TestResolveWorkspacePath_BlocksTraversalAndSymlinkEscape(t *testing.T) {
	ws := t.TempDir()
	outside := t.TempDir()

	secret := filepath.Join(outside, "secret.txt")
	if err := os.WriteFile(secret, []byte("topsecret"), 0o600); err != nil {
		t.Fatal(err)
	}

	// Normal file inside workspace succeeds.
	okFile := filepath.Join(ws, "ok.txt")
	if err := os.WriteFile(okFile, []byte("hello"), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := ResolveWorkspacePath(ws, "ok.txt"); err != nil {
		t.Fatalf("expected ok.txt inside workspace, got %v", err)
	}

	// Relative .. escape fails.
	if _, err := ResolveWorkspacePath(ws, "../outside.txt"); !errors.Is(err, ErrOutsideWorkspace) {
		t.Fatalf("expected ErrOutsideWorkspace for .., got %v", err)
	}

	// Direct symlink to outside file fails.
	linkFile := filepath.Join(ws, "link.txt")
	if err := os.Symlink(secret, linkFile); err != nil {
		t.Fatal(err)
	}
	if _, err := ResolveWorkspacePath(ws, "link.txt"); !errors.Is(err, ErrOutsideWorkspace) {
		t.Fatalf("expected ErrOutsideWorkspace for file symlink, got %v", err)
	}

	// Symlinked directory pointing outside with non-existent child fails.
	linkDir := filepath.Join(ws, "escape_dir")
	if err := os.Symlink(outside, linkDir); err != nil {
		t.Fatal(err)
	}
	if _, err := ResolveWorkspacePath(ws, "escape_dir/new_file.txt"); !errors.Is(err, ErrOutsideWorkspace) {
		t.Fatalf("expected ErrOutsideWorkspace for symlinked dir new file, got %v", err)
	}
}

func TestReadWorkspaceFileCapped(t *testing.T) {
	ws := t.TempDir()
	p := filepath.Join(ws, "data.txt")
	if err := os.WriteFile(p, []byte("0123456789"), 0o600); err != nil {
		t.Fatal(err)
	}

	if _, _, err := ReadWorkspaceFileCapped(ws, "data.txt", 5, false, true); !errors.Is(err, ErrFileTooLarge) {
		t.Fatalf("expected ErrFileTooLarge, got %v", err)
	}

	data, trunc, err := ReadWorkspaceFileCapped(ws, "data.txt", 5, true, true)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if !trunc || string(data) != "01234" {
		t.Fatalf("got (%q, %v), want (\"01234\", true)", string(data), trunc)
	}

	// Reject directories.
	if _, _, err := ReadWorkspaceFileCapped(ws, ".", 100, false, false); !errors.Is(err, ErrNotRegularFile) {
		t.Fatalf("expected ErrNotRegularFile for dir, got %v", err)
	}
}
