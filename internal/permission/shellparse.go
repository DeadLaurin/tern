package permission

import (
	"path/filepath"
	"strings"

	"mvdan.cc/sh/v3/syntax"
)

// This file contains the shared POSIX-shell aware command analysis used by the
// read-only allowlist and by bash allow/deny rules. Commands are parsed with a
// real shell parser instead of being split on whitespace, so quoting, escapes,
// command substitutions, process substitutions, pipelines and wrapper commands
// cannot hide additional commands from inspection.

type shellWord struct {
	text    string
	literal bool
}

// simpleCommand is one CallExpr in the shell AST, rendered with quotes removed
// wherever the word is fully literal.
type simpleCommand struct {
	args    []shellWord
	assigns []string
}

func (c *simpleCommand) text() string {
	parts := make([]string, 0, len(c.assigns)+len(c.args))
	parts = append(parts, c.assigns...)
	for _, a := range c.args {
		parts = append(parts, a.text)
	}
	return collapseSpaces(strings.Join(parts, " "))
}

func (c *simpleCommand) argTexts() []string {
	out := make([]string, 0, len(c.args))
	for _, a := range c.args {
		out = append(out, a.text)
	}
	return out
}

func (c *simpleCommand) allLiteral() bool {
	if len(c.assigns) > 0 {
		return false
	}
	for _, a := range c.args {
		if !a.literal {
			return false
		}
	}
	return true
}

type shellAnalysis struct {
	commands      []*simpleCommand
	redirects     []string
	hasRedir      bool
	hasBackground bool
	hasFunc       bool
	singleSimple  bool
}

// analyzeShell parses command as Bash and collects every simple command in the
// AST, including commands nested in substitutions and compound statements.
func analyzeShell(command string) (*shellAnalysis, error) {
	f, err := syntax.NewParser().Parse(strings.NewReader(command), "")
	if err != nil {
		return nil, err
	}
	a := &shellAnalysis{}
	if len(f.Stmts) == 1 {
		a.singleSimple = isSingleSimpleStmt(f.Stmts[0])
	}
	syntax.Walk(f, func(n syntax.Node) bool {
		switch x := n.(type) {
		case *syntax.Stmt:
			if x.Background {
				a.hasBackground = true
			}
			if len(x.Redirs) > 0 {
				a.hasRedir = true
			}
		case *syntax.Redirect:
			a.hasRedir = true
			a.redirects = append(a.redirects, redirectTexts(x)...)
		case *syntax.FuncDecl:
			a.hasFunc = true
		case *syntax.CallExpr:
			c := &simpleCommand{}
			for _, as := range x.Assigns {
				c.assigns = append(c.assigns, assignText(as))
			}
			for _, w := range x.Args {
				text, literal := wordText(w)
				c.args = append(c.args, shellWord{text: text, literal: literal})
			}
			a.commands = append(a.commands, c)
		}
		return true
	})
	return a, nil
}

func isSingleSimpleStmt(stmt *syntax.Stmt) bool {
	if stmt == nil || stmt.Background || stmt.Coprocess || stmt.Disown || stmt.Negated || len(stmt.Redirs) > 0 {
		return false
	}
	_, ok := stmt.Cmd.(*syntax.CallExpr)
	return ok
}

func redirectTexts(r *syntax.Redirect) []string {
	word, _ := wordText(r.Word)
	op := r.Op.String()
	out := []string{collapseSpaces(op + " " + word)}
	switch r.Op {
	case syntax.RdrOut, syntax.AppOut, syntax.RdrClob, syntax.AppClob,
		syntax.RdrAll, syntax.RdrAllClob, syntax.AppAll, syntax.AppAllClob,
		syntax.RdrInOut:
		// Built-in deny rules use a plain "> /dev/..." form for any output
		// redirection, including append and clobber.
		out = append(out, collapseSpaces("> "+word))
	}
	return out
}

func assignText(a *syntax.Assign) string {
	name := ""
	if a.Name != nil {
		name = a.Name.Value
	}
	value := ""
	if a.Value != nil {
		value, _ = wordText(a.Value)
	}
	return name + "=" + value
}

// wordText renders a word, removing shell quoting when the word is fully
// literal. The boolean reports whether every part was literal (no parameter
// expansions, command/process substitutions, arithmetic or extglobs).
func wordText(w *syntax.Word) (string, bool) {
	if w == nil {
		return "", true
	}
	var b strings.Builder
	literal := true
	for _, part := range w.Parts {
		text, lit := wordPartText(part)
		b.WriteString(text)
		literal = literal && lit
	}
	return b.String(), literal
}

func wordPartText(part syntax.WordPart) (string, bool) {
	switch p := part.(type) {
	case *syntax.Lit:
		return p.Value, true
	case *syntax.SglQuoted:
		return p.Value, true
	case *syntax.DblQuoted:
		var b strings.Builder
		literal := true
		for _, inner := range p.Parts {
			text, lit := wordPartText(inner)
			b.WriteString(text)
			literal = literal && lit
		}
		return b.String(), literal
	case *syntax.ParamExp:
		return paramText(p), false
	case *syntax.CmdSubst:
		if p.Backquotes {
			return "`...`", false
		}
		return "$(...)", false
	case *syntax.ArithmExp:
		return "$((...))", false
	case *syntax.ProcSubst:
		if p.Op == syntax.CmdOut {
			return ">(...)", false
		}
		return "<(...)", false
	case *syntax.ExtGlob:
		if p.Pattern != nil {
			return "@(" + p.Pattern.Value + ")", false
		}
		return "@(...)", false
	case *syntax.BraceExp:
		var b strings.Builder
		for i, e := range p.Elems {
			if i > 0 {
				b.WriteByte(',')
			}
			text, _ := wordText(e)
			b.WriteString(text)
		}
		return b.String(), false
	default:
		return "", false
	}
}

func paramText(p *syntax.ParamExp) string {
	name := ""
	if p.Param != nil {
		name = p.Param.Value
	}
	if p.Short {
		return "$" + name
	}
	return "${" + name + "}"
}

// commandTextsForDeny renders every executable command found in command,
// including commands nested in substitutions and in wrapper commands such as
// sh -c, eval, xargs and find -exec. Parse failures fall back to the legacy
// separator split so that malformed but destructive commands are still denied.
func commandTextsForDeny(command string) []string {
	var out []string
	seenText := map[string]bool{}
	seenCmd := map[string]bool{}
	add := func(s string) {
		s = collapseSpaces(s)
		if s == "" || seenText[s] {
			return
		}
		seenText[s] = true
		out = append(out, s)
	}
	var scan func(string, int)
	scan = func(cmd string, depth int) {
		if depth > 8 {
			return
		}
		key := collapseSpaces(cmd)
		if key == "" || seenCmd[key] {
			return
		}
		seenCmd[key] = true
		a, err := analyzeShell(cmd)
		if err != nil {
			for _, seg := range shellSegments(cmd) {
				add(seg)
			}
			return
		}
		for _, c := range a.commands {
			text := c.text()
			add(text)
			if stripped := stripCommandPrefixes(text); stripped != text {
				add(stripped)
			}
			for _, payload := range wrapperPayloads(c) {
				scan(payload, depth+1)
			}
		}
		for _, r := range a.redirects {
			add(r)
		}
	}
	scan(command, 0)
	return out
}

// allowCommandTexts parses command and returns every simple command that would
// execute, including wrapper payloads. It fails closed when any part is not
// fully literal, when there is a redirect/background job, or when a wrapper
// payload cannot be parsed.
func allowCommandTexts(command string) ([]string, bool) {
	return allowCommandTextsDepth(command, 0)
}

func allowCommandTextsDepth(command string, depth int) ([]string, bool) {
	if depth > 8 {
		return nil, false
	}
	a, err := analyzeShell(command)
	if err != nil {
		return nil, false
	}
	if a.hasRedir || a.hasBackground {
		return nil, false
	}
	if len(a.commands) == 0 {
		return nil, false
	}
	var out []string
	for _, c := range a.commands {
		if !c.allLiteral() || len(c.args) == 0 {
			return nil, false
		}
		out = append(out, c.text())
	}
	for _, c := range a.commands {
		for _, payload := range wrapperPayloads(c) {
			sub, ok := allowCommandTextsDepth(payload, depth+1)
			if !ok {
				return nil, false
			}
			out = append(out, sub...)
		}
	}
	return out, true
}

// wrapperPayloads returns shell code embedded in a command that the shell
// parser cannot see directly, such as sh -c '...', eval '...', xargs rm, or
// find -exec rm {} \;.
func wrapperPayloads(c *simpleCommand) []string {
	if c == nil || len(c.args) == 0 {
		return nil
	}
	argv := c.argTexts()
	for _, a := range c.args {
		if !a.literal {
			// A dynamic wrapper payload cannot be inspected. Callers that need
			// to fail closed (allow/read-only checks) reject non-literal words.
			return nil
		}
	}
	return wrapperPayloadsArgs(argv, 0)
}

func wrapperPayloadsArgs(args []string, depth int) []string {
	if depth > 8 || len(args) == 0 {
		return nil
	}
	base := filepath.Base(args[0])
	switch base {
	case "sh", "bash", "dash", "zsh", "ksh", "ash", "mksh", "posh", "csh", "tcsh", "fish":
		return shellPayloads(args[1:])
	case "busybox":
		if len(args) > 1 {
			if isShellName(filepath.Base(args[1])) {
				return append(shellPayloads(args[2:]), strings.Join(args[1:], " "))
			}
			return []string{strings.Join(args[1:], " ")}
		}
	case "eval":
		if len(args) > 1 {
			return []string{strings.Join(args[1:], " ")}
		}
	case "xargs":
		if payload := xargsPayload(args[1:]); payload != "" {
			return []string{payload}
		}
	case "find":
		return findExecPayloads(args[1:])
	case "env":
		var out []string
		out = append(out, envSplitPayloads(args[1:])...)
		if inner, ok := stripPrefixArgs(args); ok && len(inner) > 0 && inner[0] != args[0] {
			out = append(out, wrapperPayloadsArgs(inner, depth+1)...)
		}
		return out
	case "sudo", "doas", "nohup", "exec", "command", "builtin", "time", "nice", "ionice", "stdbuf", "timeout":
		if inner, ok := stripPrefixArgs(args); ok {
			return wrapperPayloadsArgs(inner, depth+1)
		}
	}
	return nil
}

func isShellName(name string) bool {
	switch name {
	case "sh", "bash", "dash", "zsh", "ksh", "ash", "mksh", "posh":
		return true
	}
	return false
}

func shellPayloads(args []string) []string {
	for i := 0; i < len(args); i++ {
		a := args[i]
		if a == "--" {
			return nil
		}
		if a == "--command" || a == "--command=" {
			if i+1 < len(args) {
				return []string{args[i+1]}
			}
			return nil
		}
		if strings.HasPrefix(a, "--command=") {
			return []string{strings.TrimPrefix(a, "--command=")}
		}
		if strings.HasPrefix(a, "--") {
			// Other long options (--norc, --noprofile, ...) take no inline
			// short option cluster, so do not scan their letters for "c".
			continue
		}
		if len(a) < 2 || (a[0] != '-' && a[0] != '+') {
			continue
		}
		cluster := a[1:]
		for j := 0; j < len(cluster); j++ {
			switch cluster[j] {
			case 'c':
				if j+1 < len(cluster) {
					return []string{cluster[j+1:]}
				}
				if i+1 < len(args) {
					return []string{args[i+1]}
				}
				return nil
			case 'o', 'O':
				// -o/-O consume the next word.
				if j+1 < len(cluster) {
					j = len(cluster)
				} else {
					i++
				}
			}
		}
	}
	return nil
}

func xargsPayload(args []string) string {
	i := 0
	for i < len(args) {
		a := args[i]
		if a == "--" {
			i++
			break
		}
		if a == "-" || !strings.HasPrefix(a, "-") {
			break
		}
		if strings.HasPrefix(a, "--") {
			name := strings.TrimPrefix(a, "--")
			if eq := strings.IndexByte(name, '='); eq >= 0 {
				i++
				continue
			}
			if xargsLongTakesArg[name] {
				i += 2
			} else {
				i++
			}
			continue
		}
		cluster := a[1:]
		takesNext := false
		for j := 0; j < len(cluster); j++ {
			if strings.ContainsRune("EILnPsda", rune(cluster[j])) {
				if j+1 == len(cluster) {
					takesNext = true
				}
				break
			}
		}
		if takesNext {
			i += 2
		} else {
			i++
		}
	}
	if i >= len(args) {
		return ""
	}
	return strings.Join(args[i:], " ")
}

var xargsLongTakesArg = map[string]bool{
	"arg-file":         true,
	"delimiter":        true,
	"max-args":         true,
	"max-chars":        true,
	"max-lines":        true,
	"max-procs":        true,
	"process-slot-var": true,
}

func findExecPayloads(args []string) []string {
	var out []string
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "-exec", "-execdir", "-ok", "-okdir":
			j := i + 1
			var parts []string
			for j < len(args) && args[j] != ";" && args[j] != "+" {
				parts = append(parts, args[j])
				j++
			}
			if len(parts) > 0 {
				out = append(out, strings.Join(parts, " "))
			}
			i = j
		}
	}
	return out
}

func envSplitPayloads(args []string) []string {
	var out []string
	for i := 0; i < len(args); i++ {
		a := args[i]
		switch {
		case a == "--":
			return out
		case a == "-S" || a == "--split-string":
			if i+1 < len(args) {
				out = append(out, args[i+1])
				i++
			}
		case strings.HasPrefix(a, "--split-string="):
			out = append(out, strings.TrimPrefix(a, "--split-string="))
		case strings.HasPrefix(a, "-S") && len(a) > 2 && !strings.HasPrefix(a, "--"):
			out = append(out, a[2:])
		case a == "-u" || a == "--unset" || a == "-C" || a == "--chdir":
			i++
		case strings.HasPrefix(a, "--"):
			// Other long options either take no argument or only accept one
			// with "=value"; neither changes the command that follows.
		case strings.HasPrefix(a, "-"):
			cluster := a[1:]
			for j := 0; j < len(cluster); j++ {
				if cluster[j] == 'u' || cluster[j] == 'C' || cluster[j] == 'S' {
					if j+1 == len(cluster) {
						i++
					}
					break
				}
			}
		default:
			return out
		}
	}
	return out
}

func isAssignment(s string) bool {
	eq := strings.IndexByte(s, '=')
	if eq <= 0 {
		return false
	}
	name := s[:eq]
	if name == "" || strings.ContainsAny(name, `/\`) {
		return false
	}
	for i, r := range name {
		if r == '_' || (r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') {
			continue
		}
		if i > 0 && r >= '0' && r <= '9' {
			continue
		}
		return false
	}
	return true
}

// stripPrefixArgs removes wrappers that do not change which command actually
// runs, for deny matching only. It understands wrapper options with arguments
// (sudo -u root rm, env -u VAR rm, timeout 5 rm, ...), so it cannot be
// desynchronised by an option value that looks like the command.
func stripPrefixArgs(args []string) ([]string, bool) {
	i := 0
	changed := false
	for i < len(args) {
		a := args[i]
		base := filepath.Base(a)
		switch base {
		case "sudo":
			i++
			changed = true
			i = skipSudoOptions(args, i)
		case "doas":
			i++
			changed = true
			i = skipDoasOptions(args, i)
		case "env":
			i++
			changed = true
			i = skipEnvOptions(args, i)
		case "nohup":
			i++
			changed = true
			i = skipSimpleOptions(args, i)
		case "exec":
			i++
			changed = true
			// exec -a NAME takes an argument; -c and -l do not.
			i = skipOptionArgs(args, i, "a", map[string]bool{"argv0": true})
		case "command":
			i++
			changed = true
			i = skipSimpleOptions(args, i)
		case "builtin":
			i++
			changed = true
			i = skipSimpleOptions(args, i)
		case "time":
			i++
			changed = true
			i = skipOptionArgs(args, i, "of", map[string]bool{"output": true, "format": true})
		case "nice":
			i++
			changed = true
			i = skipOptionArgs(args, i, "n", map[string]bool{"adjustment": true})
		case "ionice":
			i++
			changed = true
			i = skipOptionArgs(args, i, "cnp", map[string]bool{"class": true, "classdata": true, "pid": true})
		case "stdbuf":
			i++
			changed = true
			i = skipOptionArgs(args, i, "ioe", map[string]bool{"input": true, "output": true, "error": true})
		case "timeout":
			i++
			changed = true
			i = skipOptionArgs(args, i, "sk", map[string]bool{"signal": true, "kill-after": true})
			if i < len(args) && !strings.HasPrefix(args[i], "-") {
				i++ // duration
			}
		default:
			if isAssignment(a) {
				i++
				changed = true
				continue
			}
			return args[i:], changed
		}
	}
	return args[i:], changed
}

func skipSudoOptions(args []string, i int) int {
	for i < len(args) {
		a := args[i]
		if a == "--" {
			return i + 1
		}
		if !strings.HasPrefix(a, "-") || a == "-" {
			return i
		}
		if strings.HasPrefix(a, "--") {
			name := strings.TrimPrefix(a, "--")
			if eq := strings.IndexByte(name, '='); eq >= 0 {
				i++
				continue
			}
			if sudoLongTakesArg[name] {
				i += 2
			} else {
				i++
			}
			continue
		}
		cluster := a[1:]
		takesNext := false
		for j := 0; j < len(cluster); j++ {
			if strings.ContainsRune("ugpCDRThrtU", rune(cluster[j])) {
				if j+1 == len(cluster) {
					takesNext = true
				}
				break
			}
		}
		if takesNext {
			i += 2
		} else {
			i++
		}
	}
	return i
}

var sudoLongTakesArg = map[string]bool{
	"user":            true,
	"group":           true,
	"prompt":          true,
	"close-from":      true,
	"chdir":           true,
	"role":            true,
	"type":            true,
	"host":            true,
	"other-user":      true,
	"command-timeout": true,
}

func skipDoasOptions(args []string, i int) int {
	for i < len(args) {
		a := args[i]
		if a == "--" {
			return i + 1
		}
		if !strings.HasPrefix(a, "-") || a == "-" {
			return i
		}
		if strings.HasPrefix(a, "--") {
			if strings.HasPrefix(a, "--user=") {
				i++
			} else if a == "--user" {
				i += 2
			} else {
				i++
			}
			continue
		}
		if strings.HasPrefix(a, "-u") {
			if len(a) > 2 {
				i++
			} else {
				i += 2
			}
			continue
		}
		i++
	}
	return i
}

func skipEnvOptions(args []string, i int) int {
	for i < len(args) {
		a := args[i]
		if a == "--" {
			return i + 1
		}
		if !strings.HasPrefix(a, "-") || a == "-" {
			return i
		}
		if strings.HasPrefix(a, "--") {
			if strings.HasPrefix(a, "--unset=") || strings.HasPrefix(a, "--chdir=") ||
				strings.HasPrefix(a, "--split-string=") {
				i++
				continue
			}
			if a == "--unset" || a == "--chdir" || a == "--split-string" {
				i += 2
				continue
			}
			i++
			continue
		}
		cluster := a[1:]
		takesNext := false
		for j := 0; j < len(cluster); j++ {
			if cluster[j] == 'u' || cluster[j] == 'C' || cluster[j] == 'S' {
				if j+1 == len(cluster) {
					takesNext = true
				}
				break
			}
		}
		if takesNext {
			i += 2
		} else {
			i++
		}
	}
	return i
}

func skipSimpleOptions(args []string, i int) int {
	for i < len(args) {
		a := args[i]
		if a == "--" {
			return i + 1
		}
		if !strings.HasPrefix(a, "-") || a == "-" {
			return i
		}
		i++
	}
	return i
}

func skipOptionArgs(args []string, i int, shortTakesArg string, longTakesArg map[string]bool) int {
	for i < len(args) {
		a := args[i]
		if a == "--" {
			return i + 1
		}
		if !strings.HasPrefix(a, "-") || a == "-" {
			return i
		}
		if strings.HasPrefix(a, "--") {
			name := strings.TrimPrefix(a, "--")
			if strings.ContainsRune(name, '=') {
				i++
				continue
			}
			if longTakesArg[name] {
				i += 2
			} else {
				i++
			}
			continue
		}
		cluster := a[1:]
		takesNext := false
		for j := 0; j < len(cluster); j++ {
			if strings.ContainsRune(shortTakesArg, rune(cluster[j])) {
				if j+1 == len(cluster) {
					takesNext = true
				}
				break
			}
		}
		if takesNext {
			i += 2
		} else {
			i++
		}
	}
	return i
}
