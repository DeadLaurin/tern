//! `tern memory` — persistent global and project memory notes.

use std::io::Write;

use serde::Serialize;

use crate::Env;
use crate::cli::{MemoryAddArgs, MemoryArgs, MemoryCommand, MemoryRemoveArgs, MemoryShowArgs};
use crate::util::{format_count, render_table, truncate};

/// A serializable view of one memory for `--json`.
#[derive(Debug, Clone, Serialize)]
struct MemoryJson {
    name: String,
    scope: String,
    path: String,
    bytes: usize,
    content: String,
}

impl From<&tern_context::MemoryEntry> for MemoryJson {
    fn from(entry: &tern_context::MemoryEntry) -> Self {
        Self {
            name: entry.name.clone(),
            scope: entry.scope.as_str().to_string(),
            path: entry.path.display().to_string(),
            bytes: entry.content.len(),
            content: entry.content.clone(),
        }
    }
}

/// Runs `tern memory ...`.
pub fn run(args: MemoryArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let command = args.command.unwrap_or(MemoryCommand::List);
    match command {
        MemoryCommand::List => list(env, args.global, args.json, out, err),
        MemoryCommand::Show(show_args) => show(env, show_args, args.global, args.json, out, err),
        MemoryCommand::Add(add_args) => add(env, add_args, args.global, out, err),
        MemoryCommand::Rm(remove_args) => remove(env, remove_args, args.global, out, err),
    }
}

fn scope(global: bool) -> tern_context::Scope {
    if global {
        tern_context::Scope::Global
    } else {
        tern_context::Scope::Project
    }
}

fn list(env: &Env, global: bool, json: bool, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut memories = match tern_context::list_memories(&env.work_dir, Some(&env.config_dir)) {
        Ok(memories) => memories,
        Err(error) => {
            let _ = writeln!(err, "tern memory list: {error}");
            return 1;
        }
    };
    if global {
        memories.retain(|entry| entry.scope == tern_context::Scope::Global);
    }

    if json {
        let values = memories.iter().map(MemoryJson::from).collect::<Vec<_>>();
        match serde_json::to_string_pretty(&values) {
            Ok(text) => {
                let _ = writeln!(out, "{text}");
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern memory list: encode JSON: {error}");
                1
            }
        }
    } else if memories.is_empty() {
        let _ = writeln!(out, "No memories found.");
        0
    } else {
        let rows = memories
            .iter()
            .map(|entry| {
                vec![
                    truncate(&entry.name, 32),
                    entry.scope.as_str().to_string(),
                    format_count(entry.content.len()),
                    truncate(entry.path.to_string_lossy().as_ref(), 60),
                ]
            })
            .collect::<Vec<_>>();
        let table = render_table(&["NAME", "SCOPE", "BYTES", "PATH"], &rows);
        if let Err(error) = out.write_all(table.as_bytes()) {
            let _ = writeln!(err, "tern memory list: write output: {error}");
            return 1;
        }
        0
    }
}

fn show(
    env: &Env,
    args: MemoryShowArgs,
    global: bool,
    json: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let entry = match tern_context::load_memory(&env.work_dir, Some(&env.config_dir), &args.name) {
        Ok(entry) => entry,
        Err(error) => {
            let _ = writeln!(err, "tern memory show: {error}");
            return 1;
        }
    };
    if global && entry.scope != tern_context::Scope::Global {
        let _ = writeln!(
            err,
            "tern memory show: {:?} exists only in the project scope; rerun without --global",
            args.name
        );
        return 1;
    }
    if json {
        match serde_json::to_string_pretty(&MemoryJson::from(&entry)) {
            Ok(text) => {
                let _ = writeln!(out, "{text}");
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern memory show: encode JSON: {error}");
                1
            }
        }
    } else {
        let _ = writeln!(out, "name:   {}", entry.name);
        let _ = writeln!(out, "scope:  {}", entry.scope);
        let _ = writeln!(out, "path:   {}", entry.path.display());
        let _ = writeln!(out);
        if let Err(error) = out.write_all(entry.content.as_bytes()) {
            let _ = writeln!(err, "tern memory show: write output: {error}");
            return 1;
        }
        if !entry.content.ends_with('\n') {
            let _ = writeln!(out);
        }
        0
    }
}

fn add(
    env: &Env,
    args: MemoryAddArgs,
    global: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    match tern_context::save_memory(
        &env.work_dir,
        Some(&env.config_dir),
        scope(global),
        &args.name,
        &args.content,
    ) {
        Ok(entry) => {
            let _ = writeln!(
                out,
                "Saved {} memory {:?} to {}",
                entry.scope,
                entry.name,
                entry.path.display()
            );
            0
        }
        Err(error) => {
            let _ = writeln!(err, "tern memory add: {error}");
            1
        }
    }
}

fn remove(
    env: &Env,
    args: MemoryRemoveArgs,
    global: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    match tern_context::delete_memory(
        &env.work_dir,
        Some(&env.config_dir),
        scope(global),
        &args.name,
    ) {
        Ok(true) => {
            let _ = writeln!(out, "Deleted {} memory {:?}", scope(global), args.name);
            0
        }
        Ok(false) => {
            let _ = writeln!(
                err,
                "tern memory rm: no {} memory named {:?}",
                scope(global),
                args.name
            );
            1
        }
        Err(error) => {
            let _ = writeln!(err, "tern memory rm: {error}");
            1
        }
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

    fn args(command: MemoryCommand, global: bool, json: bool) -> MemoryArgs {
        MemoryArgs {
            command: Some(command),
            global,
            json,
        }
    }

    #[test]
    fn memory_crud_round_trips_in_the_project_scope() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();

        assert_eq!(
            run(
                args(
                    MemoryCommand::Add(MemoryAddArgs {
                        name: "notes".into(),
                        content: "remember the milk".into(),
                    }),
                    false,
                    false,
                ),
                &env,
                &mut out,
                &mut err,
            ),
            0
        );
        assert!(String::from_utf8_lossy(&out).contains("project"));

        out.clear();
        assert_eq!(
            run(
                args(MemoryCommand::List, false, true),
                &env,
                &mut out,
                &mut err
            ),
            0
        );
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value[0]["name"], "notes");
        assert_eq!(value[0]["scope"], "project");
        assert_eq!(value[0]["content"], "remember the milk");

        out.clear();
        assert_eq!(
            run(
                args(
                    MemoryCommand::Show(MemoryShowArgs {
                        name: "notes".into()
                    }),
                    false,
                    false,
                ),
                &env,
                &mut out,
                &mut err,
            ),
            0
        );
        assert!(String::from_utf8_lossy(&out).contains("remember the milk"));

        out.clear();
        assert_eq!(
            run(
                args(
                    MemoryCommand::Rm(MemoryRemoveArgs {
                        name: "notes".into()
                    }),
                    false,
                    false,
                ),
                &env,
                &mut out,
                &mut err,
            ),
            0
        );
        assert!(
            tern_context::list_memories(&env.work_dir, Some(&env.config_dir))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn global_memories_are_written_to_the_config_directory() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(
                args(
                    MemoryCommand::Add(MemoryAddArgs {
                        name: "shared".into(),
                        content: "global note".into(),
                    }),
                    true,
                    false,
                ),
                &env,
                &mut out,
                &mut err,
            ),
            0
        );
        let file = env.config_dir.join("memory/shared.md");
        assert_eq!(std::fs::read_to_string(file).unwrap(), "global note");

        out.clear();
        assert_eq!(
            run(
                args(MemoryCommand::List, true, true),
                &env,
                &mut out,
                &mut err
            ),
            0
        );
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value.as_array().unwrap().len(), 1);
        assert_eq!(value[0]["scope"], "global");
    }

    #[test]
    fn invalid_names_are_rejected_without_touching_the_filesystem() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(
                args(
                    MemoryCommand::Add(MemoryAddArgs {
                        name: "../escape".into(),
                        content: "nope".into(),
                    }),
                    false,
                    false,
                ),
                &env,
                &mut out,
                &mut err,
            ),
            1
        );
        assert!(
            String::from_utf8(err)
                .unwrap()
                .contains("invalid memory name")
        );
    }
}
