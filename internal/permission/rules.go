package permission

import (
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"strings"
	"sync"

	"github.com/tern-agent/tern/internal/safepath"
)

// DefaultDenyWritePaths are path globs that may never be written to, even in
// yolo mode, unless Policy.DisableDefaultDeny is set. Reading them is still
// permitted.
var DefaultDenyWritePaths = []string{
	"~/.ssh/*",
	"~/.ssh/**",
	"~/.gnupg/*",
	"~/.gnupg/**",
	"~/.aws/credentials",
	"~/.aws/config",
	"~/.netrc",
	"~/.docker/config.json",
	"~/.kube/config",
	"~/.config/gh/hosts.yml",
	"~/.config/tern/credentials.toml",
	"/etc/passwd",
	"/etc/shadow",
	"/etc/sudoers",
	"/etc/sudoers.d/**",
	"/etc/ssh/**",
}

// DefaultDenyBashPatterns are command globs that are always denied unless
// Policy.DisableDefaultDeny is set. Each pattern is matched against individual
// command segments (split on ;, &&, ||, | and newlines) with leading "sudo"
// removed and whitespace collapsed.
//
// "*" matches any sequence of characters, including spaces and slashes, so
// these patterns describe whole commands rather than paths.
var DefaultDenyBashPatterns = []string{
	"rm -rf /",
	"rm -fr /",
	"rm -rf ~*",
	"rm -fr ~*",
	"rm -rf $HOME*",
	"rm -rf ${HOME}*",
	"mkfs*",
	"mkfs.*",
	"wipefs*",
	"dd if=* of=/dev/*",
	"dd of=/dev/*",
	"chmod -R 777 /",
	"chmod -R 777 /*",
	"chmod 777 -R /*",
	"chown -R * /*",
	"shutdown*",
	"reboot*",
	"halt*",
	"poweroff*",
	"> /dev/sd*",
	"> /dev/disk*",
	"> /dev/nvme*",
}

// DefaultBashDenyReason checks a shell command against the built-in
// destructive-command rules. It returns a human-readable reason when the
// command must be denied.
func DefaultBashDenyReason(command string) (string, bool) {
	// Fork bombs contain their own separators (";", "|", "&"), so inspect the
	// whole command before segment analysis. Check both the raw text and the
	// prefix-stripped form so sudo/wrapper prefixes cannot hide the pattern.
	raw := collapseSpaces(command)
	stripped := collapseSpaces(stripCommandPrefixes(command))
	if isForkBomb(raw) || isForkBomb(stripped) {
		return fmt.Sprintf("fork bomb pattern detected in %q", raw), true
	}
	for _, seg := range commandTextsForDeny(command) {
		if reason, ok := segmentDenyReason(seg); ok {
			return reason, true
		}
	}
	return "", false
}

func segmentDenyReason(seg string) (string, bool) {
	norm := collapseSpaces(seg)
	if norm == "" {
		return "", false
	}
	base := stripCommandPrefixes(norm)
	if isForkBomb(base) {
		return fmt.Sprintf("fork bomb pattern detected in %q", norm), true
	}
	for _, pat := range DefaultDenyBashPatterns {
		if wildcardMatch(pat, base) {
			return fmt.Sprintf("destructive command %q matches built-in rule %q", norm, pat), true
		}
	}
	if target, ok := dangerousRMTarget(base); ok {
		return fmt.Sprintf("refusing recursive forced delete of protected path %q", target), true
	}
	return "", false
}

// protectedRoots are paths whose recursive forced deletion is always denied.
var protectedRoots = map[string]bool{
	"":              true, // "/" after trimming
	"/":             true,
	"*":             true,
	"~":             true,
	"$HOME":         true,
	"${HOME}":       true,
	"~/*":           true,
	"$HOME/*":       true,
	"${HOME}/*":     true,
	"/bin":          true,
	"/boot":         true,
	"/dev":          true,
	"/etc":          true,
	"/home":         true,
	"/lib":          true,
	"/lib64":        true,
	"/opt":          true,
	"/proc":         true,
	"/root":         true,
	"/sbin":         true,
	"/sys":          true,
	"/System":       true,
	"/Library":      true,
	"/Users":        true,
	"/usr":          true,
	"/var":          true,
	"/Applications": true,
}

// protectedPrefixes are top-level directories where any recursive forced
// delete is denied, including nested paths such as /etc/passwd.
var protectedPrefixes = []string{
	"/bin", "/boot", "/dev", "/etc", "/lib", "/lib64",
	"/proc", "/root", "/sbin", "/sys", "/usr", "/var",
	"/System", "/Library",
}

// dangerousRMTarget detects `rm -rf <protected>` style commands. The check is
// structural rather than a loose glob so that `rm -rf /tmp/build` stays legal
// while `rm -rf /`, `rm -rf /tmp/../etc` and `rm -rf /` via a symlink are
// denied.
func dangerousRMTarget(norm string) (string, bool) {
	fields := strings.Fields(norm)
	if len(fields) < 2 || filepath.Base(fields[0]) != "rm" {
		return "", false
	}
	recursive, force := false, false
	endOfFlags := false
	var targets []string
	for _, f := range fields[1:] {
		if !endOfFlags && f == "--" {
			endOfFlags = true
			continue
		}
		if endOfFlags {
			targets = append(targets, f)
			continue
		}
		switch {
		case strings.HasPrefix(f, "--recursive"):
			recursive = true
		case strings.HasPrefix(f, "--force"):
			force = true
		case strings.HasPrefix(f, "--"):
			// Other long options do not affect recursion/force.
		case strings.HasPrefix(f, "-") && f != "-":
			if strings.ContainsAny(f, "rR") {
				recursive = true
			}
			if strings.Contains(f, "f") {
				force = true
			}
		default:
			targets = append(targets, f)
		}
	}
	if !recursive || !force {
		return "", false
	}
	for _, t := range targets {
		if isProtectedTarget(t) {
			return t, true
		}
	}
	return "", false
}

func isProtectedTarget(raw string) bool {
	t := strings.Trim(strings.TrimSpace(raw), `"'`)
	if t == "" {
		return false
	}

	// Handle shell-level roots and globs before filesystem cleaning: ~, $HOME,
	// ${HOME}, /, /* and their variants.
	trimmed := strings.TrimRight(t, "/")
	if trimmed == "" {
		// "", "/", "//" and friends all mean the filesystem root.
		return true
	}
	if isProtectedRoot(trimmed) {
		return true
	}
	if root, ok := protectedGlobRoot(trimmed); ok && isProtectedRoot(root) {
		return true
	}

	// Clean and resolve absolute targets so /. , /tmp/../etc, macOS /private
	// aliases and symlinked ancestors cannot hide a protected directory.
	if !isPathAbs(t) {
		return false
	}
	for _, cand := range protectedPathCandidates(t) {
		cand = filepath.Clean(cand)
		if cand == "" {
			continue
		}
		if isProtectedRoot(cand) {
			return true
		}
		if root, ok := protectedGlobRoot(cand); ok && isProtectedRoot(root) {
			return true
		}
		if isProtectedPrefix(cand) {
			return true
		}
	}
	return false
}

func protectedPathCandidates(t string) []string {
	var out []string
	add := func(p string) {
		if p == "" {
			return
		}
		p = filepath.Clean(p)
		for _, existing := range out {
			if existing == p {
				return
			}
		}
		out = append(out, p)
	}
	cleaned := filepath.Clean(t)
	add(cleaned)
	add(stripPrivateAlias(cleaned))
	if resolved, err := safepath.ResolveWithAncestors(cleaned); err == nil {
		// Use the alias form so macOS firmlinks (/home ->
		// /System/Volumes/Data/home) do not make ordinary user paths look like
		// /System, while /private/etc and genuine /System targets stay caught.
		add(stripPrivateAlias(resolved))
	}
	// Also resolve the original, uncleaned path component by component so
	// "link/.." is interpreted as the OS does (the symlink target's parent)
	// instead of being collapsed lexically before the symlink is followed.
	if resolved, err := resolvePathSymlinkAware(t); err == nil {
		add(stripPrivateAlias(resolved))
	}
	return out
}

func stripPrivateAlias(p string) string {
	if runtime.GOOS != "darwin" {
		return p
	}
	lower := strings.ToLower(p)
	for _, prefix := range []string{"/private", "/system/volumes/data"} {
		if lower == prefix {
			return "/"
		}
		if strings.HasPrefix(lower, prefix+"/") {
			return p[len(prefix):]
		}
	}
	return p
}

func protectedGlobRoot(p string) (string, bool) {
	p = filepath.Clean(p)
	for _, suffix := range []string{"/**", "/*"} {
		if strings.HasSuffix(p, suffix) {
			return strings.TrimSuffix(p, suffix), true
		}
	}
	return "", false
}

func isProtectedRoot(p string) bool {
	norm := safepath.NormalizeForComparison(p)
	for root := range protectedRoots {
		if safepath.NormalizeForComparison(root) == norm {
			return true
		}
	}
	return false
}

func isProtectedPrefix(p string) bool {
	norm := safepath.NormalizeForComparison(p)
	sep := string(filepath.Separator)
	for _, prefix := range protectedPrefixes {
		np := safepath.NormalizeForComparison(prefix)
		if norm == np || strings.HasPrefix(norm, np+sep) {
			return true
		}
	}
	return false
}

// isForkBomb recognises the classic shell fork bomb and its close variants,
// e.g. ":(){ :|:& };:".
func isForkBomb(norm string) bool {
	compact := strings.ReplaceAll(norm, " ", "")
	if !strings.Contains(compact, "(){") {
		return false
	}
	if !strings.Contains(compact, "|") || !strings.Contains(compact, "&") {
		return false
	}
	return strings.Contains(compact, ";:") || strings.Contains(compact, "};") || strings.Contains(compact, "&}")
}

// shellSegments splits a shell command into independently executed segments.
func shellSegments(command string) []string {
	replacer := strings.NewReplacer(
		"&&", "\x00",
		"||", "\x00",
		";", "\x00",
		"|", "\x00",
		"\n", "\x00",
		"\r", "\x00",
	)
	parts := strings.Split(replacer.Replace(command), "\x00")
	segs := make([]string, 0, len(parts))
	for _, p := range parts {
		p = strings.TrimSpace(strings.TrimLeft(strings.TrimSpace(p), "({"))
		p = strings.TrimRight(p, ")")
		if p != "" {
			segs = append(segs, p)
		}
	}
	return segs
}

// stripCommandPrefixes removes wrappers that do not change the effective
// command for deny matching: leading sudo/doas/env/command/nohup/time/... and
// VAR=value assignments. Wrapper options with arguments (sudo -u root,
// env -u VAR, ...) are handled without desynchronising command extraction.
func stripCommandPrefixes(norm string) string {
	fields := strings.Fields(norm)
	inner, changed := stripPrefixArgs(fields)
	if !changed {
		return norm
	}
	return strings.Join(inner, " ")
}

func collapseSpaces(s string) string { return strings.Join(strings.Fields(s), " ") }

// --- glob matching -------------------------------------------------------

// matchAnyGlob matches s against shell-style patterns where "*" and "?" may
// match any character. It returns the matching pattern.
func matchAnyGlob(patterns []string, s string) (string, bool) {
	for _, pat := range patterns {
		if wildcardMatch(pat, s) {
			return pat, true
		}
	}
	return "", false
}

// wildcardMatch matches s against pattern where "*" matches any sequence and
// "?" matches exactly one character. Matching is case-sensitive.
func wildcardMatch(pattern, s string) bool {
	if pattern == "" {
		return s == ""
	}
	if !strings.ContainsAny(pattern, "*?") {
		return pattern == s
	}
	return regexpFor("bash", pattern, false).MatchString(s)
}

// matchAnyBash matches every executable segment of a command against deny
// patterns. Nested commands in substitutions and wrapper payloads (sh -c,
// eval, xargs, find -exec) are inspected too. A match on any segment denies
// the whole command.
func matchAnyBash(patterns []string, command string) (string, bool) {
	if len(patterns) == 0 {
		return "", false
	}
	for _, text := range commandTextsForDeny(command) {
		candidates := []string{text}
		if stripped := stripCommandPrefixes(text); stripped != text {
			candidates = append(candidates, stripped)
		}
		for _, cand := range candidates {
			if cand == "" {
				continue
			}
			for _, pat := range patterns {
				if wildcardMatch(pat, cand) {
					return pat, true
				}
			}
		}
	}
	return "", false
}

// matchAllowBash matches a command against allow patterns only when EVERY
// executable segment matches. Prefixes such as sudo/doas/env are never stripped
// here, so an allow rule for "git status" cannot be used to run "sudo git
// status" or "git status && rm -rf /". Redirections, background jobs and
// dynamic words fail closed.
func matchAllowBash(patterns []string, command string) (string, bool) {
	if len(patterns) == 0 {
		return "", false
	}
	texts, ok := allowCommandTexts(command)
	if !ok || len(texts) == 0 {
		return "", false
	}
	matched := ""
	for _, text := range texts {
		pat, ok := matchAnyGlob(patterns, text)
		if !ok {
			return "", false
		}
		if matched == "" {
			matched = pat
		}
	}
	return matched, true
}

// matchAnyPath matches a path against path globs, resolving "~" and relative
// paths against workDir. It returns the matching pattern.
func matchAnyPath(patterns []string, path, workDir string) (string, bool) {
	if len(patterns) == 0 {
		return "", false
	}
	candidates := pathCandidates(path, workDir)
	for _, pat := range patterns {
		expanded := expandHome(pat)
		for _, cand := range candidates {
			if pathGlobMatch(expanded, cand) {
				return pat, true
			}
		}
	}
	return "", false
}

func isPathAbs(p string) bool {
	return filepath.IsAbs(p) || strings.HasPrefix(p, "/")
}

// pathCandidates returns the cleaned slash-normalized forms of path that path
// globs are matched against: as given (with ~ expanded), absolute, resolved
// (symlink-aware) and workspace-relative. Existing ancestors are resolved so
// symlinked parents cannot bypass deny/allow path rules, and macOS /private
// aliases are added so /etc and /private/etc match consistently.
func pathCandidates(path, workDir string) []string {
	input := expandHome(strings.TrimSpace(path))
	if input == "" {
		return nil
	}
	wdInput := strings.TrimSpace(workDir)
	sep := string(filepath.Separator)
	var out []string
	add := func(v string) {
		if v == "" {
			return
		}
		v = filepath.ToSlash(filepath.Clean(v))
		for _, existing := range out {
			if existing == v {
				return
			}
		}
		out = append(out, v)
	}
	add(input)

	absRaw := input
	if !isPathAbs(absRaw) {
		if wdInput == "" {
			return out
		}
		absRaw = strings.TrimRight(wdInput, sep) + sep + absRaw
	}
	add(absRaw)
	add(stripPrivateAlias(filepath.Clean(absRaw)))

	resolved, err := resolvePathSymlinkAware(absRaw)
	if err != nil {
		resolved = filepath.Clean(absRaw)
	}
	add(resolved)
	add(stripPrivateAlias(resolved))
	// The shared deepest-ancestor resolver is idempotent on the already
	// resolved path and keeps this package's behaviour aligned with safepath.
	if ancestorResolved, err := safepath.ResolveWithAncestors(resolved); err == nil {
		add(ancestorResolved)
		add(stripPrivateAlias(ancestorResolved))
	}

	if wdInput != "" {
		if wdResolved, err := resolvePathSymlinkAware(wdInput); err == nil {
			if rel, err := filepath.Rel(wdResolved, resolved); err == nil {
				add(rel)
			}
			if rel, err := filepath.Rel(stripPrivateAlias(wdResolved), stripPrivateAlias(resolved)); err == nil {
				add(rel)
			}
		}
		if rel, err := filepath.Rel(filepath.Clean(wdInput), filepath.Clean(absRaw)); err == nil {
			add(rel)
		}
	}
	return out
}

// resolvePathSymlinkAware resolves symlinks component by component, preserving
// the meaning of ".." as the operating system sees it (a ".." after a symlink
// goes to the symlink target's parent, not to the lexical parent). Non-existent
// trailing components and dangling symlinks are followed/re-attached so both
// new files and cross-platform symlink targets (such as `/etc/passwd` on
// Windows) are evaluated safely.
func resolvePathSymlinkAware(p string) (string, error) {
	return resolvePathSymlinkAwareDepth(p, 0)
}

func resolvePathSymlinkAwareDepth(p string, depth int) (string, error) {
	if p == "" {
		return "", os.ErrInvalid
	}
	const maxSymlinkDepth = 40
	if depth > maxSymlinkDepth {
		return filepath.Clean(p), nil
	}
	p = filepath.FromSlash(p)
	sep := string(filepath.Separator)
	isRooted := strings.HasPrefix(p, sep)
	if !filepath.IsAbs(p) && !isRooted {
		cwd, err := os.Getwd()
		if err != nil {
			return "", err
		}
		p = cwd + sep + p
	}
	vol := filepath.VolumeName(p)
	rest := p[len(vol):]
	cur := vol + sep
	for _, part := range strings.Split(rest, sep) {
		switch part {
		case "", ".":
			continue
		case "..":
			cur = filepath.Dir(cur)
			continue
		}
		next := filepath.Join(cur, part)
		if resolved, err := filepath.EvalSymlinks(next); err == nil {
			cur = resolved
			continue
		}
		// Dangling symlink fallback (e.g., symlink to non-existent target or
		// Unix-style target like /etc/passwd on Windows): read the link target
		// and continue resolving from there.
		if target, err := os.Readlink(next); err == nil && target != "" {
			target = filepath.FromSlash(target)
			if filepath.IsAbs(target) || strings.HasPrefix(target, sep) {
				if resolved, err := resolvePathSymlinkAwareDepth(target, depth+1); err == nil {
					cur = resolved
				} else {
					cur = filepath.Clean(target)
				}
			} else {
				joined := cur + sep + target
				if resolved, err := resolvePathSymlinkAwareDepth(joined, depth+1); err == nil {
					cur = resolved
				} else {
					cur = filepath.Clean(joined)
				}
			}
			continue
		}
		cur = next
	}
	return filepath.Clean(cur), nil
}

// pathGlobMatch matches a path against a glob where "*" does not cross path
// separators and "**" does. On darwin/windows matching is case-insensitive to
// match filesystem semantics.
func pathGlobMatch(pattern, path string) bool {
	pattern = normalizePathGlob(pattern)
	path = normalizePathGlob(path)
	if pattern == path {
		return true
	}
	if !strings.ContainsAny(pattern, "*?") {
		return false
	}
	return regexpFor("path", pattern, true).MatchString(path)
}

func normalizePathGlob(p string) string {
	p = filepath.ToSlash(p)
	if runtime.GOOS == "darwin" || runtime.GOOS == "windows" {
		p = filepath.ToSlash(safepath.NormalizeForComparison(p))
	}
	return p
}

var (
	regexpCacheMu sync.RWMutex
	regexpCache   = map[string]*regexp.Regexp{}
)

func regexpFor(kind, pattern string, pathMode bool) *regexp.Regexp {
	key := kind + "\x00" + pattern
	regexpCacheMu.RLock()
	re, ok := regexpCache[key]
	regexpCacheMu.RUnlock()
	if ok {
		return re
	}
	var src string
	if pathMode {
		src = pathGlobSource(pattern)
	} else {
		src = wildcardSource(pattern)
	}
	re = regexp.MustCompile(src)
	regexpCacheMu.Lock()
	regexpCache[key] = re
	regexpCacheMu.Unlock()
	return re
}

func wildcardSource(pattern string) string {
	var b strings.Builder
	b.WriteString("^")
	for _, r := range pattern {
		switch r {
		case '*':
			b.WriteString(".*")
		case '?':
			b.WriteString(".")
		default:
			b.WriteString(regexp.QuoteMeta(string(r)))
		}
	}
	b.WriteString("$")
	return b.String()
}

func pathGlobSource(pattern string) string {
	rs := []rune(pattern)
	var b strings.Builder
	b.WriteString("^")
	for i := 0; i < len(rs); i++ {
		switch rs[i] {
		case '*':
			if i+1 < len(rs) && rs[i+1] == '*' {
				for i+1 < len(rs) && rs[i+1] == '*' {
					i++
				}
				if i+1 < len(rs) && rs[i+1] == '/' {
					// "**/" optionally matches zero directories.
					b.WriteString("(?:.*/)?")
					i++
				} else {
					b.WriteString(".*")
				}
			} else {
				b.WriteString("[^/]*")
			}
		case '?':
			b.WriteString("[^/]")
		default:
			b.WriteString(regexp.QuoteMeta(string(rs[i])))
		}
	}
	b.WriteString("$")
	return b.String()
}

// expandHome expands a leading "~" using the current user's home directory.
func expandHome(p string) string {
	if p != "~" && !strings.HasPrefix(p, "~/") {
		return p
	}
	home, err := os.UserHomeDir()
	if err != nil || home == "" {
		return p
	}
	if p == "~" {
		return home
	}
	return filepath.Join(home, p[2:])
}
