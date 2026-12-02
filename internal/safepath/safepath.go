package safepath

import (
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"strings"
)

var (
	// ErrOutsideWorkspace indicates a path resolves outside the workspace root.
	ErrOutsideWorkspace = errors.New("path resolves outside workspace")
	// ErrSymlinkEscape indicates a symlink points outside the allowed root or is disallowed.
	ErrSymlinkEscape = errors.New("symlink escapes workspace")
	// ErrNotRegularFile indicates the target is a device, FIFO, socket, or directory rather than a regular file.
	ErrNotRegularFile = errors.New("not a regular file")
	// ErrFileTooLarge indicates a file exceeds the configured byte cap.
	ErrFileTooLarge = errors.New("file exceeds maximum allowed size")
)

// ResolveWithAncestors resolves symlinks for path as far as existing filesystem
// ancestors allow, then re-attaches any non-existent trailing path components.
// This ensures path containment and deny-path checks cannot be bypassed by
// creating a file through a symlinked parent directory.
func ResolveWithAncestors(p string) (string, error) {
	if p == "" {
		return "", errors.New("empty path")
	}
	abs, err := filepath.Abs(p)
	if err != nil {
		return "", err
	}
	abs = filepath.Clean(abs)

	// Fast path: full path exists.
	if resolved, err := filepath.EvalSymlinks(abs); err == nil {
		return filepath.Clean(resolved), nil
	}

	// Walk upward until we find the deepest existing ancestor.
	var tail []string
	cur := abs
	for {
		parent := filepath.Dir(cur)
		if parent == cur {
			// Reached filesystem root without finding an existing entry.
			return abs, nil
		}
		tail = append(tail, filepath.Base(cur))
		cur = parent
		if resolved, err := filepath.EvalSymlinks(cur); err == nil {
			// Re-attach tail in reverse order.
			parts := make([]string, 0, len(tail)+1)
			parts = append(parts, filepath.Clean(resolved))
			for i := len(tail) - 1; i >= 0; i-- {
				parts = append(parts, tail[i])
			}
			return filepath.Clean(filepath.Join(parts...)), nil
		}
	}
}

// NormalizeForComparison normalizes a path for prefix/equality comparisons,
// folding case on case-insensitive platforms (darwin, windows) and resolving
// macOS /private/etc -> /etc aliases cleanly when compared consistently.
func NormalizeForComparison(p string) string {
	cleaned := filepath.Clean(p)
	if runtime.GOOS == "darwin" || runtime.GOOS == "windows" {
		return strings.ToLower(cleaned)
	}
	return cleaned
}

// IsContained reports whether candidate is equal to or strictly inside root,
// resolving symlinks up to the deepest existing ancestor on both paths.
func IsContained(root, candidate string) (bool, error) {
	if root == "" || candidate == "" {
		return false, errors.New("root and candidate are required")
	}
	resRoot, err := ResolveWithAncestors(root)
	if err != nil {
		return false, err
	}
	resCand, err := ResolveWithAncestors(candidate)
	if err != nil {
		return false, err
	}
	return isPathWithin(resRoot, resCand), nil
}

func isPathWithin(root, candidate string) bool {
	nRoot := NormalizeForComparison(root)
	nCand := NormalizeForComparison(candidate)
	if nCand == nRoot {
		return true
	}
	sep := string(filepath.Separator)
	if !strings.HasSuffix(nRoot, sep) {
		nRoot += sep
	}
	return strings.HasPrefix(nCand, nRoot)
}

// ResolveWorkspacePath resolves rel (or an absolute path) relative to workDir,
// verifies via deepest-ancestor symlink resolution that it stays strictly
// inside workDir, and returns the resolved absolute path.
func ResolveWorkspacePath(workDir, target string) (string, error) {
	if workDir == "" {
		return "", errors.New("workspace directory is empty")
	}
	if target == "" {
		return "", errors.New("target path is empty")
	}
	resRoot, err := ResolveWithAncestors(workDir)
	if err != nil {
		return "", fmt.Errorf("resolve workspace root: %w", err)
	}
	joined := target
	if !filepath.IsAbs(joined) {
		joined = filepath.Join(workDir, target)
	}
	resTarget, err := ResolveWithAncestors(joined)
	if err != nil {
		return "", fmt.Errorf("resolve target path: %w", err)
	}
	if !isPathWithin(resRoot, resTarget) {
		return "", fmt.Errorf("%w: %s", ErrOutsideWorkspace, target)
	}
	return resTarget, nil
}

// ResolveExistingRegularFile resolves target within workDir, rejects symlinks
// that escape workDir (and optionally rejects symlinks altogether when
// disallowSymlink is true), verifies the target is a regular file (never a
// FIFO, device, socket, or directory), and returns the resolved path and size.
func ResolveExistingRegularFile(workDir, target string, disallowSymlink bool) (string, os.FileInfo, error) {
	joined := target
	if !filepath.IsAbs(joined) {
		joined = filepath.Join(workDir, target)
	}
	if disallowSymlink {
		linfo, err := os.Lstat(joined)
		if err != nil {
			return "", nil, err
		}
		if linfo.Mode()&os.ModeSymlink != 0 {
			return "", nil, fmt.Errorf("%w: %s", ErrSymlinkEscape, target)
		}
	}
	resolved, err := ResolveWorkspacePath(workDir, target)
	if err != nil {
		return "", nil, err
	}
	info, err := os.Stat(resolved)
	if err != nil {
		return "", nil, err
	}
	if !info.Mode().IsRegular() {
		return "", nil, fmt.Errorf("%w: %s", ErrNotRegularFile, target)
	}
	return resolved, info, nil
}

// ReadRegularFileCapped opens path after verifying it is a regular file (never
// blocking on FIFOs/devices) and reads at most maxBytes bytes. If the file
// exceeds maxBytes and allowTruncate is false, ErrFileTooLarge is returned.
func ReadRegularFileCapped(path string, maxBytes int64, allowTruncate bool) ([]byte, bool, error) {
	info, err := os.Stat(path)
	if err != nil {
		return nil, false, err
	}
	if !info.Mode().IsRegular() {
		return nil, false, fmt.Errorf("%w: %s", ErrNotRegularFile, path)
	}
	if maxBytes > 0 && !allowTruncate && info.Size() > maxBytes {
		return nil, false, fmt.Errorf("%w: %d > %d", ErrFileTooLarge, info.Size(), maxBytes)
	}
	f, err := os.Open(path)
	if err != nil {
		return nil, false, err
	}
	defer f.Close()

	// Re-check fstat on the open descriptor to avoid TOCTOU swap to FIFO/device.
	finfo, err := f.Stat()
	if err != nil {
		return nil, false, err
	}
	if !finfo.Mode().IsRegular() {
		return nil, false, fmt.Errorf("%w: %s", ErrNotRegularFile, path)
	}

	if maxBytes <= 0 {
		data, err := io.ReadAll(f)
		return data, false, err
	}

	lr := io.LimitReader(f, maxBytes+1)
	data, err := io.ReadAll(lr)
	if err != nil {
		return nil, false, err
	}
	if int64(len(data)) > maxBytes {
		if !allowTruncate {
			return nil, true, fmt.Errorf("%w: exceeds %d bytes", ErrFileTooLarge, maxBytes)
		}
		return data[:maxBytes], true, nil
	}
	return data, false, nil
}

// ReadWorkspaceFileCapped resolves target inside workDir, rejects escaping
// symlinks (and direct symlinks when disallowSymlink is true), verifies regular
// file status, and reads up to maxBytes.
func ReadWorkspaceFileCapped(workDir, target string, maxBytes int64, allowTruncate, disallowSymlink bool) ([]byte, bool, error) {
	resolved, _, err := ResolveExistingRegularFile(workDir, target, disallowSymlink)
	if err != nil {
		return nil, false, err
	}
	return ReadRegularFileCapped(resolved, maxBytes, allowTruncate)
}
