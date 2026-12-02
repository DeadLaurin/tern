package config

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"github.com/tern-agent/tern/internal/safepath"
)

// TrustedWorkspacesFile is the file name of the out-of-repo workspace trust
// store, relative to ConfigDir().
const TrustedWorkspacesFile = "trusted_workspaces.json"

// TrustedWorkspace is one approved workspace and the manifest hash that was
// approved with it. If any executable/config file under .tern/ changes, the
// manifest hash no longer matches and the workspace must be re-approved.
type TrustedWorkspace struct {
	// Path is the canonical, symlink-resolved workspace path.
	Path string `json:"path"`
	// ManifestHash is the SHA-256 hash of the workspace's .tern/ manifest.
	ManifestHash string `json:"manifest_hash"`
	// TrustedAt records when the workspace was approved.
	TrustedAt time.Time `json:"trusted_at"`
}

type trustStoreFile struct {
	Workspaces map[string]TrustedWorkspace `json:"workspaces"`
}

var (
	trustManifestFiles = []string{
		"config.toml",
		"mcp.toml",
		"hooks.toml",
		"theme.css",
	}
	trustManifestDirs = []string{
		"plugins",
		"agents",
	}
)

func trustStorePath(configDir string) string {
	return filepath.Join(configDir, TrustedWorkspacesFile)
}

func loadTrustStoreAt(configDir string) (trustStoreFile, error) {
	store := trustStoreFile{Workspaces: map[string]TrustedWorkspace{}}
	path := trustStorePath(configDir)
	data, err := os.ReadFile(path)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return store, nil
		}
		return store, fmt.Errorf("config: read workspace trust store %s: %w", path, err)
	}
	if len(strings.TrimSpace(string(data))) == 0 {
		return store, nil
	}
	if err := json.Unmarshal(data, &store); err != nil {
		return store, fmt.Errorf("config: decode workspace trust store %s: %w", path, err)
	}
	if store.Workspaces == nil {
		store.Workspaces = map[string]TrustedWorkspace{}
	}
	return store, nil
}

func saveTrustStoreAt(configDir string, store trustStoreFile) error {
	if strings.TrimSpace(configDir) == "" {
		return errors.New("config: config directory must not be empty")
	}
	if store.Workspaces == nil {
		store.Workspaces = map[string]TrustedWorkspace{}
	}
	if err := os.MkdirAll(configDir, 0o700); err != nil {
		return fmt.Errorf("config: create config directory %s: %w", configDir, err)
	}
	if err := os.Chmod(configDir, 0o700); err != nil {
		return fmt.Errorf("config: secure config directory %s: %w", configDir, err)
	}

	data, err := json.MarshalIndent(store, "", "  ")
	if err != nil {
		return fmt.Errorf("config: encode workspace trust store: %w", err)
	}
	data = append(data, '\n')

	tmp, err := os.CreateTemp(configDir, ".trusted_workspaces-*.json")
	if err != nil {
		return fmt.Errorf("config: create temporary trust store: %w", err)
	}
	tmpPath := tmp.Name()
	cleanup := func() {
		_ = tmp.Close()
		_ = os.Remove(tmpPath)
	}
	if err := tmp.Chmod(0o600); err != nil {
		cleanup()
		return fmt.Errorf("config: secure temporary trust store: %w", err)
	}
	if _, err := tmp.Write(data); err != nil {
		cleanup()
		return fmt.Errorf("config: write temporary trust store: %w", err)
	}
	if err := tmp.Sync(); err != nil {
		cleanup()
		return fmt.Errorf("config: sync trust store: %w", err)
	}
	if err := tmp.Close(); err != nil {
		_ = os.Remove(tmpPath)
		return fmt.Errorf("config: close trust store: %w", err)
	}

	path := trustStorePath(configDir)
	if err := os.Rename(tmpPath, path); err != nil {
		_ = os.Remove(tmpPath)
		return fmt.Errorf("config: install trust store %s: %w", path, err)
	}
	if err := os.Chmod(path, 0o600); err != nil {
		return fmt.Errorf("config: secure trust store %s: %w", path, err)
	}
	return nil
}

func canonicalWorkspacePath(workDir string) (string, error) {
	workDir = strings.TrimSpace(workDir)
	if workDir == "" {
		return "", errors.New("config: workspace directory must not be empty")
	}
	resolved, err := safepath.ResolveWithAncestors(workDir)
	if err != nil {
		return "", fmt.Errorf("config: resolve workspace %s: %w", workDir, err)
	}
	return filepath.Clean(resolved), nil
}

func trustKey(canonicalPath string) string {
	return safepath.NormalizeForComparison(canonicalPath)
}

// WorkspaceManifestHash returns a deterministic SHA-256 hash over the
// executable/config files under <workDir>/.tern that can influence a session:
// config.toml, mcp.toml, hooks.toml, theme.css, and every regular file under
// plugins/ and agents/. Missing files are simply skipped. Files/symlinks that
// escape the workspace are ignored.
func WorkspaceManifestHash(workDir string) (string, error) {
	canonical, err := canonicalWorkspacePath(workDir)
	if err != nil {
		return "", err
	}
	ternDir := filepath.Join(canonical, ".tern")

	type manifestEntry struct {
		relPath string
		full    string
	}
	var entries []manifestEntry

	addFile := func(rel string) {
		full := filepath.Join(ternDir, filepath.FromSlash(rel))
		entries = append(entries, manifestEntry{relPath: rel, full: full})
	}
	for _, name := range trustManifestFiles {
		addFile(name)
	}
	for _, dir := range trustManifestDirs {
		root := filepath.Join(ternDir, dir)
		if info, err := os.Stat(root); err != nil || !info.IsDir() {
			continue
		}
		_ = filepath.WalkDir(root, func(p string, d os.DirEntry, walkErr error) error {
			if walkErr != nil {
				return nil
			}
			if d.IsDir() {
				if d.Name() == ".git" {
					return filepath.SkipDir
				}
				return nil
			}
			rel, relErr := filepath.Rel(ternDir, p)
			if relErr != nil {
				return nil
			}
			entries = append(entries, manifestEntry{relPath: filepath.ToSlash(rel), full: p})
			return nil
		})
	}

	sort.Slice(entries, func(i, j int) bool { return entries[i].relPath < entries[j].relPath })

	h := sha256.New()
	_, _ = io.WriteString(h, "tern-workspace-manifest-v1\n")
	for _, entry := range entries {
		if err := hashManifestEntry(h, canonical, entry.relPath, entry.full); err != nil {
			if errors.Is(err, safepath.ErrOutsideWorkspace) || errors.Is(err, safepath.ErrSymlinkEscape) {
				return "", fmt.Errorf("config: workspace manifest contains an escaping path %s: %w", entry.relPath, err)
			}
			// Missing and non-regular entries cannot influence a session and are
			// not part of the trusted manifest; loaders reject them as well.
			continue
		}
	}
	return hex.EncodeToString(h.Sum(nil)), nil
}

func hashManifestEntry(h io.Writer, workDir, relPath, fullPath string) error {
	// Reject symlinks and paths that resolve outside the workspace.
	resolved, err := safepath.ResolveWorkspacePath(workDir, fullPath)
	if err != nil {
		return err
	}
	info, err := os.Stat(resolved)
	if err != nil {
		return err
	}
	if !info.Mode().IsRegular() {
		return safepath.ErrNotRegularFile
	}

	f, err := os.Open(resolved)
	if err != nil {
		return err
	}
	defer f.Close()
	finfo, err := f.Stat()
	if err != nil {
		return err
	}
	if !finfo.Mode().IsRegular() {
		return safepath.ErrNotRegularFile
	}

	fileHash := sha256.New()
	if _, err := io.Copy(fileHash, f); err != nil {
		return err
	}
	_, _ = fmt.Fprintf(h, "%s\x00%s\x00%d\x00%o\x00%s\n",
		relPath, finfo.Mode().Type().String(), finfo.Size(), finfo.Mode().Perm(),
		hex.EncodeToString(fileHash.Sum(nil)))
	return nil
}

// HasProjectExtensions reports whether workDir/.tern contains any file or
// directory that can extend tern's behaviour and therefore requires explicit
// workspace trust.
func HasProjectExtensions(workDir string) bool {
	canonical, err := canonicalWorkspacePath(workDir)
	if err != nil {
		return false
	}
	ternDir := filepath.Join(canonical, ".tern")
	if info, err := os.Lstat(ternDir); err != nil || !info.IsDir() {
		return false
	}
	for _, name := range trustManifestFiles {
		if _, err := os.Lstat(filepath.Join(ternDir, name)); err == nil {
			return true
		}
	}
	for _, name := range trustManifestDirs {
		root := filepath.Join(ternDir, name)
		info, err := os.Lstat(root)
		if err != nil {
			continue
		}
		if info.Mode()&os.ModeSymlink != 0 {
			return true
		}
		if !info.IsDir() {
			continue
		}
		entries, err := os.ReadDir(root)
		if err == nil && len(entries) > 0 {
			return true
		}
	}
	return false
}

// IsWorkspaceTrusted reports whether workDir has been approved and its current
// .tern manifest still matches the approved hash.
func IsWorkspaceTrusted(workDir string) (bool, error) {
	configDir, err := ConfigDir()
	if err != nil {
		return false, err
	}
	return isWorkspaceTrustedIn(configDir, workDir)
}

func isWorkspaceTrustedIn(configDir, workDir string) (bool, error) {
	canonical, err := canonicalWorkspacePath(workDir)
	if err != nil {
		return false, err
	}
	store, err := loadTrustStoreAt(configDir)
	if err != nil {
		return false, err
	}
	entry, ok := store.Workspaces[trustKey(canonical)]
	if !ok {
		return false, nil
	}
	hash, err := WorkspaceManifestHash(canonical)
	if err != nil {
		return false, err
	}
	return entry.ManifestHash != "" && entry.ManifestHash == hash, nil
}

// TrustWorkspace records workDir as trusted using its current manifest hash.
// Subsequent changes to .tern executable/config files invalidate the trust.
func TrustWorkspace(workDir string) error {
	configDir, err := ConfigDir()
	if err != nil {
		return err
	}
	return trustWorkspaceIn(configDir, workDir)
}

func trustWorkspaceIn(configDir, workDir string) error {
	canonical, err := canonicalWorkspacePath(workDir)
	if err != nil {
		return err
	}
	hash, err := WorkspaceManifestHash(canonical)
	if err != nil {
		return err
	}
	store, err := loadTrustStoreAt(configDir)
	if err != nil {
		return err
	}
	store.Workspaces[trustKey(canonical)] = TrustedWorkspace{
		Path:         canonical,
		ManifestHash: hash,
		TrustedAt:    time.Now().UTC(),
	}
	return saveTrustStoreAt(configDir, store)
}

// UntrustWorkspace removes any trust entry for workDir.
func UntrustWorkspace(workDir string) error {
	configDir, err := ConfigDir()
	if err != nil {
		return err
	}
	return untrustWorkspaceIn(configDir, workDir)
}

func untrustWorkspaceIn(configDir, workDir string) error {
	canonical, err := canonicalWorkspacePath(workDir)
	if err != nil {
		return err
	}
	store, err := loadTrustStoreAt(configDir)
	if err != nil {
		return err
	}
	delete(store.Workspaces, trustKey(canonical))
	return saveTrustStoreAt(configDir, store)
}

// ListTrustedWorkspaces returns all approved workspaces, sorted by path.
func ListTrustedWorkspaces() ([]TrustedWorkspace, error) {
	configDir, err := ConfigDir()
	if err != nil {
		return nil, err
	}
	store, err := loadTrustStoreAt(configDir)
	if err != nil {
		return nil, err
	}
	out := make([]TrustedWorkspace, 0, len(store.Workspaces))
	for _, entry := range store.Workspaces {
		out = append(out, entry)
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Path < out[j].Path })
	return out, nil
}
