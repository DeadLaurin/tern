//! `tern commands` and `tern policy` — read-only introspection commands.

use std::io::Write;

use serde::Serialize;
use tern_config::FlagOverrides;
use tern_permission::{DEFAULT_DENY_BASH_PATTERNS, DEFAULT_DENY_WRITE_PATHS, Mode, WebPolicy};

use crate::Env;
use crate::cli::CommandsArgs;

/// One slash command row.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct CommandRow {
    /// Command name without the leading slash.
    pub name: String,
    /// One-line description.
    pub description: String,
    /// Usage string.
    pub usage: String,
    /// `builtin`, `global` or `project`.
    pub source: String,
}

/// Runs `tern commands`.
pub fn run(args: CommandsArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut rows: Vec<CommandRow> = tern_tui::BUILTIN_COMMANDS
        .iter()
        .map(|spec| CommandRow {
            name: spec.name.to_string(),
            description: spec.description.to_string(),
            usage: spec.usage.to_string(),
            source: "builtin".to_string(),
        })
        .collect();

    match tern_context::load_commands(&env.work_dir, Some(&env.config_dir)) {
        Ok(commands) => {
            for command in commands {
                rows.push(CommandRow {
                    name: command.name.clone(),
                    description: command.description.clone(),
                    usage: format!("/{}", command.name),
                    source: command.scope.as_str().to_string(),
                });
            }
        }
        Err(error) => {
            let _ = writeln!(err, "tern commands: warning: {error}");
        }
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name).then(a.source.cmp(&b.source)));

    if args.json {
        match serde_json::to_string_pretty(&rows) {
            Ok(text) => {
                let _ = writeln!(out, "{text}");
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern commands: encode JSON: {error}");
                1
            }
        }
    } else {
        for row in &rows {
            let _ = writeln!(
                out,
                "{:<22} {:<8} {}",
                row.usage,
                row.source,
                if row.description.is_empty() {
                    "-"
                } else {
                    &row.description
                }
            );
        }
        0
    }
}

/// Runs `tern policy`.
pub fn policy(env: &Env, flags: &FlagOverrides, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let config = match env.load_config(flags.clone()) {
        Ok(config) => config,
        Err(error) => {
            let _ = writeln!(err, "tern policy: {error}");
            return 1;
        }
    };
    let mode = match Mode::parse(&config.permission_mode) {
        Ok(mode) => mode,
        Err(error) => {
            let _ = writeln!(err, "tern policy: {error}");
            return 1;
        }
    };
    let web = match WebPolicy::parse(&config.web_permission) {
        Ok(web) => web,
        Err(error) => {
            let _ = writeln!(err, "tern policy: {error}");
            return 1;
        }
    };

    let _ = writeln!(out, "tern policy\n");
    let _ = writeln!(out, "  Permission mode: {}", mode.as_str());
    let _ = writeln!(out, "  Web policy:      {}", web.as_str());
    let _ = writeln!(out, "  Workspace root:  {}", env.work_dir.display());
    let _ = writeln!(out, "\nBuilt-in deny paths (writes are always blocked):");
    for path in DEFAULT_DENY_WRITE_PATHS {
        let _ = writeln!(out, "  {path}");
    }
    let _ = writeln!(
        out,
        "\nBuilt-in deny bash patterns (commands are always blocked):"
    );
    for pattern in DEFAULT_DENY_BASH_PATTERNS {
        let _ = writeln!(out, "  {pattern}");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn commands_lists_builtins_and_custom_commands() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(work.join(".tern/commands")).unwrap();
        std::fs::write(
            work.join(".tern/commands/review.md"),
            "---\ndescription: review code\n---\nReview $ARGUMENTS\n",
        )
        .unwrap();
        let env = Env::for_test(&work, root.path());
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(CommandsArgs { json: true }, &env, &mut out, &mut err),
            0
        );
        let rows: Vec<CommandRow> = serde_json::from_slice(&out).unwrap();
        assert!(
            rows.iter()
                .any(|row| row.name == "help" && row.source == "builtin")
        );
        let review = rows.iter().find(|row| row.name == "review").unwrap();
        assert_eq!(review.source, "project");
    }

    #[test]
    fn policy_reports_modes_and_deny_rules() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(root.path().join("config")).unwrap();
        std::fs::write(
            root.path().join("config/config.toml"),
            "permission_mode = \"auto-edit\"\nweb_permission = \"deny\"\n",
        )
        .unwrap();
        let env = Env::for_test(&work, root.path());
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            policy(&env, &FlagOverrides::default(), &mut out, &mut err),
            0
        );
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("Permission mode: auto-edit"), "{text}");
        assert!(text.contains("Web policy:      deny"), "{text}");
        assert!(text.contains("~/.ssh/*"), "{text}");
        assert!(text.contains("rm -rf /"), "{text}");

        out.clear();
        let flags = FlagOverrides {
            permission_mode: Some("plan".into()),
            ..FlagOverrides::default()
        };
        assert_eq!(policy(&env, &flags, &mut out, &mut err), 0);
        assert!(
            String::from_utf8_lossy(&out)
                .into_owned()
                .contains("Permission mode: plan")
        );
    }
}
