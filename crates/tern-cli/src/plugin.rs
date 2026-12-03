//! `tern plugin` / `tern ext` — manage plugins (formerly extensions).

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::Env;
use crate::cli::{
    PluginArgs, PluginCommand, PluginInstallArgs, PluginListArgs, PluginNewArgs, PluginRemoveArgs,
};
use crate::util::{or_dash, render_table};

/// One row in `tern plugin list`.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct PluginRow {
    /// Manifest name.
    pub name: String,
    /// Manifest version.
    pub version: String,
    /// `global` or `project`.
    pub source: String,
    /// Whether the plugin is enabled.
    pub enabled: bool,
    /// Manifest description.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Plugin directory.
    pub dir: String,
    /// Number of contributed tools.
    pub tools: usize,
    /// Number of contributed hooks.
    pub hooks: usize,
    /// Number of contributed MCP servers.
    #[serde(rename = "mcp_servers")]
    pub mcp: usize,
}

/// Runs `tern plugin ...`.
pub async fn run(args: PluginArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match args
        .command
        .unwrap_or(PluginCommand::List(PluginListArgs::default()))
    {
        PluginCommand::List(list) => list_command(list, env, out, err),
        PluginCommand::New(new) => new_command(new, env, out, err),
        PluginCommand::Install(install) => install_command(install, env, out, err).await,
        PluginCommand::Remove(remove) => remove_command(remove, env, out, err),
        PluginCommand::Guide => {
            let _ = out.write_all(tern_ext::plugin_guide().as_bytes());
            0
        }
    }
}

fn list_command(args: PluginListArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (plugins, warnings) =
        tern_ext::list_all_extensions(Some(&env.work_dir), Some(&env.config_dir));
    for warning in warnings {
        let _ = writeln!(err, "tern plugin list: warning: {warning}");
    }
    let rows: Vec<PluginRow> = plugins
        .into_iter()
        .map(|plugin| PluginRow {
            name: plugin.manifest.name.clone(),
            version: plugin.manifest.version.clone(),
            source: plugin.source.as_str().to_string(),
            enabled: plugin.manifest.is_enabled(),
            description: plugin.manifest.description.clone(),
            dir: plugin.dir.display().to_string(),
            tools: plugin.manifest.tools.len(),
            hooks: plugin.manifest.hooks.len(),
            mcp: plugin.manifest.mcp.len(),
        })
        .collect();

    if args.json {
        match serde_json::to_string_pretty(&rows) {
            Ok(text) => {
                let _ = writeln!(out, "{text}");
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern plugin list: encode JSON: {error}");
                1
            }
        }
    } else if rows.is_empty() {
        let _ = writeln!(out, "No plugins installed.");
        let _ = writeln!(out, "Create one with: tern plugin new my-plugin");
        0
    } else {
        let table_rows = rows
            .iter()
            .map(|row| {
                vec![
                    row.name.clone(),
                    or_dash(&row.version).to_string(),
                    row.source.clone(),
                    if row.enabled { "enabled" } else { "disabled" }.to_string(),
                    row.tools.to_string(),
                    row.hooks.to_string(),
                    row.mcp.to_string(),
                    or_dash(&row.description).to_string(),
                ]
            })
            .collect::<Vec<_>>();
        let table = render_table(
            &[
                "NAME",
                "VERSION",
                "SOURCE",
                "STATUS",
                "TOOLS",
                "HOOKS",
                "MCP",
                "DESCRIPTION",
            ],
            &table_rows,
        );
        if let Err(error) = out.write_all(table.as_bytes()) {
            let _ = writeln!(err, "tern plugin list: write output: {error}");
            return 1;
        }
        0
    }
}

fn new_command(args: PluginNewArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let parent = if args.local {
        env.work_dir.join(".tern").join("plugins")
    } else {
        env.config_dir.join("plugins")
    };
    let description = args.description.unwrap_or_default();
    match tern_ext::scaffold_plugin(&parent, &args.name, &description) {
        Ok(dir) => {
            let _ = writeln!(out, "Created plugin {:?}", args.name.trim());
            for name in [tern_ext::PLUGIN_MANIFEST_FILE, "tool.sh", "README.md"] {
                let _ = writeln!(out, "  {}", dir.join(name).display());
            }
            let _ = writeln!(
                out,
                "Next: tern plugin list   (then ask the agent to call the tool)"
            );
            0
        }
        Err(error) => {
            let _ = writeln!(err, "tern plugin new: {error}");
            1
        }
    }
}

async fn install_command(
    args: PluginInstallArgs,
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    match tern_ext::install_extension(&env.config_dir, &args.source).await {
        Ok(plugin) => {
            let _ = writeln!(out, "Installed plugin {:?}", plugin.manifest.name);
            if !plugin.manifest.version.trim().is_empty() {
                let _ = writeln!(out, "  Version: {}", plugin.manifest.version);
            }
            if !plugin.manifest.description.trim().is_empty() {
                let _ = writeln!(out, "  Description: {}", plugin.manifest.description);
            }
            let location = installed_location(&env.config_dir, &plugin.manifest.name, &plugin.dir);
            let _ = writeln!(out, "  Location: {}", location.display());
            let _ = writeln!(
                out,
                "  Tools: {}, Hooks: {}, MCP servers: {}",
                plugin.manifest.tools.len(),
                plugin.manifest.hooks.len(),
                plugin.manifest.mcp.len()
            );
            0
        }
        Err(error) => {
            let _ = writeln!(err, "tern plugin install: {error}");
            1
        }
    }
}

fn installed_location(config_dir: &Path, name: &str, fallback: &Path) -> PathBuf {
    let plugins = config_dir.join(tern_ext::PLUGINS_DIR_NAME).join(name);
    if plugins.exists() {
        plugins
    } else {
        fallback.to_path_buf()
    }
}

fn remove_command(
    args: PluginRemoveArgs,
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let name = args.name.trim();
    match tern_ext::remove_extension(&env.config_dir, name) {
        Ok(()) => {
            let _ = writeln!(out, "Removed plugin {name:?}");
            0
        }
        Err(error) => {
            let _ = writeln!(err, "tern plugin remove: {error}");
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

    fn write_plugin(root: &Path, name: &str) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("plugin.toml"),
            format!(
                "name = \"{name}\"\nversion = \"1.2.3\"\ndescription = \"test plugin\"\n\n[[tools]]\nname = \"echo\"\ndescription = \"echo\"\ncommand = \"sh\"\nread_only = true\n"
            ),
        )
        .unwrap();
        dir
    }

    #[tokio::test]
    async fn installs_lists_and_removes_a_plugin() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let source = write_plugin(root.path(), "demo");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            PluginArgs {
                command: Some(PluginCommand::Install(PluginInstallArgs {
                    source: source.display().to_string(),
                })),
            },
            &env,
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("\"demo\""), "{text}");
        assert!(text.contains("1.2.3"), "{text}");

        out.clear();
        assert_eq!(
            run(
                PluginArgs {
                    command: Some(PluginCommand::List(PluginListArgs { json: true }))
                },
                &env,
                &mut out,
                &mut err
            )
            .await,
            0
        );
        let rows: Vec<PluginRow> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "demo");
        assert!(rows[0].enabled);
        assert_eq!(rows[0].tools, 1);

        out.clear();
        assert_eq!(
            run(
                PluginArgs {
                    command: Some(PluginCommand::Remove(PluginRemoveArgs {
                        name: "demo".into()
                    }))
                },
                &env,
                &mut out,
                &mut err
            )
            .await,
            0
        );
        assert!(!env.config_dir.join("plugins/demo").exists());
    }

    #[tokio::test]
    async fn scaffolds_a_plugin() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            PluginArgs {
                command: Some(PluginCommand::New(PluginNewArgs {
                    name: "fresh".into(),
                    local: true,
                    description: Some("a fresh plugin".into()),
                })),
            },
            &env,
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert!(
            env.work_dir
                .join(".tern/plugins/fresh/plugin.toml")
                .exists()
        );
    }

    #[tokio::test]
    async fn guide_contains_the_manifest_spec() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(
                PluginArgs {
                    command: Some(PluginCommand::Guide)
                },
                &env,
                &mut out,
                &mut err
            )
            .await,
            0
        );
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("plugin.toml"), "{text}");
        assert!(err.is_empty());
    }
}
