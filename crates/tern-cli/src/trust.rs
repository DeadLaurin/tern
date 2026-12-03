//! `tern trust` / `tern untrust` — approve or revoke a workspace.
//!
//! Project-local `.tern/` content is executable code, so it only loads after
//! the workspace is explicitly approved. Trust is bound to the current contents
//! of `.tern/`: editing those files requires trusting again.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::Env;
use crate::cli::TrustArgs;
use crate::util::{format_time_seconds, render_table};

/// Runs `tern trust` (`untrust = false`) or `tern untrust` (`untrust = true`).
pub fn run(
    args: TrustArgs,
    env: &Env,
    untrust: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let action = if untrust { "untrust" } else { "trust" };
    if args.target.len() > 1 {
        let _ = writeln!(
            err,
            "tern {action}: unexpected argument {:?}",
            args.target[1]
        );
        return 2;
    }
    if let Some(first) = args.target.first()
        && first.eq_ignore_ascii_case("list")
    {
        return list(env, out, err);
    }

    let target = match args.target.first() {
        Some(path) => absolute(Path::new(path)),
        None => Ok(env.work_dir.clone()),
    };
    let target = match target {
        Ok(target) => target,
        Err(error) => {
            let _ = writeln!(err, "tern {action}: {error}");
            return 1;
        }
    };

    if untrust {
        match tern_config::untrust_workspace_in(&env.config_dir, &target) {
            Ok(()) => {
                let _ = writeln!(out, "Revoked trust for workspace {}.", target.display());
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern untrust: {error}");
                1
            }
        }
    } else {
        match tern_config::trust_workspace_in(&env.config_dir, &target) {
            Ok(()) => {
                if tern_config::has_project_extensions(&target) {
                    let _ = writeln!(
                        out,
                        "Trusted workspace {}. Project .tern extensions will load on the next start.",
                        target.display()
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "Trusted workspace {} (no project .tern extensions found).",
                        target.display()
                    );
                }
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern trust: {error}");
                1
            }
        }
    }
}

fn list(env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let workspaces = match tern_config::list_trusted_workspaces_in(&env.config_dir) {
        Ok(workspaces) => workspaces,
        Err(error) => {
            let _ = writeln!(err, "tern trust: {error}");
            return 1;
        }
    };
    if workspaces.is_empty() {
        let _ = writeln!(out, "No trusted workspaces.");
        return 0;
    }
    let rows = workspaces
        .iter()
        .map(|workspace| {
            vec![
                workspace.path.clone(),
                format_time_seconds(Some(workspace.trusted_at)),
            ]
        })
        .collect::<Vec<_>>();
    let table = render_table(&["PATH", "TRUSTED AT"], &rows);
    if let Err(error) = out.write_all(table.as_bytes()) {
        let _ = writeln!(err, "tern trust: write output: {error}");
        return 1;
    }
    0
}

fn absolute(path: &Path) -> anyhow::Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(tern_safepath::clean_path(&abs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn setup(root: &TempDir) -> (Env, PathBuf) {
        let work = root.path().join("work");
        std::fs::create_dir_all(work.join(".tern/plugins/demo")).unwrap();
        std::fs::write(work.join(".tern/hooks.toml"), "").unwrap();
        let env = Env::for_test(&work, root.path());
        (env, work)
    }

    #[test]
    fn trust_untrust_and_list_round_trip() {
        let root = TempDir::new().unwrap();
        let (env, work) = setup(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();

        let code = run(
            TrustArgs {
                target: vec![work.display().to_string()],
            },
            &env,
            false,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("Trusted workspace"), "{text}");
        assert!(text.contains("extensions will load"), "{text}");
        assert!(tern_config::is_workspace_trusted_in(&env.config_dir, &work).unwrap());

        out.clear();
        assert_eq!(
            run(
                TrustArgs {
                    target: vec!["list".into()]
                },
                &env,
                false,
                &mut out,
                &mut err
            ),
            0
        );
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("TRUSTED AT"), "{text}");
        let expected_work = std::fs::canonicalize(&work).unwrap_or_else(|_| work.clone());
        assert!(
            text.contains(&work.display().to_string())
                || text.contains(&expected_work.display().to_string()),
            "{text}"
        );

        out.clear();
        assert_eq!(
            run(
                TrustArgs {
                    target: vec![work.display().to_string()]
                },
                &env,
                true,
                &mut out,
                &mut err
            ),
            0
        );
        assert!(!tern_config::is_workspace_trusted_in(&env.config_dir, &work).unwrap());
    }

    #[test]
    fn too_many_arguments_return_two() {
        let root = TempDir::new().unwrap();
        let (env, _) = setup(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(
                TrustArgs {
                    target: vec!["a".into(), "b".into()]
                },
                &env,
                false,
                &mut out,
                &mut err
            ),
            2
        );
        assert!(
            String::from_utf8(err)
                .unwrap()
                .contains("unexpected argument")
        );
    }
}
