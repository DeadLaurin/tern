//! Custom slash commands discovered in `.tern/commands/` and the global
//! configuration directory.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tern_safepath::read_regular_file_capped;

use crate::agents::Scope;
use crate::error::{ContextError, is_ignorable_read_error};
use crate::frontmatter::split_front_matter;
use crate::skills::MAX_SKILL_FILE_BYTES;
use crate::util::resolve_dir;

/// A custom markdown prompt template discovered in the global or project
/// commands directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommand {
    /// Command name usable as `/name`; defaults to the file stem.
    pub name: String,
    /// One-line description from frontmatter, if any.
    pub description: String,
    /// Absolute path of the markdown file.
    pub path: PathBuf,
    /// Origin of the command.
    pub scope: Scope,
    /// Markdown body, including argument placeholders.
    pub template: String,
}

impl SlashCommand {
    /// Substitutes command placeholders in the template:
    ///
    /// * `$ARGUMENTS` is replaced with the complete argument string.
    /// * `$1`, `$2`, … are replaced with whitespace-separated positional
    ///   arguments. Single and double quotes group words containing spaces.
    ///
    /// Missing positional arguments expand to the empty string. Placeholders in
    /// the argument text itself are never re-expanded.
    pub fn expand(&self, args: &str) -> String {
        let words = split_args(args);
        let template = self.template.as_bytes();
        let mut out: Vec<u8> = Vec::with_capacity(template.len() + args.len());

        let mut index = 0;
        while index < template.len() {
            if template[index] != b'$' {
                out.push(template[index]);
                index += 1;
                continue;
            }

            if template[index..].starts_with(b"$ARGUMENTS") {
                out.extend_from_slice(args.as_bytes());
                index += "$ARGUMENTS".len();
                continue;
            }

            let mut end = index + 1;
            while end < template.len() && template[end].is_ascii_digit() {
                end += 1;
            }
            if end == index + 1 {
                out.push(b'$');
                index += 1;
                continue;
            }

            // Only ASCII digits were consumed, so this slice is valid UTF-8.
            let digits = std::str::from_utf8(&template[index + 1..end]).unwrap_or_default();
            if let Ok(position) = digits.parse::<usize>()
                && position >= 1
                && position <= words.len()
            {
                out.extend_from_slice(words[position - 1].as_bytes());
            }
            index = end;
        }

        String::from_utf8_lossy(&out).into_owned()
    }
}

/// Loads commands from the global and project command directories.
///
/// Project commands override global commands with the same name. The result is
/// sorted by name.
pub fn load_commands(
    work_dir: impl AsRef<Path>,
    global_config_dir: Option<&Path>,
) -> Result<Vec<SlashCommand>, ContextError> {
    let work_dir = resolve_dir(work_dir)?;
    let mut merged: Vec<SlashCommand> = Vec::new();

    if let Some(global_config_dir) = global_config_dir
        && let Ok(global_dir) = resolve_dir(global_config_dir)
    {
        for mut command in discover_commands(&global_dir.join("commands"), None)? {
            command.scope = Scope::Global;
            merge_command(&mut merged, command);
        }
    }

    for mut command in discover_commands(&work_dir.join(".tern").join("commands"), Some(&work_dir))?
    {
        command.scope = Scope::Project;
        merge_command(&mut merged, command);
    }

    merged.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.path.cmp(&right.path))
    });
    Ok(merged)
}

/// Finds and returns a single command by name.
pub fn load_command(
    work_dir: impl AsRef<Path>,
    global_config_dir: Option<&Path>,
    name: &str,
) -> Result<SlashCommand, ContextError> {
    let name = name.trim();
    load_commands(work_dir, global_config_dir)?
        .into_iter()
        .find(|command| command.name == name)
        .ok_or_else(|| ContextError::CommandNotFound(name.to_string()))
}

/// Keeps the last command registered under a name: project commands are
/// discovered after global ones, so they win.
fn merge_command(merged: &mut Vec<SlashCommand>, command: SlashCommand) {
    if let Some(existing) = merged.iter_mut().find(|entry| entry.name == command.name) {
        *existing = command;
    } else {
        merged.push(command);
    }
}

/// Scans a commands directory. A missing directory is not an error.
///
/// When `root` is set, command files must stay inside it and symlinks escaping
/// it are skipped. Non-regular and oversized files are rejected.
fn discover_commands(dir: &Path, root: Option<&Path>) -> Result<Vec<SlashCommand>, ContextError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(ContextError::io(
                format!("read commands directory {}", dir.display()),
                err,
            ));
        }
    };

    let mut found: Vec<SlashCommand> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| {
            ContextError::io(format!("read commands directory {}", dir.display()), err)
        })?;

        let entry_name = entry.file_name().to_string_lossy().into_owned();
        if entry_name.starts_with('.') {
            continue;
        }
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        if is_dir || !has_markdown_extension(&entry_name) {
            continue;
        }

        let path = entry.path();
        let read = match root {
            Some(root) => tern_safepath::read_workspace_file_capped(
                root,
                &path,
                MAX_SKILL_FILE_BYTES,
                false,
                false,
            ),
            None => read_regular_file_capped(&path, MAX_SKILL_FILE_BYTES, false),
        };
        let data = match read {
            Ok((data, _truncated)) => data,
            Err(err) if is_ignorable_read_error(&err) => continue,
            Err(err) => {
                return Err(ContextError::safepath(
                    format!("read command {}", path.display()),
                    err,
                ));
            }
        };

        let (meta, body) = split_front_matter(&String::from_utf8_lossy(&data));
        let declared = meta.name.as_deref().unwrap_or_default().trim();
        let name = if declared.is_empty() {
            file_stem(&entry_name)
        } else {
            declared.to_string()
        };
        if name.is_empty() {
            continue;
        }

        let command = SlashCommand {
            name,
            description: meta.description.unwrap_or_default(),
            path,
            scope: Scope::Project,
            template: body.trim().to_string(),
        };

        // Deterministic tie-break when two files declare the same name.
        match found.iter_mut().find(|entry| entry.name == command.name) {
            Some(existing) if existing.path > command.path => continue,
            Some(existing) => *existing = command,
            None => found.push(command),
        }
    }

    Ok(found)
}

fn has_markdown_extension(name: &str) -> bool {
    Path::new(name)
        .extension()
        .map(|ext| ext.eq_ignore_ascii_case("md"))
        .unwrap_or(false)
}

fn file_stem(name: &str) -> String {
    Path::new(name)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Splits an argument string into words, honouring single and double quotes and
/// backslash escapes. Empty quoted words are preserved.
pub fn split_args(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    fn flush(args: &mut Vec<String>, current: &mut String, started: &mut bool) {
        if !*started {
            return;
        }
        args.push(std::mem::take(current));
        *started = false;
    }

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            started = true;
            escaped = false;
            continue;
        }

        match ch {
            '\\' if !in_single => {
                escaped = true;
                started = true;
            }
            _ if in_single => {
                if ch == '\'' {
                    in_single = false;
                } else {
                    current.push(ch);
                }
            }
            _ if in_double => {
                if ch == '"' {
                    in_double = false;
                } else {
                    current.push(ch);
                }
            }
            '\'' => {
                in_single = true;
                started = true;
            }
            '"' => {
                in_double = true;
                started = true;
            }
            ' ' | '\t' | '\n' | '\r' => flush(&mut args, &mut current, &mut started),
            _ => {
                current.push(ch);
                started = true;
            }
        }
    }

    if escaped {
        // A trailing backslash is literal rather than an escape.
        current.push('\\');
        started = true;
    }
    flush(&mut args, &mut current, &mut started);

    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{must_index, write_test_file};
    use tempfile::TempDir;

    fn command(template: &str) -> SlashCommand {
        SlashCommand {
            name: "test".into(),
            description: String::new(),
            path: PathBuf::from("/tmp/test.md"),
            scope: Scope::Project,
            template: template.into(),
        }
    }

    #[test]
    fn load_commands_overrides_and_expands() {
        let global = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();

        write_test_file(
            &global.path().join("commands/review.md"),
            "---\ndescription: Global review\n---\nGLOBAL $ARGUMENTS | $1 | $2\n",
        );
        write_test_file(
            &global.path().join("commands/ignored.txt"),
            "not a command\n",
        );
        write_test_file(
            &work_dir.path().join(".tern/commands/review.md"),
            "---\nname: review\ndescription: Project review\n---\nPROJECT $ARGUMENTS | $1 | $2\n",
        );
        write_test_file(
            &work_dir.path().join(".tern/commands/plain.md"),
            "Echo $ARGUMENTS\n",
        );

        let commands = load_commands(work_dir.path(), Some(global.path())).unwrap();
        assert_eq!(commands.len(), 2, "{commands:#?}");
        assert_eq!(commands[0].name, "plain");
        assert_eq!(commands[1].name, "review");

        let review = &commands[1];
        assert_eq!(review.description, "Project review");
        assert_eq!(review.scope, Scope::Project);
        assert_eq!(
            review.path,
            work_dir.path().join(".tern/commands/review.md")
        );

        assert_eq!(
            review.expand("\"src/a b.go\" second"),
            "PROJECT \"src/a b.go\" second | src/a b.go | second"
        );

        let loaded = load_command(work_dir.path(), Some(global.path()), "review").unwrap();
        assert_eq!(loaded.template, review.template);
        let missing = load_command(work_dir.path(), Some(global.path()), "missing").unwrap_err();
        assert!(matches!(missing, ContextError::CommandNotFound(name) if name == "missing"));
    }

    #[test]
    fn expansion_edge_cases() {
        let cases: [(&str, &str, &str); 6] = [
            ("A=$1 B=$2 C=$3", "one", "A=one B= C="),
            ("$1|$10", "1 2 3 4 5 6 7 8 9 ten", "1|ten"),
            ("[$ARGUMENTS]", "$1 $2", "[$1 $2]"),
            (
                "$1 / $2 / $3",
                "'a b' c\\ d \"e \\\"f\\\"\"",
                "a b / c d / e \"f\"",
            ),
            ("plain command", "ignored", "plain command"),
            ("cost is $", "x", "cost is $"),
        ];

        for (template, args, want) in cases {
            assert_eq!(
                command(template).expand(args),
                want,
                "template {template:?}"
            );
        }
    }

    #[test]
    fn split_args_handles_quotes_and_escapes() {
        assert_eq!(split_args("a \"b c\" 'd e'"), ["a", "b c", "d e"]);
        assert_eq!(split_args("\"\""), [""]);
        assert_eq!(split_args("a\\ b"), ["a b"]);
        assert!(split_args("  ").is_empty());
        assert_eq!(split_args("'unterminated"), ["unterminated"]);
        assert_eq!(split_args("trailing\\"), ["trailing\\"]);
    }

    #[test]
    fn skips_unsafe_workspace_entries() {
        use std::process::Command;

        let global = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        let commands_dir = work_dir.path().join(".tern/commands");
        fs::create_dir_all(&commands_dir).unwrap();

        let outside = TempDir::new().unwrap().path().join("evil.md");
        write_test_file(&outside, "---\nname: evil\n---\nsecret $ARGUMENTS\n");

        let symlinked = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::symlink;
                symlink(&outside, commands_dir.join("evil.md")).is_ok()
            }
            #[cfg(not(unix))]
            {
                false
            }
        };

        let fifo_created = Command::new("mkfifo")
            .arg(commands_dir.join("pipe.md"))
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        write_test_file(
            &commands_dir.join("huge.md"),
            &"x".repeat(MAX_SKILL_FILE_BYTES as usize + 1),
        );
        write_test_file(
            &commands_dir.join("good.md"),
            "---\nname: good\n---\nbody $ARGUMENTS\n",
        );

        let commands = load_commands(work_dir.path(), Some(global.path())).unwrap();
        let names: Vec<&str> = commands.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"good"), "{commands:#?}");
        for unsafe_name in ["evil", "pipe", "huge"] {
            assert!(
                !names.contains(&unsafe_name),
                "{unsafe_name} leaked: {names:?}"
            );
        }
        if !symlinked && !fifo_created {
            // Nothing beyond the size cap is exercised on this platform.
            assert_eq!(names.len(), 1);
        }
        let err = load_command(work_dir.path(), Some(global.path()), "evil").unwrap_err();
        assert!(matches!(err, ContextError::CommandNotFound(_)), "{err:?}");
    }

    #[test]
    fn expands_placeholders_without_touching_unknown_syntax() {
        // `$0` is not a positional and out-of-range positions expand to
        // nothing, exactly like the Go implementation.
        let expanded = command("$0 $01 $99999 $ARGUMENT").expand("a b");
        assert_eq!(expanded, " a  $ARGUMENT");
    }

    #[test]
    fn formats_multibyte_templates_safely() {
        let expanded = command("héllo $1 — ok").expand("wörld");
        assert_eq!(expanded, "héllo wörld — ok");
        must_index(&expanded, "wörld");
    }
}
