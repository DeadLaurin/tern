package permission

import (
	"strings"
)

// readOnlyCommands is the allowlist of binaries that only inspect state. Each
// command may still have mutating flags, which are rejected below.
var readOnlyCommands = map[string]bool{
	"basename": true,
	"cal":      true,
	"cat":      true,
	"cmp":      true,
	"comm":     true,
	"cut":      true,
	"date":     true,
	"df":       true,
	"diff":     true,
	"dirname":  true,
	"du":       true,
	"echo":     true,
	"egrep":    true,
	"fgrep":    true,
	"file":     true,
	"find":     true,
	"git":      true,
	"go":       true,
	"grep":     true,
	"head":     true,
	"hexdump":  true,
	"id":       true,
	"jq":       true,
	"ls":       true,
	"nl":       true,
	"od":       true,
	"pwd":      true,
	"printf":   true,
	"printenv": true,
	"ps":       true,
	"realpath": true,
	"readlink": true,
	"rg":       true,
	"sed":      true,
	"sort":     true,
	"stat":     true,
	"strings":  true,
	"tail":     true,
	"tr":       true,
	"tree":     true,
	"type":     true,
	"uname":    true,
	"uniq":     true,
	"wc":       true,
	"whereis":  true,
	"which":    true,
	"whoami":   true,
	"yq":       true,
}

// IsReadOnlyBashCommand reports whether cmd is a single, non-composing shell
// command from a conservative read-only allowlist. It is used by explore/plan
// agents and by the evaluator to auto-allow safe inspection commands.
//
// The command is parsed with a real shell parser. Pipelines, redirects, command
// and process substitutions, background jobs, compound commands and command
// chaining are all rejected, as are known mutating subcommands and flags (git
// -c, go test, find -delete, sed -i, sort -o, ...). Quoted or escaped flags are
// normalised before inspection. Anything not recognised is rejected.
func IsReadOnlyBashCommand(cmd string) bool {
	cmd = strings.TrimSpace(cmd)
	if cmd == "" {
		return false
	}
	// Built-in destructive rules always win.
	if _, denied := DefaultBashDenyReason(cmd); denied {
		return false
	}

	a, err := analyzeShell(cmd)
	if err != nil {
		// Unparseable commands cannot be proven read-only.
		return false
	}
	if !a.singleSimple || a.hasRedir || a.hasBackground || a.hasFunc || len(a.commands) != 1 {
		return false
	}
	c := a.commands[0]
	if !c.allLiteral() || len(c.args) == 0 {
		return false
	}
	return readOnlyArgv(c.argTexts())
}

func readOnlyArgv(argv []string) bool {
	if len(argv) == 0 {
		return false
	}
	name := argv[0]
	if name == "" || strings.HasPrefix(name, "-") {
		return false
	}
	// Reject path prefixes such as ./cat, /tmp/git, /usr/bin/cat and Windows
	// style paths. Only a bare command name may match the allowlist.
	if strings.ContainsAny(name, `/\`) {
		return false
	}
	args := argv[1:]

	// At most a bare "env" is read-only (it prints the environment). Every
	// form that runs another command must be inspected as that command.
	if name == "env" {
		return len(args) == 0
	}
	if !readOnlyCommands[name] {
		return false
	}

	// Flags that write files for otherwise read-only commands.
	for _, a := range args {
		if a == "--output" || strings.HasPrefix(a, "--output=") {
			return false
		}
	}

	switch name {
	case "find":
		return readOnlyFind(args)
	case "sed":
		return readOnlySed(args)
	case "git":
		return readOnlyGit(args)
	case "go":
		return readOnlyGo(args)
	case "rg":
		return readOnlyRipgrep(args)
	case "yq":
		return readOnlyYq(args)
	case "sort":
		return readOnlySort(args)
	case "tree":
		return readOnlyTree(args)
	case "file":
		return readOnlyFile(args)
	case "date":
		return readOnlyDate(args)
	}
	return true
}

func readOnlyFind(args []string) bool {
	for _, a := range args {
		switch a {
		case "-delete", "-exec", "-execdir", "-ok", "-okdir",
			"-fls", "-fprint", "-fprint0", "-fprintf":
			return false
		}
	}
	return true
}

func readOnlySort(args []string) bool {
	for _, a := range args {
		if strings.HasPrefix(a, "--compress-program") {
			return false
		}
		if strings.HasPrefix(a, "--") {
			continue
		}
		if strings.HasPrefix(a, "-") && a != "-" {
			// sort's -o/--output writes a file and may be combined with other
			// short flags (-ro out.txt).
			if strings.Contains(a[1:], "o") {
				return false
			}
		}
	}
	return true
}

func readOnlyRipgrep(args []string) bool {
	for _, a := range args {
		if a == "--pre" || strings.HasPrefix(a, "--pre=") ||
			a == "--pre-glob" || strings.HasPrefix(a, "--pre-glob=") {
			return false
		}
	}
	return true
}

func readOnlyYq(args []string) bool {
	for _, a := range args {
		if a == "--inplace" || strings.HasPrefix(a, "--inplace=") ||
			a == "--in-place" || strings.HasPrefix(a, "--in-place=") {
			return false
		}
		if strings.HasPrefix(a, "-") && !strings.HasPrefix(a, "--") && strings.Contains(a[1:], "i") {
			return false
		}
	}
	return true
}

func readOnlyTree(args []string) bool {
	for _, a := range args {
		if strings.HasPrefix(a, "--") {
			continue
		}
		if strings.HasPrefix(a, "-") && a != "-" && strings.Contains(a[1:], "o") {
			return false
		}
	}
	return true
}

func readOnlyFile(args []string) bool {
	for _, a := range args {
		if a == "--compile" || strings.HasPrefix(a, "--compile=") {
			return false
		}
		if strings.HasPrefix(a, "-") && !strings.HasPrefix(a, "--") && strings.Contains(a[1:], "C") {
			// file -C compiles magic files (writes magic.mgc).
			return false
		}
	}
	return true
}

func readOnlyDate(args []string) bool {
	for _, a := range args {
		if a == "--set" || strings.HasPrefix(a, "--set=") {
			return false
		}
		if strings.HasPrefix(a, "--") || !strings.HasPrefix(a, "-") || a == "-" {
			continue
		}
		cluster := a[1:]
		for j := 0; j < len(cluster); j++ {
			switch cluster[j] {
			case 's':
				return false
			case 'I':
				// -I takes an optional format attached to the same word; the
				// rest is not a cluster of flags.
				j = len(cluster)
			case 'r', 'd', 'f', 'v':
				// These take a value; anything after it is the value.
				j = len(cluster)
			}
		}
	}
	return true
}

func readOnlySed(args []string) bool {
	scriptSeen := false
	for i := 0; i < len(args); i++ {
		a := args[i]
		switch {
		case a == "--":
			if !scriptSeen && i+1 < len(args) {
				if sedScriptUnsafe(args[i+1]) {
					return false
				}
				scriptSeen = true
				i++
			}
		case a == "-e" || a == "--expression":
			if i+1 >= len(args) || sedScriptUnsafe(args[i+1]) {
				return false
			}
			scriptSeen = true
			i++
		case strings.HasPrefix(a, "--expression="):
			if sedScriptUnsafe(strings.TrimPrefix(a, "--expression=")) {
				return false
			}
			scriptSeen = true
		case a == "-f" || a == "--file" || strings.HasPrefix(a, "--file="):
			// A script file cannot be inspected from here; reject rather than
			// risk allowing w/W/e commands hidden inside it.
			return false
		case a == "-i" || strings.HasPrefix(a, "-i.") ||
			a == "--in-place" || strings.HasPrefix(a, "--in-place="):
			return false
		case strings.HasPrefix(a, "--in-place"):
			return false
		case strings.HasPrefix(a, "-") && a != "-":
			// Short flag cluster. Any "i" means in-place editing (-i, -ni,
			// -Ei, ...). -e/-f may also have their argument attached
			// (-e's/a/b/e', -fscript), so inspect that too.
			cluster := a[1:]
			for j := 0; j < len(cluster); j++ {
				switch cluster[j] {
				case 'i':
					return false
				case 'f':
					return false
				case 'e':
					rest := cluster[j+1:]
					if rest == "" {
						if i+1 >= len(args) || sedScriptUnsafe(args[i+1]) {
							return false
						}
						scriptSeen = true
						i++
					} else {
						if sedScriptUnsafe(rest) {
							return false
						}
						scriptSeen = true
					}
					j = len(cluster)
				}
			}
		default:
			if !scriptSeen {
				if sedScriptUnsafe(a) {
					return false
				}
				scriptSeen = true
			}
		}
	}
	return true
}

// sedScriptUnsafe reports whether a sed script contains commands that write
// files or execute shell commands: w, W, e, or an s/// with the e/w/W flag.
func sedScriptUnsafe(script string) bool {
	for _, chunk := range splitSedCommands(script) {
		if sedChunkUnsafe(chunk) {
			return true
		}
	}
	return false
}

func splitSedCommands(script string) []string {
	var out []string
	var b strings.Builder
	escaped := false
	for _, r := range script {
		if escaped {
			b.WriteRune(r)
			escaped = false
			continue
		}
		if r == '\\' {
			b.WriteRune(r)
			escaped = true
			continue
		}
		if r == ';' || r == '\n' {
			out = append(out, b.String())
			b.Reset()
			continue
		}
		b.WriteRune(r)
	}
	out = append(out, b.String())
	return out
}

func sedChunkUnsafe(chunk string) bool {
	s := strings.TrimSpace(chunk)
	for {
		s = strings.TrimSpace(s)
		if s == "" {
			return false
		}
		if s[0] == '!' {
			s = s[1:]
			continue
		}
		rest, ok := skipSedAddress(s)
		if !ok || rest == s {
			break
		}
		s = rest
		// A range address is "addr1,addr2".
		if strings.HasPrefix(strings.TrimSpace(s), ",") {
			second := strings.TrimSpace(strings.TrimSpace(s)[1:])
			if rest2, ok2 := skipSedAddress(second); ok2 && rest2 != second {
				s = rest2
				continue
			}
		}
	}
	s = strings.TrimSpace(s)
	if s == "" {
		return false
	}
	switch s[0] {
	case 'w', 'W', 'e':
		return true
	case 's':
		return sedSubstUnsafe(s)
	case '{':
		// A block groups further sed commands. Continue parsing its contents so
		// "{ e id }", "{ w file }" and "{ s/a/b/e }" cannot hide commands.
		inner := strings.TrimSpace(s[1:])
		inner = strings.TrimSpace(strings.TrimSuffix(inner, "}"))
		return sedChunkUnsafe(inner)
	}
	return false
}

func skipSedAddress(s string) (string, bool) {
	if s == "" {
		return s, false
	}
	switch {
	case s[0] == '$':
		return s[1:], true
	case s[0] >= '0' && s[0] <= '9':
		i := 0
		for i < len(s) && s[i] >= '0' && s[i] <= '9' {
			i++
		}
		if i < len(s) && (s[i] == '~' || s[i] == '+') {
			i++
			for i < len(s) && s[i] >= '0' && s[i] <= '9' {
				i++
			}
		}
		return s[i:], true
	case s[0] == '+' && len(s) > 1 && s[1] >= '0' && s[1] <= '9':
		i := 1
		for i < len(s) && s[i] >= '0' && s[i] <= '9' {
			i++
		}
		return s[i:], true
	case s[0] == '/':
		i := 1
		escaped := false
		for i < len(s) {
			c := s[i]
			if escaped {
				escaped = false
				i++
				continue
			}
			if c == '\\' {
				escaped = true
				i++
				continue
			}
			if c == '/' {
				i++
				if i < len(s) && (s[i] == 'I' || s[i] == 'M') {
					i++
				}
				return s[i:], true
			}
			i++
		}
		return s, false
	case s[0] == '\\' && len(s) >= 3:
		delim := s[1]
		i := 2
		escaped := false
		for i < len(s) {
			c := s[i]
			if escaped {
				escaped = false
				i++
				continue
			}
			if c == '\\' {
				escaped = true
				i++
				continue
			}
			if c == delim {
				i++
				if i < len(s) && (s[i] == 'I' || s[i] == 'M') {
					i++
				}
				return s[i:], true
			}
			i++
		}
		return s, false
	}
	return s, false
}

func sedSubstUnsafe(s string) bool {
	if len(s) < 2 {
		return true
	}
	delim := s[1]
	i := 2
	parts := 0
	escaped := false
	for i < len(s) && parts < 2 {
		c := s[i]
		if escaped {
			escaped = false
			i++
			continue
		}
		if c == '\\' {
			escaped = true
			i++
			continue
		}
		if c == delim {
			parts++
			i++
			continue
		}
		i++
	}
	if parts < 2 {
		// Malformed or uses syntax we cannot analyse confidently.
		return true
	}
	flags := strings.TrimSpace(s[i:])
	for _, r := range flags {
		switch r {
		case 'e', 'w', 'W':
			return true
		case ' ', '\t', ';', '\n':
			return false
		}
	}
	return false
}

// readOnlyGit allows only clearly non-mutating subcommands and flag sets.
func readOnlyGit(args []string) bool {
	i := 0
	for i < len(args) {
		a := args[i]
		switch {
		case a == "-C":
			if i+1 >= len(args) {
				return false
			}
			i += 2
			continue
		case a == "-c" || a == "--config-env" || a == "--exec-path" ||
			a == "--git-dir" || a == "--work-tree" || a == "--namespace" ||
			a == "--super-prefix":
			return false
		case strings.HasPrefix(a, "-c") && !strings.HasPrefix(a, "--"):
			return false
		case dangerousGitOption(a):
			return false
		case a == "--no-pager" || a == "-P" || a == "--paginate" || a == "--bare" ||
			a == "--no-optional-locks" || a == "--no-replace-objects" ||
			a == "--literal-pathspecs" || a == "--glob-pathspecs" ||
			a == "--noglob-pathspecs" || a == "--icase-pathspecs" ||
			a == "--no-advice":
			i++
			continue
		case strings.HasPrefix(a, "-"):
			// Unknown global flag: fail closed.
			return false
		}
		break
	}
	if i >= len(args) {
		return false
	}
	sub := args[i]
	rest := args[i+1:]

	for _, a := range rest {
		if dangerousGitOption(a) {
			return false
		}
	}

	switch sub {
	case "status", "diff", "log", "show", "rev-parse", "describe", "blame",
		"ls-files", "ls-tree", "ls-remote", "grep", "shortlog", "show-ref",
		"cat-file", "merge-base", "name-rev", "whatchanged", "version":
		return true
	case "reflog":
		// "git reflog" and "git reflog show" only display history, while
		// "reflog expire" and "reflog delete" mutate it.
		if len(rest) == 0 {
			return true
		}
		return rest[0] == "show"
	case "branch":
		for _, a := range rest {
			switch a {
			case "-a", "-r", "-v", "-vv", "--list", "--show-current", "--all",
				"--remotes", "--verbose", "--no-color", "-l":
				continue
			}
			if strings.HasPrefix(a, "-") {
				// Unknown branch flag: assume it may mutate (e.g. -d, -D, -m).
				return false
			}
			return false // positional args mean creation/renaming
		}
		return true
	case "tag":
		for _, a := range rest {
			switch a {
			case "-l", "--list", "-n", "--contains", "--no-contains", "--merged", "--points-at":
				continue
			}
			if strings.HasPrefix(a, "--") || strings.HasPrefix(a, "-") {
				return false
			}
			return false // a positional arg creates a tag
		}
		return true
	case "remote":
		for _, a := range rest {
			switch a {
			case "-v", "--verbose", "show", "get-url":
				continue
			}
			return false
		}
		return true
	case "config":
		// Only explicit reads are allowed: "git config user.name value"
		// writes, while "git config --get user.name" is safe.
		read := false
		for _, a := range rest {
			switch {
			case a == "--get", a == "--get-all", a == "--list", a == "-l",
				a == "--show-origin", a == "--show-scope", a == "--name-only":
				read = true
			case strings.HasPrefix(a, "--get"):
				read = true
			case strings.HasPrefix(a, "-"):
				return false
			default:
				if !read {
					return false
				}
			}
		}
		return read
	case "stash":
		if len(rest) == 0 {
			return false
		}
		return rest[0] == "list" || rest[0] == "show"
	}
	return false
}

func dangerousGitOption(a string) bool {
	names := []string{
		"--upload-pack", "--receive-pack", "--exec", "--output",
		"--open-files-in-pager", "--config-env", "--exec-path",
		"--git-dir", "--work-tree", "--namespace", "--super-prefix",
		"--filters", "--textconv", "--ext-diff",
	}
	for _, name := range names {
		if a == name || strings.HasPrefix(a, name+"=") {
			return true
		}
	}
	return false
}

// readOnlyGo allows only genuinely non-executing inspection subcommands.
func readOnlyGo(args []string) bool {
	for _, a := range args {
		switch {
		case a == "-toolexec" || strings.HasPrefix(a, "-toolexec="),
			a == "-vettool" || strings.HasPrefix(a, "-vettool="),
			a == "-o" || strings.HasPrefix(a, "-o="):
			return false
		}
	}
	i := 0
	for i < len(args) {
		a := args[i]
		switch {
		case a == "-C":
			if i+1 >= len(args) {
				return false
			}
			i += 2
			continue
		case strings.HasPrefix(a, "-C="):
			i++
			continue
		case strings.HasPrefix(a, "-"):
			// Unknown leading flag without an "=value" form may consume the
			// following word, so fail closed instead of desynchronising.
			if strings.Contains(a, "=") {
				i++
				continue
			}
			return false
		}
		break
	}
	if i >= len(args) {
		return false
	}
	sub := args[i]
	rest := args[i+1:]

	switch sub {
	case "version", "doc", "list":
		return true
	case "env":
		for _, a := range rest {
			if a == "-w" || a == "-u" ||
				strings.HasPrefix(a, "-w=") || strings.HasPrefix(a, "-u=") {
				return false
			}
		}
		return true
	}
	return false
}
