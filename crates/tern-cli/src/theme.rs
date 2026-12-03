//! `tern theme` — manage the local CSS design system.

use std::io::Write;
use std::path::PathBuf;

use serde::Serialize;

use crate::Env;
use crate::cli::{ThemeArgs, ThemeCommand, ThemeInitArgs, ThemeResetArgs, ThemeStatusArgs};

/// Machine-readable theme status.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct ThemeStatus {
    /// Global `theme.css` path.
    pub global_path: String,
    /// Project `theme.css` path.
    pub project_path: String,
    /// Files that were actually loaded.
    #[serde(default)]
    pub files: Vec<String>,
    /// Oldest schema version found.
    pub schema_version: i64,
    /// Schema version understood by this build.
    pub current_schema_version: i64,
    /// Whether a custom theme file was loaded.
    pub custom: bool,
    /// Number of custom tokens.
    pub custom_tokens: usize,
    /// Canonical tokens the custom theme does not declare.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_tokens: Vec<String>,
    /// Schema drift and missing-token warnings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Runs `tern theme ...`.
pub fn run(args: ThemeArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match args
        .command
        .unwrap_or(ThemeCommand::Status(ThemeStatusArgs::default()))
    {
        ThemeCommand::Status(status) | ThemeCommand::Check(status) => {
            status_command(status, env, out, err)
        }
        ThemeCommand::Init(init) => init_command(init, env, out, err),
        ThemeCommand::Path => {
            let _ = writeln!(out, "{}", global_path(env).display());
            0
        }
        ThemeCommand::Reset(reset) => reset_command(reset, env, out, err),
    }
}

fn global_path(env: &Env) -> PathBuf {
    env.config_dir.join(tern_theme::THEME_FILE_NAME)
}

fn project_path(env: &Env) -> PathBuf {
    env.work_dir.join(".tern").join(tern_theme::THEME_FILE_NAME)
}

fn status_command(
    args: ThemeStatusArgs,
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let loaded = match tern_theme::load(&env.config_dir, &env.work_dir) {
        Ok(loaded) => loaded,
        Err(error) => {
            let _ = writeln!(err, "tern theme: {error}");
            return 1;
        }
    };
    let status = ThemeStatus {
        global_path: global_path(env).display().to_string(),
        project_path: project_path(env).display().to_string(),
        files: loaded
            .files
            .iter()
            .map(|path| path.display().to_string())
            .collect(),
        schema_version: loaded.schema_version,
        current_schema_version: tern_theme::CURRENT_SCHEMA_VERSION,
        custom: loaded.has_custom(),
        custom_tokens: loaded.tokens.len(),
        missing_tokens: loaded.missing_tokens.clone(),
        warnings: loaded.warnings.clone(),
    };

    if args.json {
        match serde_json::to_string_pretty(&status) {
            Ok(text) => {
                let _ = writeln!(out, "{text}");
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern theme: encode status: {error}");
                1
            }
        }
    } else {
        let _ = writeln!(
            out,
            "global theme:  {}{}",
            status.global_path,
            missing_suffix(&status.global_path)
        );
        let _ = writeln!(
            out,
            "project theme: {}{}",
            status.project_path,
            missing_suffix(&status.project_path)
        );
        if status.custom {
            let _ = writeln!(out, "loaded files:  {}", status.files.join(", "));
        } else {
            let _ = writeln!(out, "using built-in defaults (no custom theme.css found)");
        }
        let _ = writeln!(
            out,
            "schema version: {} (current {})",
            status.schema_version, status.current_schema_version
        );
        let _ = writeln!(out, "custom tokens:  {}", status.custom_tokens);
        if !status.missing_tokens.is_empty() {
            let _ = writeln!(out, "missing tokens: {}", status.missing_tokens.join(", "));
        }
        if !status.warnings.is_empty() {
            let _ = writeln!(out, "warnings:");
            for warning in &status.warnings {
                let _ = writeln!(out, "  - {warning}");
            }
        }
        0
    }
}

fn init_command(args: ThemeInitArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let path = if args.local {
        project_path(env)
    } else {
        global_path(env)
    };
    let base = if args.light { "light" } else { "dark" };
    if let Err(error) = tern_theme::init_file(&path, base, args.force) {
        let _ = writeln!(err, "tern theme init: {error}");
        return 1;
    }
    let _ = writeln!(out, "created {} ({base} theme)", path.display());
    let _ = writeln!(
        out,
        "This file is yours: edits survive tern updates. Run `tern theme check` after upgrading."
    );
    0
}

fn reset_command(args: ThemeResetArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let path = if args.local {
        project_path(env)
    } else {
        global_path(env)
    };
    let base = if args.light { "light" } else { "dark" };
    if let Err(error) = tern_theme::init_file(&path, base, true) {
        let _ = writeln!(err, "tern theme reset: {error}");
        return 1;
    }
    let _ = writeln!(out, "reset {} ({base} theme)", path.display());
    0
}

fn missing_suffix(path: &str) -> &'static str {
    if std::path::Path::new(path).exists() {
        ""
    } else {
        " (not found)"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn env(root: &TempDir) -> Env {
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        Env::for_test(work, root.path())
    }

    #[test]
    fn status_reports_defaults_and_path_subcommand_prints_the_file() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(
                ThemeArgs {
                    command: Some(ThemeCommand::Status(ThemeStatusArgs { json: true }))
                },
                &env,
                &mut out,
                &mut err
            ),
            0
        );
        let status: ThemeStatus = serde_json::from_slice(&out).unwrap();
        assert!(!status.custom);
        assert_eq!(
            status.current_schema_version,
            tern_theme::CURRENT_SCHEMA_VERSION
        );

        out.clear();
        assert_eq!(
            run(
                ThemeArgs {
                    command: Some(ThemeCommand::Path)
                },
                &env,
                &mut out,
                &mut err
            ),
            0
        );
        let path = String::from_utf8(out).unwrap();
        assert!(path.trim().ends_with("theme.css"), "{path}");
    }

    #[test]
    fn init_then_reset_writes_the_template() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(
                ThemeArgs {
                    command: Some(ThemeCommand::Init(ThemeInitArgs {
                        light: true,
                        local: false,
                        force: false
                    }))
                },
                &env,
                &mut out,
                &mut err
            ),
            0
        );
        let path = global_path(&env);
        let first = std::fs::read_to_string(&path).unwrap();
        assert!(first.contains(":root"));

        out.clear();
        assert_eq!(
            run(
                ThemeArgs {
                    command: Some(ThemeCommand::Reset(ThemeResetArgs {
                        light: false,
                        local: false
                    }))
                },
                &env,
                &mut out,
                &mut err
            ),
            0
        );
        let second = std::fs::read_to_string(&path).unwrap();
        assert_ne!(first, second);
    }
}
