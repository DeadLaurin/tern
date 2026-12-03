package main

import (
	"archive/tar"
	"archive/zip"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"strings"
	"time"

	"github.com/tern-agent/tern/internal/config"
)

const defaultUpdateRepo = "DeadLaurin/tern"

// maxUpdateBinarySize bounds the decompressed size of the tern binary in an
// update archive. Archives are untrusted input, so decompression must never be
// allowed to exhaust memory or disk. It is a variable (not a constant) only so
// tests can exercise the limit without allocating 256 MiB.
var maxUpdateBinarySize int64 = 256 << 20 // 256 MiB

var (
	updateRepoPattern  = regexp.MustCompile(`^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$`)
	updateTagPattern   = regexp.MustCompile(`^[A-Za-z0-9._+-]+$`)
	githubAPIBase      = "https://api.github.com"
	githubDownloadBase = "https://github.com"
	// executablePath is a variable so commands can be tested without touching
	// the real tern binary.
	executablePath = os.Executable
)

type updateOptions struct {
	Repo           string
	CurrentVersion string
	GOOS           string
	GOARCH         string
	Client         *http.Client
	APIBase        string
	DownloadBase   string
	TargetPath     string
	Force          bool
	Experimental   bool
}

func printUpdateUsage(w io.Writer) {
	fmt.Fprintln(w, `tern update - update tern to the latest release

Usage:
  tern update [experimental|stable] [--check] [--force]
  tern update --experimental [--check] [--force]
  tern experimental update [--check] [--force]

Flags:
      --experimental   install or update to the latest experimental Rust pre-release
      --check          report whether an update is available without installing it
      --force          reinstall the latest release even if already up to date
  -h, --help           show this help`)
}

func runExperimentalCommand(args []string, out, errOut io.Writer) int {
	if len(args) == 0 || args[0] == "-h" || args[0] == "--help" || args[0] == "help" {
		fmt.Fprintln(out, `tern experimental - manage the experimental pure-Rust build of tern

Usage:
  tern experimental update [--check] [--force]

Commands:
  update    install or update to the latest experimental Rust pre-release`)
		return 0
	}
	switch strings.ToLower(strings.TrimSpace(args[0])) {
	case "update":
		forwarded := append([]string{"--experimental"}, args[1:]...)
		return runUpdateCommand(forwarded, out, errOut)
	default:
		fmt.Fprintf(errOut, "tern experimental: unknown subcommand %q (try \"tern experimental update\")\n", args[0])
		return 2
	}
}

func runUpdateCommand(args []string, out, errOut io.Writer) int {
	// Allow channel positional arg either before or after flags (e.g.
	// `tern update experimental --check` and `tern update --check experimental`).
	flagArgs := make([]string, 0, len(args))
	var posArgs []string
	for _, a := range args {
		if strings.HasPrefix(a, "-") {
			flagArgs = append(flagArgs, a)
		} else {
			posArgs = append(posArgs, a)
		}
	}

	fs := flag.NewFlagSet("tern update", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	var checkOnly, force, experimental, help bool
	fs.BoolVar(&checkOnly, "check", false, "report whether an update is available without installing it")
	fs.BoolVar(&force, "force", false, "reinstall the latest release even if already up to date")
	fs.BoolVar(&experimental, "experimental", false, "install or update to the latest experimental Rust pre-release")
	fs.BoolVar(&help, "help", false, "show help")
	fs.BoolVar(&help, "h", false, "show help")
	if err := fs.Parse(flagArgs); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			printUpdateUsage(out)
			return 0
		}
		fmt.Fprintf(errOut, "tern update: %v\n", err)
		return 2
	}
	if help {
		printUpdateUsage(out)
		return 0
	}
	if len(posArgs) > 1 {
		fmt.Fprintf(errOut, "tern update: unexpected argument %q\n", posArgs[1])
		return 2
	}
	if len(posArgs) == 1 {
		switch strings.ToLower(strings.TrimSpace(posArgs[0])) {
		case "experimental", "exp", "rust":
			experimental = true
		case "stable":
			experimental = false
		default:
			fmt.Fprintf(errOut, "tern update: unexpected argument %q (expected \"experimental\" or \"stable\")\n", posArgs[0])
			return 2
		}
	}

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
	defer cancel()

	repo := strings.TrimSpace(os.Getenv("TERN_UPDATE_REPO"))
	if repo == "" {
		repo = defaultUpdateRepo
	}
	opts := updateOptions{
		Repo:           repo,
		CurrentVersion: version,
		GOOS:           runtime.GOOS,
		GOARCH:         runtime.GOARCH,
		Force:          force,
		Experimental:   experimental,
	}

	channelLabel := "stable"
	if experimental {
		channelLabel = "experimental"
	}

	if checkOnly {
		release, available, err := checkForUpdateDetails(ctx, opts)
		if err != nil {
			fmt.Fprintf(errOut, "tern update: %v\n", err)
			return 1
		}
		if available {
			if experimental {
				fmt.Fprintf(out, "Update available (%s): %s (current %s)\n", channelLabel, release.Tag, version)
			} else {
				fmt.Fprintf(out, "Update available: %s (current %s)\n", release.Tag, version)
			}
			printReleaseNotes(out, release.Tag, release.Body)
		} else {
			fmt.Fprintf(out, "tern is already up to date (%s)\n", release.Tag)
		}
		return 0
	}

	if experimental {
		fmt.Fprintf(out, "Checking for tern experimental updates from %s...\n", repo)
	} else {
		fmt.Fprintf(out, "Checking for tern updates from %s...\n", repo)
	}
	applyUpdateDefaults(&opts)
	release, err := resolveTargetRelease(ctx, opts)
	if err != nil {
		fmt.Fprintf(errOut, "tern update: %v\n", err)
		return 1
	}
	tag, updated, err := performUpdateFromRelease(ctx, opts, release)
	if err != nil {
		fmt.Fprintf(errOut, "tern update: %v\n", err)
		return 1
	}
	if !updated {
		fmt.Fprintf(out, "tern is already up to date (%s)\n", tag)
		return 0
	}
	fmt.Fprintf(out, "Updated tern to %s. Run tern to see what's new.\n", tag)
	markPendingChangelog(tag)
	return 0
}

// markPendingChangelog records that an update just completed so the TUI shows
// the What's New modal once on its next launch instead of dumping release notes
// into the terminal during `tern update`.
func markPendingChangelog(tag string) {
	configDir, err := config.ConfigDir()
	if err != nil || strings.TrimSpace(configDir) == "" {
		return
	}
	_ = os.MkdirAll(configDir, 0o755)
	_ = os.WriteFile(filepath.Join(configDir, "pending_changelog"), []byte(strings.TrimSpace(tag)+"\n"), 0o600)
}

// releaseNotesMaxLines caps how much of a release body is printed.
const releaseNotesMaxLines = 16

// printReleaseNotes renders a release body under a "What's new" header,
// skipping the block entirely when the body is empty.
func printReleaseNotes(out io.Writer, tag, body string) {
	notes := formatReleaseNotes(body, releaseNotesMaxLines)
	if notes == "" {
		return
	}
	fmt.Fprintf(out, "What's new in %s:\n%s\n", tag, notes)
}

// formatReleaseNotes trims empty edges, collapses repeated blank lines,
// indents the body, and caps it at maxLines (a value <= 0 means no cap).
func formatReleaseNotes(body string, maxLines int) string {
	body = strings.ReplaceAll(body, "\r\n", "\n")
	body = strings.ReplaceAll(body, "\r", "\n")

	cleaned := make([]string, 0)
	blank := false
	for _, line := range strings.Split(body, "\n") {
		line = strings.TrimRight(line, " \t")
		if strings.TrimSpace(line) == "" {
			if len(cleaned) == 0 || blank {
				continue
			}
			blank = true
			cleaned = append(cleaned, "")
			continue
		}
		blank = false
		cleaned = append(cleaned, line)
	}
	for len(cleaned) > 0 && cleaned[len(cleaned)-1] == "" {
		cleaned = cleaned[:len(cleaned)-1]
	}

	truncated := false
	if maxLines > 0 && len(cleaned) > maxLines {
		cleaned = cleaned[:maxLines]
		for len(cleaned) > 0 && cleaned[len(cleaned)-1] == "" {
			cleaned = cleaned[:len(cleaned)-1]
		}
		truncated = true
	}
	if len(cleaned) == 0 {
		return ""
	}

	var b strings.Builder
	for _, line := range cleaned {
		if line == "" {
			b.WriteString("\n")
			continue
		}
		b.WriteString("  ")
		b.WriteString(line)
		b.WriteString("\n")
	}
	if truncated {
		b.WriteString("  ...\n")
	}
	return strings.TrimSuffix(b.String(), "\n")
}

func applyUpdateDefaults(opts *updateOptions) {
	if opts.Repo == "" {
		opts.Repo = defaultUpdateRepo
	}
	if opts.GOOS == "" {
		opts.GOOS = runtime.GOOS
	}
	if opts.GOARCH == "" {
		opts.GOARCH = runtime.GOARCH
	}
	if opts.Client == nil {
		opts.Client = &http.Client{Timeout: 60 * time.Second}
	}
	if opts.APIBase == "" {
		opts.APIBase = githubAPIBase
	}
	if opts.DownloadBase == "" {
		opts.DownloadBase = githubDownloadBase
	}
}

// checkForUpdate reports the latest release tag and whether it differs from
// the current version without downloading or replacing anything.
func checkForUpdate(ctx context.Context, opts updateOptions) (string, bool, error) {
	release, available, err := checkForUpdateDetails(ctx, opts)
	if err != nil {
		return "", false, err
	}
	return release.Tag, available, nil
}

// checkForUpdateDetails is checkForUpdate plus the release body, so callers can
// show release notes alongside the availability notice.
func checkForUpdateDetails(ctx context.Context, opts updateOptions) (releaseInfo, bool, error) {
	applyUpdateDefaults(&opts)
	release, err := resolveTargetRelease(ctx, opts)
	if err != nil {
		return releaseInfo{}, false, err
	}
	available := updateAvailableForChannel(release.Tag, opts.CurrentVersion, opts.Experimental)
	return release, available, nil
}

func resolveTargetRelease(ctx context.Context, opts updateOptions) (releaseInfo, error) {
	if opts.Experimental {
		return latestExperimentalRelease(ctx, opts.Client, opts.APIBase, opts.Repo)
	}
	return latestRelease(ctx, opts.Client, opts.APIBase, opts.Repo)
}

func performUpdate(ctx context.Context, opts updateOptions) (string, bool, error) {
	applyUpdateDefaults(&opts)
	release, err := resolveTargetRelease(ctx, opts)
	if err != nil {
		return "", false, err
	}
	return performUpdateFromRelease(ctx, opts, release)
}

// performUpdateFromRelease installs an already-fetched release, avoiding a
// second API call when the caller also needs its release notes.
func performUpdateFromRelease(ctx context.Context, opts updateOptions, release releaseInfo) (string, bool, error) {
	tag := release.Tag
	if err := validateUpdateRepo(opts.Repo); err != nil {
		return tag, false, err
	}
	if err := validateReleaseTag(tag); err != nil {
		return tag, false, err
	}
	if !opts.Force && !updateAvailableForChannel(tag, opts.CurrentVersion, opts.Experimental) {
		return tag, false, nil
	}

	releaseVersion := strings.TrimPrefix(tag, "v")
	asset := updateAssetName(releaseVersion, opts.GOOS, opts.GOARCH)
	base := fmt.Sprintf("%s/%s/releases/download/%s",
		strings.TrimRight(opts.DownloadBase, "/"), opts.Repo, tag)

	archive, err := download(ctx, opts.Client, base+"/"+asset)
	if err != nil {
		return tag, false, err
	}
	checksums, err := download(ctx, opts.Client, base+"/checksums.txt")
	if err != nil {
		return tag, false, err
	}
	if err := verifyChecksum(asset, archive, checksums); err != nil {
		return tag, false, err
	}
	binary, mode, err := extractBinary(asset, archive, opts.GOOS)
	if err != nil {
		return tag, false, err
	}
	if err := replaceExecutable(opts.TargetPath, binary, mode); err != nil {
		return tag, false, err
	}
	return tag, true, nil
}

func normalizeVersion(v string) string {
	v = strings.TrimSpace(v)
	v = strings.TrimPrefix(v, "v")
	return v
}

func isExperimentalVersion(v string) bool {
	lower := strings.ToLower(strings.TrimSpace(v))
	return strings.HasPrefix(lower, "exp-") ||
		strings.HasPrefix(lower, "experimental-") ||
		strings.Contains(lower, "-exp") ||
		strings.Contains(lower, "experimental")
}

// updateAvailableForChannel reports whether latest should be installed over
// current for the requested channel. Cross-channel switches (stable <->
// experimental) are always treated as updates whenever normalized tags differ.
func updateAvailableForChannel(latest, current string, experimental bool) bool {
	if normalizeVersion(latest) == normalizeVersion(current) {
		return false
	}
	if experimental != isExperimentalVersion(current) {
		return true
	}
	if experimental {
		return true
	}
	return updateAvailable(latest, current)
}

// updateAvailable reports whether latest is an update over current. Semantic
// versions are compared numerically so a lower release can never silently
// downgrade the running binary. Non-semver builds (dev, test, custom) accept
// any different release.
func updateAvailable(latest, current string) bool {
	if _, ok := parseSemver(current); ok {
		return isNewerVersion(latest, current)
	}
	return normalizeVersion(latest) != normalizeVersion(current)
}

func validateUpdateRepo(repo string) error {
	if !updateRepoPattern.MatchString(strings.TrimSpace(repo)) {
		return fmt.Errorf("invalid update repository %q (want owner/name)", repo)
	}
	return nil
}

func validateReleaseTag(tag string) error {
	if !updateTagPattern.MatchString(strings.TrimSpace(tag)) {
		return fmt.Errorf("invalid release tag %q", tag)
	}
	return nil
}

// isNewerVersion reports whether latest is strictly newer than current using
// major.minor.patch comparison. Non-semver current versions (such as "dev" or
// "test") return false so passive update checks never nag local builds.
func isNewerVersion(latest, current string) bool {
	lParts, lOK := parseSemver(latest)
	cParts, cOK := parseSemver(current)
	if !lOK || !cOK {
		return false
	}
	for i := 0; i < 3; i++ {
		if lParts[i] != cParts[i] {
			return lParts[i] > cParts[i]
		}
	}
	return false
}

func parseSemver(v string) ([3]int, bool) {
	var parts [3]int
	v = normalizeVersion(v)
	if idx := strings.IndexAny(v, "-+"); idx >= 0 {
		v = v[:idx]
	}
	segs := strings.Split(v, ".")
	if len(segs) != 3 {
		return parts, false
	}
	for i, s := range segs {
		if s == "" {
			return parts, false
		}
		n := 0
		for _, ch := range s {
			if ch < '0' || ch > '9' {
				return parts, false
			}
			n = n*10 + int(ch-'0')
		}
		parts[i] = n
	}
	return parts, true
}

func checkUpdateQuick(ctx context.Context, currentVersion string) (string, bool, error) {
	if _, ok := parseSemver(currentVersion); !ok {
		return "", false, nil
	}
	repo := strings.TrimSpace(os.Getenv("TERN_UPDATE_REPO"))
	if repo == "" {
		repo = defaultUpdateRepo
	}
	client := &http.Client{Timeout: 2500 * time.Millisecond}
	tag, err := latestTag(ctx, client, githubAPIBase, repo)
	if err != nil {
		return "", false, err
	}
	return tag, isNewerVersion(tag, currentVersion), nil
}

func runVersionCommand(args []string, o runOptions) int {
	fs := flag.NewFlagSet("tern version", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	var noCheck, help bool
	fs.BoolVar(&noCheck, "no-check", false, "skip checking GitHub for newer releases")
	fs.BoolVar(&help, "help", false, "show help")
	fs.BoolVar(&help, "h", false, "show help")
	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			fmt.Fprintln(o.Out, "Usage: tern version [--no-check]")
			return 0
		}
		fmt.Fprintf(o.Err, "tern version: %v\n", err)
		return 2
	}
	if help {
		fmt.Fprintln(o.Out, "Usage: tern version [--no-check]")
		return 0
	}

	fmt.Fprintf(o.Out, "tern %s\n", o.Version)
	if noCheck {
		return 0
	}
	if _, ok := parseSemver(o.Version); !ok {
		return 0
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2500*time.Millisecond)
	defer cancel()
	tag, available, err := checkUpdateQuick(ctx, o.Version)
	if err != nil || tag == "" {
		return 0
	}
	if available {
		fmt.Fprintf(o.Out, "Update available: %s (run \"tern update\")\n", tag)
	} else {
		fmt.Fprintf(o.Out, "Up to date (%s)\n", tag)
	}
	return 0
}

func updateAssetName(version, goos, goarch string) string {
	ext := "tar.gz"
	if goos == "windows" {
		ext = "zip"
	}
	return fmt.Sprintf("tern_%s_%s_%s.%s", version, goos, goarch, ext)
}

// releaseInfo is the subset of a GitHub release tern needs.
type releaseInfo struct {
	Tag  string
	Body string
}

func latestTag(ctx context.Context, client *http.Client, apiBase, repo string) (string, error) {
	release, err := latestRelease(ctx, client, apiBase, repo)
	if err != nil {
		return "", err
	}
	return release.Tag, nil
}

// latestRelease fetches the latest published release, including its notes.
func latestRelease(ctx context.Context, client *http.Client, apiBase, repo string) (releaseInfo, error) {
	if err := validateUpdateRepo(repo); err != nil {
		return releaseInfo{}, err
	}
	url := fmt.Sprintf("%s/repos/%s/releases/latest", strings.TrimRight(apiBase, "/"), repo)
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return releaseInfo{}, err
	}
	req.Header.Set("Accept", "application/vnd.github+json")
	req.Header.Set("User-Agent", "tern-updater")
	resp, err := client.Do(req)
	if err != nil {
		return releaseInfo{}, fmt.Errorf("query latest release: %w", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		body, _ := io.ReadAll(io.LimitReader(resp.Body, 4<<10))
		return releaseInfo{}, fmt.Errorf("query latest release: %s: %s", resp.Status, strings.TrimSpace(string(body)))
	}
	var payload struct {
		TagName string `json:"tag_name"`
		Body    string `json:"body"`
	}
	if err := json.NewDecoder(resp.Body).Decode(&payload); err != nil {
		return releaseInfo{}, fmt.Errorf("decode latest release: %w", err)
	}
	payload.TagName = strings.TrimSpace(payload.TagName)
	if payload.TagName == "" {
		return releaseInfo{}, errors.New("latest release has no tag_name")
	}
	if err := validateReleaseTag(payload.TagName); err != nil {
		return releaseInfo{}, err
	}
	return releaseInfo{Tag: payload.TagName, Body: payload.Body}, nil
}

// latestExperimentalRelease fetches the newest published experimental
// pre-release from GitHub Releases.
func latestExperimentalRelease(ctx context.Context, client *http.Client, apiBase, repo string) (releaseInfo, error) {
	if err := validateUpdateRepo(repo); err != nil {
		return releaseInfo{}, err
	}
	url := fmt.Sprintf("%s/repos/%s/releases?per_page=30", strings.TrimRight(apiBase, "/"), repo)
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return releaseInfo{}, err
	}
	req.Header.Set("Accept", "application/vnd.github+json")
	req.Header.Set("User-Agent", "tern-updater")
	resp, err := client.Do(req)
	if err != nil {
		return releaseInfo{}, fmt.Errorf("query experimental releases: %w", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		body, _ := io.ReadAll(io.LimitReader(resp.Body, 4<<10))
		return releaseInfo{}, fmt.Errorf("query experimental releases: %s: %s", resp.Status, strings.TrimSpace(string(body)))
	}
	var releases []struct {
		TagName    string `json:"tag_name"`
		Body       string `json:"body"`
		Prerelease bool   `json:"prerelease"`
		Draft      bool   `json:"draft"`
	}
	if err := json.NewDecoder(resp.Body).Decode(&releases); err != nil {
		return releaseInfo{}, fmt.Errorf("decode experimental releases: %w", err)
	}
	var fallback *releaseInfo
	for _, r := range releases {
		tag := strings.TrimSpace(r.TagName)
		if r.Draft || tag == "" {
			continue
		}
		if (r.Prerelease || isExperimentalVersion(tag)) && isExperimentalVersion(tag) {
			if err := validateReleaseTag(tag); err != nil {
				return releaseInfo{}, err
			}
			return releaseInfo{Tag: tag, Body: r.Body}, nil
		}
		if r.Prerelease && fallback == nil {
			info := releaseInfo{Tag: tag, Body: r.Body}
			fallback = &info
		}
	}
	if fallback != nil {
		if err := validateReleaseTag(fallback.Tag); err != nil {
			return releaseInfo{}, err
		}
		return *fallback, nil
	}
	return releaseInfo{}, fmt.Errorf("no experimental release published yet for %s", repo)
}

func download(ctx context.Context, client *http.Client, url string) ([]byte, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return nil, err
	}
	req.Header.Set("User-Agent", "tern-updater")
	resp, err := client.Do(req)
	if err != nil {
		return nil, fmt.Errorf("download %s: %w", url, err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		body, _ := io.ReadAll(io.LimitReader(resp.Body, 4<<10))
		return nil, fmt.Errorf("download %s: %s: %s", url, resp.Status, strings.TrimSpace(string(body)))
	}
	data, err := io.ReadAll(io.LimitReader(resp.Body, 256<<20))
	if err != nil {
		return nil, fmt.Errorf("download %s: %w", url, err)
	}
	return data, nil
}

func verifyChecksum(asset string, data, checksums []byte) error {
	expected, ok := checksumFor(asset, checksums)
	if !ok {
		return fmt.Errorf("checksums.txt has no entry for %s", asset)
	}
	sum := sha256.Sum256(data)
	actual := hex.EncodeToString(sum[:])
	if !strings.EqualFold(expected, actual) {
		return fmt.Errorf("checksum verification failed for %s: expected %s, got %s", asset, expected, actual)
	}
	return nil
}

func checksumFor(asset string, checksums []byte) (string, bool) {
	for _, line := range strings.Split(string(checksums), "\n") {
		fields := strings.Fields(strings.TrimSpace(line))
		if len(fields) < 2 {
			continue
		}
		name := strings.TrimPrefix(fields[len(fields)-1], "*")
		if name == asset {
			return strings.ToLower(fields[0]), true
		}
	}
	return "", false
}

func extractBinary(asset string, data []byte, goos string) ([]byte, os.FileMode, error) {
	want := "tern"
	if goos == "windows" {
		want = "tern.exe"
	}
	if strings.HasSuffix(asset, ".zip") {
		return extractZipBinary(data, want)
	}
	return extractTarBinary(data, want)
}

func extractZipBinary(data []byte, want string) ([]byte, os.FileMode, error) {
	reader, err := zip.NewReader(bytes.NewReader(data), int64(len(data)))
	if err != nil {
		return nil, 0, fmt.Errorf("open zip: %w", err)
	}
	for _, file := range reader.File {
		if file.FileInfo().IsDir() {
			continue
		}
		if filepath.Base(file.Name) != want || unsafeArchivePath(file.Name) {
			continue
		}
		if int64(file.UncompressedSize64) > maxUpdateBinarySize {
			return nil, 0, fmt.Errorf("%s in zip is too large (%d bytes, max %d)", file.Name, file.UncompressedSize64, maxUpdateBinarySize)
		}
		f, err := file.Open()
		if err != nil {
			return nil, 0, fmt.Errorf("open %s in zip: %w", file.Name, err)
		}
		body, err := readCapped(f, maxUpdateBinarySize)
		_ = f.Close()
		if err != nil {
			return nil, 0, fmt.Errorf("read %s in zip: %w", file.Name, err)
		}
		return body, archiveMode(file.Mode()), nil
	}
	return nil, 0, fmt.Errorf("%s not found in archive", want)
}

func extractTarBinary(data []byte, want string) ([]byte, os.FileMode, error) {
	gz, err := gzip.NewReader(bytes.NewReader(data))
	if err != nil {
		return nil, 0, fmt.Errorf("open gzip archive: %w", err)
	}
	defer gz.Close()
	tr := tar.NewReader(gz)
	for {
		header, err := tr.Next()
		if errors.Is(err, io.EOF) {
			break
		}
		if err != nil {
			return nil, 0, fmt.Errorf("read tar archive: %w", err)
		}
		if header.Typeflag != tar.TypeReg && header.Typeflag != tar.TypeRegA {
			continue
		}
		if filepath.Base(header.Name) != want || unsafeArchivePath(header.Name) {
			continue
		}
		if header.Size > maxUpdateBinarySize {
			return nil, 0, fmt.Errorf("%s in tar is too large (%d bytes, max %d)", header.Name, header.Size, maxUpdateBinarySize)
		}
		body, err := readCapped(tr, maxUpdateBinarySize)
		if err != nil {
			return nil, 0, fmt.Errorf("read %s from tar: %w", header.Name, err)
		}
		return body, archiveMode(header.FileInfo().Mode()), nil
	}
	return nil, 0, fmt.Errorf("%s not found in archive", want)
}

// readCapped reads at most max bytes and rejects input that is larger.
func readCapped(r io.Reader, max int64) ([]byte, error) {
	body, err := io.ReadAll(io.LimitReader(r, max+1))
	if err != nil {
		return nil, err
	}
	if int64(len(body)) > max {
		return nil, fmt.Errorf("entry exceeds maximum size of %d bytes", max)
	}
	return body, nil
}

func unsafeArchivePath(name string) bool {
	clean := filepath.Clean(name)
	return filepath.IsAbs(clean) || clean == ".." || strings.HasPrefix(clean, ".."+string(filepath.Separator))
}

func archiveMode(mode os.FileMode) os.FileMode {
	mode = mode.Perm()
	if mode == 0 {
		return 0o755
	}
	return mode
}

// replaceExecutable atomically replaces target (or the running executable)
// with data. Symlinks are resolved first so updating a symlinked install keeps
// the symlink intact and replaces the real binary it points to.
func replaceExecutable(target string, data []byte, mode os.FileMode) error {
	if strings.TrimSpace(target) == "" {
		exe, err := executablePath()
		if err != nil {
			return fmt.Errorf("locate current executable: %w", err)
		}
		target = exe
	}
	if resolved, err := filepath.EvalSymlinks(target); err == nil {
		target = resolved
	}
	if mode == 0 {
		mode = 0o755
	}
	if info, err := os.Stat(target); err == nil {
		if info.Mode().Perm() != 0 {
			mode = info.Mode().Perm()
		}
	}

	dir := filepath.Dir(target)
	tmp, err := os.CreateTemp(dir, ".tern-update-*")
	if err != nil {
		return fmt.Errorf("create temporary executable next to %s: %w", target, err)
	}
	tmpPath := tmp.Name()
	cleanup := true
	defer func() {
		if cleanup {
			_ = os.Remove(tmpPath)
		}
	}()
	if err := tmp.Chmod(mode); err != nil {
		_ = tmp.Close()
		return err
	}
	if _, err := tmp.Write(data); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	if err := os.Rename(tmpPath, target); err != nil {
		// Windows may refuse to replace a running executable via rename.
		// Move the old binary aside and retry once.
		backup := target + ".old"
		if removeErr := os.Remove(backup); removeErr != nil && !errors.Is(removeErr, os.ErrNotExist) {
			return fmt.Errorf("replace executable: %w", err)
		}
		if moveErr := os.Rename(target, backup); moveErr != nil {
			return fmt.Errorf("replace executable: %w", err)
		}
		if retryErr := os.Rename(tmpPath, target); retryErr != nil {
			_ = os.Rename(backup, target)
			return fmt.Errorf("replace executable: %w", retryErr)
		}
		_ = os.Remove(backup)
	}
	cleanup = false
	return nil
}
