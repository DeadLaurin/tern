//! `tern skill` — manage Claude / Agent Skills.

use std::io::Write;
use std::path::PathBuf;

use crate::Env;
use crate::cli::{SkillArgs, SkillCommand, SkillInstallArgs, SkillListArgs, SkillRemoveArgs};
use crate::util::{or_dash, render_table};

/// Runs `tern skill ...`.
pub fn run(args: SkillArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match args
        .command
        .unwrap_or(SkillCommand::List(SkillListArgs::default()))
    {
        SkillCommand::List(list) => list_command(list, env, out, err),
        SkillCommand::Install(install) => install_command(install, env, out, err),
        SkillCommand::Remove(remove) => remove_command(remove, env, out, err),
    }
}

fn target_root(env: &Env, local: bool) -> PathBuf {
    if local {
        env.work_dir.join(".tern").join("skills")
    } else {
        env.config_dir.join("skills")
    }
}

fn list_command(args: SkillListArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let skills = match tern_context::list_skills(&env.work_dir, Some(&env.config_dir)) {
        Ok(skills) => skills,
        Err(error) => {
            let _ = writeln!(err, "tern skill list: {error}");
            return 1;
        }
    };

    if args.json {
        match serde_json::to_string_pretty(&skills) {
            Ok(text) => {
                let _ = writeln!(out, "{text}");
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern skill list: encode JSON: {error}");
                1
            }
        }
    } else if skills.is_empty() {
        let _ = writeln!(out, "No skills found.");
        0
    } else {
        let rows = skills
            .iter()
            .map(|skill| {
                vec![
                    skill.name.clone(),
                    skill.scope.as_str().to_string(),
                    or_dash(&skill.description).to_string(),
                    skill.path.display().to_string(),
                ]
            })
            .collect::<Vec<_>>();
        let table = render_table(&["NAME", "SCOPE", "DESCRIPTION", "PATH"], &rows);
        if let Err(error) = out.write_all(table.as_bytes()) {
            let _ = writeln!(err, "tern skill list: write output: {error}");
            return 1;
        }
        0
    }
}

fn install_command(
    args: SkillInstallArgs,
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let root = target_root(env, args.local);
    let installed = match tern_context::install_skills(&root, &args.source, args.name.as_deref()) {
        Ok(installed) => installed,
        Err(error) => {
            let _ = writeln!(err, "tern skill install: {error}");
            return 1;
        }
    };
    for skill in installed {
        let _ = writeln!(
            out,
            "Installed skill {:?} → {}",
            skill.name,
            skill.path.display()
        );
    }
    0
}

fn remove_command(
    args: SkillRemoveArgs,
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let root = target_root(env, args.local);
    match tern_context::remove_skill(&root, &args.name) {
        Ok(()) => {
            let _ = writeln!(out, "Removed skill {:?}", args.name);
            0
        }
        Err(error) => {
            let _ = writeln!(err, "tern skill remove: {error}");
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

    #[test]
    fn lists_global_and_project_skills() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        std::fs::create_dir_all(env.config_dir.join("skills")).unwrap();
        std::fs::write(
            env.config_dir.join("skills").join("demo.md"),
            "---\nname: demo\ndescription: demo skill\n---\nbody\n",
        )
        .unwrap();
        std::fs::create_dir_all(env.work_dir.join(".tern").join("skills")).unwrap();
        std::fs::write(
            env.work_dir.join(".tern").join("skills").join("local.md"),
            "---\nname: local\ndescription: local skill\n---\nbody\n",
        )
        .unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(
                SkillArgs {
                    command: Some(SkillCommand::List(SkillListArgs { json: false }))
                },
                &env,
                &mut out,
                &mut err
            ),
            0
        );
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("demo"), "{text}");
        assert!(text.contains("local"), "{text}");
        assert!(text.contains("global"), "{text}");
        assert!(text.contains("project"), "{text}");
    }

    #[test]
    fn installs_and_removes_a_local_skill() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let source = root.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            source.join("SKILL.md"),
            "---\nname: pulled\ndescription: pulled skill\n---\nbody\n",
        )
        .unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            SkillArgs {
                command: Some(SkillCommand::Install(SkillInstallArgs {
                    source: source.display().to_string(),
                    local: true,
                    name: None,
                })),
            },
            &env,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert!(env.work_dir.join(".tern/skills/pulled").exists());

        out.clear();
        let code = run(
            SkillArgs {
                command: Some(SkillCommand::Remove(SkillRemoveArgs {
                    name: "pulled".into(),
                    local: true,
                })),
            },
            &env,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        assert!(!env.work_dir.join(".tern/skills/pulled").exists());
    }
}
