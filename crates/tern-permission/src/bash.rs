//! Bash command risk classification: the conservative read-only allowlist.
//!
//! Ported from `internal/permission/bash.go`. [`is_read_only_bash_command`]
//! answers whether a command is a single, non-composing shell command that can
//! only inspect state. It is used to auto-allow safe inspection commands and by
//! plan/explore agents, so every unknown form is rejected.

use crate::rules::default_bash_deny_reason;
use crate::shellparse::analyze_shell;

/// Binaries that only inspect state. Individual flags can still mutate, which
/// is why each binary below gets a dedicated check.
const READ_ONLY_COMMANDS: &[&str] = &[
    "basename", "cal", "cat", "cmp", "comm", "cut", "date", "df", "diff", "dirname", "du", "echo",
    "egrep", "fgrep", "file", "find", "git", "go", "grep", "head", "hexdump", "id", "jq", "ls",
    "nl", "od", "pwd", "printf", "printenv", "ps", "realpath", "readlink", "rg", "sed", "sort",
    "stat", "strings", "tail", "tr", "tree", "type", "uname", "uniq", "wc", "whereis", "which",
    "whoami", "yq",
];

/// Reports whether `cmd` is a single, non-composing shell command from a
/// conservative read-only allowlist.
///
/// The command is parsed with a real shell parser. Pipelines, redirects, command
/// and process substitutions, background jobs, compound commands and command
/// chaining are all rejected, as are known mutating subcommands and flags (`git
/// -c`, `go test`, `find -delete`, `sed -i`, `sort -o`, ...). Quoted or escaped
/// flags are normalised before inspection. Anything not recognised is rejected.
pub fn is_read_only_bash_command(cmd: &str) -> bool {
    let cmd = cmd.trim();
    if cmd.is_empty() {
        return false;
    }
    // Built-in destructive rules always win.
    if default_bash_deny_reason(cmd).is_some() {
        return false;
    }

    let Ok(analysis) = analyze_shell(cmd) else {
        // Unparseable commands cannot be proven read-only.
        return false;
    };
    if !analysis.single_simple
        || analysis.has_redir
        || analysis.has_background
        || analysis.has_func
        || analysis.commands.len() != 1
    {
        return false;
    }
    let command = &analysis.commands[0];
    if !command.all_literal() || command.args.is_empty() {
        return false;
    }
    read_only_argv(&command.arg_texts())
}

fn read_only_argv(argv: &[String]) -> bool {
    let Some(name) = argv.first() else {
        return false;
    };
    if name.is_empty() || name.starts_with('-') {
        return false;
    }
    // Reject path prefixes such as ./cat, /tmp/git or /usr/bin/cat. Only a bare
    // command name may match the allowlist.
    if name.contains('/') || name.contains('\\') {
        return false;
    }
    let args = &argv[1..];

    // At most a bare "env" is read-only (it prints the environment). Every form
    // that runs another command must be inspected as that command.
    if name == "env" {
        return args.is_empty();
    }
    if !READ_ONLY_COMMANDS.contains(&name.as_str()) {
        return false;
    }

    // Flags that write files for otherwise read-only commands.
    for arg in args {
        if arg == "--output" || arg.starts_with("--output=") {
            return false;
        }
    }

    match name.as_str() {
        "find" => read_only_find(args),
        "sed" => read_only_sed(args),
        "git" => read_only_git(args),
        "go" => read_only_go(args),
        "rg" => read_only_ripgrep(args),
        "yq" => read_only_yq(args),
        "sort" => read_only_sort(args),
        "tree" => read_only_tree(args),
        "file" => read_only_file(args),
        "date" => read_only_date(args),
        _ => true,
    }
}

fn read_only_find(args: &[String]) -> bool {
    for arg in args {
        if matches!(
            arg.as_str(),
            "-delete"
                | "-exec"
                | "-execdir"
                | "-ok"
                | "-okdir"
                | "-fls"
                | "-fprint"
                | "-fprint0"
                | "-fprintf"
        ) {
            return false;
        }
    }
    true
}

fn read_only_sort(args: &[String]) -> bool {
    for arg in args {
        if arg.starts_with("--compress-program") {
            return false;
        }
        if arg.starts_with("--") {
            continue;
        }
        if arg.starts_with('-') && arg != "-" {
            // sort's -o/--output writes a file and may be combined with other
            // short flags (-ro out.txt).
            if arg[1..].contains('o') {
                return false;
            }
        }
    }
    true
}

fn read_only_ripgrep(args: &[String]) -> bool {
    for arg in args {
        if arg == "--pre"
            || arg.starts_with("--pre=")
            || arg == "--pre-glob"
            || arg.starts_with("--pre-glob=")
        {
            return false;
        }
    }
    true
}

fn read_only_yq(args: &[String]) -> bool {
    for arg in args {
        if arg == "--inplace"
            || arg.starts_with("--inplace=")
            || arg == "--in-place"
            || arg.starts_with("--in-place=")
        {
            return false;
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('i') {
            return false;
        }
    }
    true
}

fn read_only_tree(args: &[String]) -> bool {
    for arg in args {
        if arg.starts_with("--") {
            continue;
        }
        if arg.starts_with('-') && arg != "-" && arg[1..].contains('o') {
            return false;
        }
    }
    true
}

fn read_only_file(args: &[String]) -> bool {
    for arg in args {
        if arg == "--compile" || arg.starts_with("--compile=") {
            return false;
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('C') {
            // file -C compiles magic files (writes magic.mgc).
            return false;
        }
    }
    true
}

fn read_only_date(args: &[String]) -> bool {
    for arg in args {
        if arg == "--set" || arg.starts_with("--set=") {
            return false;
        }
        if arg.starts_with("--") || !arg.starts_with('-') || arg == "-" {
            continue;
        }
        let cluster: Vec<char> = arg.chars().skip(1).collect();
        for c in cluster {
            match c {
                's' => return false,
                // -I takes an optional format attached to the same word and
                // -r/-d/-f/-v take a value; the rest is not a flag cluster.
                'I' | 'r' | 'd' | 'f' | 'v' => break,
                _ => {}
            }
        }
    }
    true
}

fn read_only_sed(args: &[String]) -> bool {
    let mut script_seen = false;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let mut skip_next = false;
        if arg == "--" {
            if !script_seen && index + 1 < args.len() {
                if sed_script_unsafe(&args[index + 1]) {
                    return false;
                }
                script_seen = true;
                skip_next = true;
            }
        } else if arg == "-e" || arg == "--expression" {
            if index + 1 >= args.len() || sed_script_unsafe(&args[index + 1]) {
                return false;
            }
            script_seen = true;
            skip_next = true;
        } else if let Some(rest) = arg.strip_prefix("--expression=") {
            if sed_script_unsafe(rest) {
                return false;
            }
            script_seen = true;
        } else if arg == "-f" || arg == "--file" || arg.starts_with("--file=") {
            // A script file cannot be inspected from here; reject rather than
            // risk allowing w/W/e commands hidden inside it.
            return false;
        } else if arg == "-i" || arg.starts_with("-i.") || arg.starts_with("--in-place") {
            return false;
        } else if arg.starts_with('-') && arg != "-" {
            // Short flag cluster. Any "i" means in-place editing (-i, -ni,
            // -Ei, ...). -e/-f may also have their argument attached
            // (-e's/a/b/e', -fscript), so inspect that too.
            let cluster: Vec<char> = arg.chars().skip(1).collect();
            let mut position = 0;
            while position < cluster.len() {
                match cluster[position] {
                    'i' | 'f' => return false,
                    'e' => {
                        let rest: String = cluster[position + 1..].iter().collect();
                        if rest.is_empty() {
                            if index + 1 >= args.len() || sed_script_unsafe(&args[index + 1]) {
                                return false;
                            }
                            script_seen = true;
                            skip_next = true;
                        } else {
                            if sed_script_unsafe(&rest) {
                                return false;
                            }
                            script_seen = true;
                        }
                        break;
                    }
                    _ => {}
                }
                position += 1;
            }
        } else if !script_seen {
            if sed_script_unsafe(arg) {
                return false;
            }
            script_seen = true;
        }
        index += if skip_next { 2 } else { 1 };
    }
    true
}

/// Reports whether a sed script contains commands that write files or execute
/// shell commands: `w`, `W`, `e`, or an `s///` with the `e`/`w`/`W` flag.
fn sed_script_unsafe(script: &str) -> bool {
    split_sed_commands(script)
        .iter()
        .any(|chunk| sed_chunk_unsafe(chunk))
}

fn split_sed_commands(script: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut escaped = false;
    for c in script.chars() {
        if escaped {
            current.push(c);
            escaped = false;
            continue;
        }
        if c == '\\' {
            current.push(c);
            escaped = true;
            continue;
        }
        if c == ';' || c == '\n' {
            out.push(std::mem::take(&mut current));
            continue;
        }
        current.push(c);
    }
    out.push(current);
    out
}

fn trim_chars(chars: &[char]) -> &[char] {
    let mut start = 0;
    let mut end = chars.len();
    while start < end && chars[start].is_whitespace() {
        start += 1;
    }
    while end > start && chars[end - 1].is_whitespace() {
        end -= 1;
    }
    &chars[start..end]
}

fn sed_chunk_unsafe(chunk: &str) -> bool {
    let chars: Vec<char> = chunk.chars().collect();
    let mut current: &[char] = &chars;

    loop {
        current = trim_chars(current);
        if current.is_empty() {
            return false;
        }
        if current[0] == '!' {
            current = &current[1..];
            continue;
        }
        let Some(rest) = skip_sed_address(current) else {
            break;
        };
        if rest.len() == current.len() {
            break;
        }
        current = rest;
        // A range address is "addr1,addr2".
        let trimmed = trim_chars(current);
        if trimmed.first() == Some(&',') {
            let second = trim_chars(&trimmed[1..]);
            if let Some(rest2) = skip_sed_address(second)
                && rest2.len() != second.len()
            {
                current = rest2;
                continue;
            }
        }
    }

    current = trim_chars(current);
    if current.is_empty() {
        return false;
    }
    match current[0] {
        'w' | 'W' | 'e' => true,
        's' => sed_subst_unsafe(current),
        '{' => {
            // A block groups further sed commands. Keep parsing its contents so
            // "{ e id }", "{ w file }" and "{ s/a/b/e }" cannot hide commands.
            let inner: String = current[1..].iter().collect();
            let mut inner = inner.trim().to_string();
            if let Some(stripped) = inner.strip_suffix('}') {
                inner = stripped.trim().to_string();
            }
            sed_chunk_unsafe(&inner)
        }
        _ => false,
    }
}

fn skip_sed_address(chars: &[char]) -> Option<&[char]> {
    let first = *chars.first()?;
    if first == '$' {
        return Some(&chars[1..]);
    }
    if first.is_ascii_digit() {
        let mut index = 0;
        while index < chars.len() && chars[index].is_ascii_digit() {
            index += 1;
        }
        if index < chars.len() && (chars[index] == '~' || chars[index] == '+') {
            index += 1;
            while index < chars.len() && chars[index].is_ascii_digit() {
                index += 1;
            }
        }
        return Some(&chars[index..]);
    }
    if first == '+' && chars.len() > 1 && chars[1].is_ascii_digit() {
        let mut index = 1;
        while index < chars.len() && chars[index].is_ascii_digit() {
            index += 1;
        }
        return Some(&chars[index..]);
    }
    if first == '/' {
        let mut index = 1;
        let mut escaped = false;
        while index < chars.len() {
            let c = chars[index];
            if escaped {
                escaped = false;
                index += 1;
                continue;
            }
            if c == '\\' {
                escaped = true;
                index += 1;
                continue;
            }
            if c == '/' {
                index += 1;
                if index < chars.len() && (chars[index] == 'I' || chars[index] == 'M') {
                    index += 1;
                }
                return Some(&chars[index..]);
            }
            index += 1;
        }
        return None;
    }
    if first == '\\' && chars.len() >= 3 {
        let delimiter = chars[1];
        let mut index = 2;
        let mut escaped = false;
        while index < chars.len() {
            let c = chars[index];
            if escaped {
                escaped = false;
                index += 1;
                continue;
            }
            if c == '\\' {
                escaped = true;
                index += 1;
                continue;
            }
            if c == delimiter {
                index += 1;
                if index < chars.len() && (chars[index] == 'I' || chars[index] == 'M') {
                    index += 1;
                }
                return Some(&chars[index..]);
            }
            index += 1;
        }
        return None;
    }
    None
}

fn sed_subst_unsafe(chars: &[char]) -> bool {
    if chars.len() < 2 {
        return true;
    }
    let delimiter = chars[1];
    let mut index = 2;
    let mut parts = 0;
    let mut escaped = false;
    while index < chars.len() && parts < 2 {
        let c = chars[index];
        if escaped {
            escaped = false;
            index += 1;
            continue;
        }
        if c == '\\' {
            escaped = true;
            index += 1;
            continue;
        }
        if c == delimiter {
            parts += 1;
            index += 1;
            continue;
        }
        index += 1;
    }
    if parts < 2 {
        // Malformed or uses syntax we cannot analyse confidently.
        return true;
    }
    for c in &chars[index..] {
        match c {
            'e' | 'w' | 'W' => return true,
            ' ' | '\t' | ';' | '\n' => return false,
            _ => {}
        }
    }
    false
}

/// Allows only clearly non-mutating git subcommands and flag sets.
fn read_only_git(args: &[String]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "-C" {
            if index + 1 >= args.len() {
                return false;
            }
            index += 2;
            continue;
        }
        if arg == "-c"
            || matches!(
                arg.as_str(),
                "--config-env"
                    | "--exec-path"
                    | "--git-dir"
                    | "--work-tree"
                    | "--namespace"
                    | "--super-prefix"
            )
        {
            return false;
        }
        if arg.starts_with("-c") && !arg.starts_with("--") {
            return false;
        }
        if dangerous_git_option(arg) {
            return false;
        }
        if matches!(
            arg.as_str(),
            "--no-pager"
                | "-P"
                | "--paginate"
                | "--bare"
                | "--no-optional-locks"
                | "--no-replace-objects"
                | "--literal-pathspecs"
                | "--glob-pathspecs"
                | "--noglob-pathspecs"
                | "--icase-pathspecs"
                | "--no-advice"
        ) {
            index += 1;
            continue;
        }
        if arg.starts_with('-') {
            // Unknown global flag: fail closed.
            return false;
        }
        break;
    }
    if index >= args.len() {
        return false;
    }
    let sub = &args[index];
    let rest = &args[index + 1..];

    for arg in rest {
        if dangerous_git_option(arg) {
            return false;
        }
    }

    match sub.as_str() {
        "status" | "diff" | "log" | "show" | "rev-parse" | "describe" | "blame" | "ls-files"
        | "ls-tree" | "ls-remote" | "grep" | "shortlog" | "show-ref" | "cat-file"
        | "merge-base" | "name-rev" | "whatchanged" | "version" => true,
        "reflog" => {
            // "git reflog" and "git reflog show" only display history, while
            // "reflog expire" and "reflog delete" mutate it.
            match rest.first() {
                None => true,
                Some(first) => first == "show",
            }
        }
        "branch" => {
            for arg in rest {
                match arg.as_str() {
                    "-a" | "-r" | "-v" | "-vv" | "--list" | "--show-current" | "--all"
                    | "--remotes" | "--verbose" | "--no-color" | "-l" => continue,
                    _ => {}
                }
                // Unknown flags may mutate (-d, -D, -m); positional arguments
                // mean creation or renaming.
                return false;
            }
            true
        }
        "tag" => {
            for arg in rest {
                match arg.as_str() {
                    "-l" | "--list" | "-n" | "--contains" | "--no-contains" | "--merged"
                    | "--points-at" => continue,
                    // Unknown flags may mutate, and a positional argument
                    // creates a tag.
                    _ => return false,
                }
            }
            true
        }
        "remote" => {
            for arg in rest {
                match arg.as_str() {
                    "-v" | "--verbose" | "show" | "get-url" => continue,
                    _ => return false,
                }
            }
            true
        }
        "config" => {
            // Only explicit reads are allowed: "git config user.name value"
            // writes, while "git config --get user.name" is safe.
            let mut read = false;
            for arg in rest {
                if matches!(
                    arg.as_str(),
                    "--get"
                        | "--get-all"
                        | "--list"
                        | "-l"
                        | "--show-origin"
                        | "--show-scope"
                        | "--name-only"
                ) || arg.starts_with("--get")
                {
                    read = true;
                } else if arg.starts_with('-') || !read {
                    return false;
                }
            }
            read
        }
        "stash" => match rest.first() {
            None => false,
            Some(first) => first == "list" || first == "show",
        },
        _ => false,
    }
}

fn dangerous_git_option(arg: &str) -> bool {
    const DANGEROUS: &[&str] = &[
        "--upload-pack",
        "--receive-pack",
        "--exec",
        "--output",
        "--open-files-in-pager",
        "--config-env",
        "--exec-path",
        "--git-dir",
        "--work-tree",
        "--namespace",
        "--super-prefix",
        "--filters",
        "--textconv",
        "--ext-diff",
        "--pager",
    ];
    if DANGEROUS
        .iter()
        .any(|name| arg == *name || arg.starts_with(&format!("{name}=")))
    {
        return true;
    }
    // `git grep -O<command>` / `-O <command>` opens the matched file in an
    // arbitrary pager command (equivalent to `--open-files-in-pager`), so it
    // executes shell code. Reject the whole `-O...` short-option family.
    if !arg.starts_with("--") && (arg == "-O" || arg.starts_with("-O")) {
        return true;
    }
    false
}

/// Allows only genuinely non-executing `go` inspection subcommands.
fn read_only_go(args: &[String]) -> bool {
    for arg in args {
        if arg == "-toolexec"
            || arg.starts_with("-toolexec=")
            || arg == "-vettool"
            || arg.starts_with("-vettool=")
            || arg == "-o"
            || arg.starts_with("-o=")
        {
            return false;
        }
    }

    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "-C" {
            if index + 1 >= args.len() {
                return false;
            }
            index += 2;
            continue;
        }
        if arg.starts_with("-C=") {
            index += 1;
            continue;
        }
        if arg.starts_with('-') {
            // An unknown leading flag without an "=value" form may consume the
            // following word, so fail closed instead of desynchronising.
            if arg.contains('=') {
                index += 1;
                continue;
            }
            return false;
        }
        break;
    }
    if index >= args.len() {
        return false;
    }
    let sub = &args[index];
    let rest = &args[index + 1..];

    match sub.as_str() {
        "version" | "doc" | "list" => true,
        "env" => {
            for arg in rest {
                if arg == "-w" || arg == "-u" || arg.starts_with("-w=") || arg.starts_with("-u=") {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_read_only_commands() {
        let allowed: &[&str] = &[
            "git status",
            "git status --short",
            "git diff HEAD",
            "git diff --stat",
            "git log --oneline -5",
            "git show HEAD:main.go",
            "git branch -a",
            "git branch --show-current",
            "git tag -l",
            "git remote -v",
            "git config --get user.name",
            "git -C /repo status",
            "git blame main.go",
            "git ls-files",
            "git stash list",
            "ls -la",
            "ls *.go",
            "cat go.mod",
            "head -n 10 main.go",
            "tail -5 log.txt",
            "wc -l main.go",
            "find . -name '*.go'",
            "rg foo",
            "grep -rn bar .",
            "go list ./...",
            "go env GOPATH",
            "go version",
            "go doc fmt.Println",
            "env",
            "pwd",
            "which go",
            "echo hi",
            "sort file.txt",
            "uniq file.txt",
            "diff a.txt b.txt",
            "sed -n '1,10p' file.txt",
            "jq . package.json",
            "stat main.go",
            "du -sh .",
            "file main.go",
            "cat 'file with spaces.txt'",
            "sed -E 's/a/b/g' file.txt",
            "date -Is",
            "sort -n in.txt",
        ];
        for command in allowed {
            assert!(
                is_read_only_bash_command(command),
                "expected {command:?} to be read-only"
            );
        }
    }

    #[test]
    fn rejects_mutating_and_composing_commands() {
        let rejected: &[&str] = &[
            "",
            "   ",
            "rm -rf /tmp/x",
            "ls | grep x",
            "ls && rm -rf /",
            "cat a > b",
            "cat a >> b",
            "cat < a",
            "echo $(rm -rf /tmp/x)",
            "echo `whoami`",
            "git commit -m x",
            "git push",
            "git push --force",
            "git checkout main",
            "git switch main",
            "git reset --hard",
            "git clean -fd",
            "git add .",
            "git branch -D foo",
            "git branch new-branch",
            "git tag v1.0.0",
            "git config user.name x",
            "git stash",
            "git log --output=x",
            "go build ./...",
            "go test ./...",
            "go test -race ./internal/permission/...",
            "go vet ./...",
            "env sh -c id",
            "go run main.go",
            "go generate ./...",
            "go get example.com/x",
            "go mod tidy",
            "find . -delete",
            "find . -exec rm {} ;",
            "sed -i 's/a/b/' file",
            "sed --in-place 's/a/b/' file",
            "sort -o out.txt in.txt",
            "npm install",
            "touch x",
            "mkdir d",
            "mv a b",
            "cp a b",
            "chmod 777 x",
            "curl https://example.com",
            "tee out.txt",
            "sudo ls",
            "FOO=bar ls",
            "./rm -rf /tmp/x",
        ];
        for command in rejected {
            assert!(
                !is_read_only_bash_command(command),
                "expected {command:?} to be rejected"
            );
        }
    }

    #[test]
    fn rejects_security_bypasses() {
        let rejected: &[&str] = &[
            "env sh -c id",
            "env FOO=bar cat /etc/passwd",
            "./cat /etc/passwd",
            "/bin/cat /etc/passwd",
            "/tmp/git status",
            "/usr/bin/cat /etc/passwd",
            "sudo cat /etc/passwd",
            "command cat /etc/passwd",
            "nohup cat /etc/passwd",
            "git status && id",
            "git status; id",
            "git status | id",
            "git status || id",
            "git status &",
            "cat a > b",
            "cat a >> b",
            "cat a >| b",
            "cat a &> b",
            "cat a <> b",
            "cat < a",
            "echo $(id)",
            "echo `id`",
            "cat <(id)",
            "cat >(id)",
            "find . \"-delete\"",
            "find . '-de'lete",
            "find . \"-exec\" rm {} \\;",
            "find . \"-fprint\" out.txt",
            "sed \"-i\" 's/a/b/' file",
            "sed \"-ni\" 's/a/b/' file",
            "sed \"-Ei\" 's/a/b/' file",
            "sed \"--in-place\" 's/a/b/' file",
            "sed 's/a/b/e' file",
            "sed -e's/a/b/e' file",
            "sed -ne's/a/b/e' file",
            "sed -e'1w out.txt' file",
            "sed 's/a/b/w out.txt' file",
            "sed '1w out.txt' file",
            "sed '1e id' file",
            "sed '/needle/e id' file",
            "sed '1{ e id }' file",
            "sed '1{ s/a/b/e }' file",
            "sed '1{ w out.txt }' file",
            "sort \"-o\" out.txt in.txt",
            "sort \"-ro\" out.txt in.txt",
            "sort --output=out.txt in.txt",
            "git -c core.fsmonitor=evil status",
            "git -ccore.fsmonitor=evil status",
            "git --config-env=core.fsmonitor=evil status",
            "git --exec-path=/tmp/evil status",
            "git --git-dir=/tmp/evil status",
            "git ls-remote --upload-pack=evil origin",
            "git ls-remote origin --upload-pack evil",
            "git log --output=x",
            "git reflog expire --expire=now --all",
            "git reflog delete HEAD@{0}",
            "go test ./...",
            "go test -race ./...",
            "go vet ./...",
            "go list -toolexec=evil ./...",
            "go list -vettool=evil ./...",
            "go list -o out ./...",
            "go env -w GOPATH=/tmp",
            "go env -u GOPATH",
            "rg --pre evil foo",
            "rg --pre=evil foo",
            "rg --pre-glob '*.go' foo",
            "yq -i '.a = 1' file.yaml",
            "yq --inplace '.a = 1' file.yaml",
            "sort --compress-program=evil in.txt",
            "tree -o out.txt .",
            "file -C -m magic",
            "file --compile -m magic",
            "date -s 2020-01-01",
            "date -us 2020-01-01",
            "date --set=2020-01-01",
            "git diff --ext-diff",
            "git cat-file --filters HEAD:file",
            "git show --textconv HEAD:file",
            "git grep -O'sh -c id' foo",
            "git grep -Osh foo",
            "git grep -O id foo",
            "git grep -Osh -c id foo",
            "git grep --open-files-in-pager=sh foo",
            "git grep --open-files-in-pager sh foo",
            "git --pager=evil status",
            "git --pager evil status",
        ];
        for command in rejected {
            assert!(
                !is_read_only_bash_command(command),
                "expected {command:?} to be rejected"
            );
        }
    }

    #[test]
    fn sed_script_analysis() {
        assert!(!sed_script_unsafe("s/a/b/"));
        assert!(!sed_script_unsafe("1,10p"));
        assert!(!sed_script_unsafe("/needle/p"));
        assert!(sed_script_unsafe("s/a/b/e"));
        assert!(sed_script_unsafe("1w out.txt"));
        assert!(sed_script_unsafe("1{ e id }"));
        assert!(sed_script_unsafe("1e id"));
    }
}
