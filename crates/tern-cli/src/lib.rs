//! `tern-cli` — the `tern` binary.
//!
//! The crate exposes every module the binary is assembled from so the flag
//! parser, runtime wiring, print modes and subcommands can be integration
//! tested without spawning a process.

pub mod accounts_cmd;
pub mod acp;
pub mod auth;
pub mod balance;
pub mod cli;
pub mod commands_cli;
pub mod config_cmd;
pub mod doctor;
pub mod memory;
pub mod modes;
pub mod plugin;
pub mod provider_factory;
pub mod providers;
pub mod runtime;
pub mod serve;
pub mod sessions;
pub mod skill;
pub mod stats;
pub mod theme;
pub mod trust;
pub mod uninstall;
pub mod update;
pub mod util;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::CommandFactory;
use tern_config::{Config, FlagOverrides, LoadOptions, lookup_provider};

use crate::cli::{Cli, Command};

/// Resolved directories and build metadata shared by every subcommand.
#[derive(Debug, Clone)]
pub struct Env {
    /// Absolute workspace root.
    pub work_dir: PathBuf,
    /// Global configuration directory (`TERN_CONFIG_DIR` or the platform
    /// default).
    pub config_dir: PathBuf,
    /// Data directory holding sessions and checkpoints (`TERN_DATA_DIR` or the
    /// platform default).
    pub data_dir: PathBuf,
    /// Reported build version.
    pub version: String,
}

impl Env {
    /// Resolves the environment for `work_dir`.
    pub fn detect(work_dir: PathBuf, version: impl Into<String>) -> Result<Self> {
        let config_dir = tern_config::config_dir().context("determine config directory")?;
        let data_dir = tern_config::data_dir().context("determine data directory")?;
        Ok(Self {
            work_dir,
            config_dir,
            data_dir,
            version: version.into(),
        })
    }

    /// Loads the layered configuration for this workspace plus `flags`.
    pub fn load_config(&self, flags: FlagOverrides) -> Result<Config> {
        let flags = flags_with_provider_default_model(&self.work_dir, &self.config_dir, flags)?;
        tern_config::load(&LoadOptions {
            work_dir: Some(self.work_dir.clone()),
            config_dir: Some(self.config_dir.clone()),
            flags,
        })
        .context("load configuration")
    }

    /// Builds an environment for tests with private config and data dirs.
    pub fn for_test(work_dir: impl Into<PathBuf>, root: impl AsRef<Path>) -> Self {
        let root = root.as_ref();
        Self {
            work_dir: work_dir.into(),
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            version: "test".to_string(),
        }
    }
}

/// Runs one complete `tern` invocation and returns its exit code.
pub async fn run(cli: Cli) -> i32 {
    let work_dir = match cli.flags.resolved_work_dir() {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("tern: determine working directory: {error}");
            return 1;
        }
    };

    let env = match Env::detect(work_dir, cli::BUILD_VERSION) {
        Ok(env) => env,
        Err(error) => {
            eprintln!("tern: {error}");
            return 1;
        }
    };

    dispatch(cli, env).await
}

/// Dispatches a parsed command line against a resolved [`Env`].
async fn dispatch(mut cli: Cli, env: Env) -> i32 {
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();

    match cli.command.take() {
        Some(command) => dispatch_subcommand(command, &cli, &env, &mut out, &mut err).await,
        None => modes::run_default(cli, env, &mut out, &mut err).await,
    }
}

async fn dispatch_subcommand(
    command: Command,
    cli: &Cli,
    env: &Env,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    let flags = cli.flags.flag_overrides();
    match command {
        Command::Serve(args) => {
            serve::run(
                args,
                env,
                &flags,
                cli.flags.resume.as_deref(),
                cli.flags.continue_session,
                cli.flags.super_yolo,
                out,
                err,
            )
            .await
        }
        Command::Acp => {
            acp::run(
                env,
                &flags,
                cli.flags.resume.as_deref(),
                cli.flags.continue_session,
                out,
                err,
            )
            .await
        }
        Command::Auth(args) => {
            let stdin_tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
            let stdin = std::io::stdin();
            let mut stdin = stdin.lock();
            auth::run(args, env, &flags, out, err, &mut stdin, stdin_tty)
        }
        Command::Balance(args) => balance::run(args, env, &flags, out, err).await,
        Command::Doctor(args) => doctor::run(args, env, out, err),
        Command::Providers(args) => providers::run(args, env, out, err).await,
        Command::Accounts(args) => {
            let stdin_tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
            let stdin = std::io::stdin();
            let mut stdin = stdin.lock();
            accounts_cmd::run(
                args,
                env,
                cli.flags.provider.as_deref(),
                out,
                err,
                &mut stdin,
                stdin_tty,
            )
            .await
        }
        Command::Theme(args) => theme::run(args, env, out, err),
        Command::Skill(args) => skill::run(args, env, out, err),
        Command::Plugin(args) => plugin::run(args, env, out, err).await,
        Command::Trust(args) => trust::run(args, env, false, out, err),
        Command::Untrust(args) => trust::run(args, env, true, out, err),
        Command::Sessions(args) => {
            let stdin_tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
            let stdin = std::io::stdin();
            let mut stdin = stdin.lock();
            sessions::run(args, env, out, err, &mut stdin, stdin_tty)
        }
        Command::Stats(args) => stats::run(args, env, out, err).await,
        Command::Config => config_cmd::run(env, &flags, out, err),
        Command::Commands(args) => commands_cli::run(args, env, out, err),
        Command::Undo(args) => sessions::undo(args, env, out, err),
        Command::Log => sessions::log(env, out, err),
        Command::Policy => commands_cli::policy(env, &flags, out, err),
        Command::Memory(args) => memory::run(args, env, out, err),
        Command::Version(args) => update::version(args, env, out, err).await,
        Command::Update(args) => update::run(args, env, out, err).await,
        Command::Experimental(args) => match args.action {
            cli::ExperimentalCommand::Update(upd) => {
                let mapped = cli::UpdateArgs {
                    channel: Some("experimental".to_string()),
                    experimental: true,
                    check: upd.check,
                    force: upd.force,
                };
                update::run(mapped, env, out, err).await
            }
        },
        Command::Uninstall(args) => {
            let stdin_tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
            let stdin = std::io::stdin();
            let mut stdin = stdin.lock();
            uninstall::run(args, env, out, err, &mut stdin, stdin_tty)
        }
        Command::Completions(args) => {
            clap_complete::generate(args.shell, &mut Cli::command(), "tern", out);
            0
        }
    }
}

/// Replaces a persisted model from a different provider when `--provider` is
/// passed without `--model`.
///
/// `tern-config` only applies a preset's default model while the merged model
/// still equals `DEFAULT_MODEL`, so a persisted `model = "claude-sonnet-4-5"`
/// would survive `tern serve --provider ollama`. Reconcile the flag layer here,
/// where the CLI knows the provider was explicitly selected.
pub(crate) fn flags_with_provider_default_model(
    work_dir: &Path,
    config_dir: &Path,
    mut flags: FlagOverrides,
) -> Result<FlagOverrides> {
    let Some(target) = flags
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
        .map(str::to_string)
    else {
        return Ok(flags);
    };
    if flags.model.is_some() {
        return Ok(flags);
    }

    let baseline = tern_config::load(&LoadOptions {
        work_dir: Some(work_dir.to_path_buf()),
        config_dir: Some(config_dir.to_path_buf()),
        flags: FlagOverrides::default(),
    })
    .context("load configuration")?;
    if !baseline.provider.eq_ignore_ascii_case(&target)
        && let Some(preset) = lookup_provider(&target)
    {
        flags.model = Some(preset.default_model.to_string());
    }
    Ok(flags)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn env_for_test_uses_private_directories() {
        let root = TempDir::new().unwrap();
        let env = Env::for_test(root.path().join("work"), root.path());
        assert_eq!(env.config_dir, root.path().join("config"));
        assert_eq!(env.data_dir, root.path().join("data"));
        assert_eq!(env.version, "test");
    }

    #[test]
    fn provider_flag_replaces_a_stale_model_from_another_provider() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let config_dir = root.path().join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("config.toml"),
            "provider = \"claude\"\nmodel = \"claude-sonnet-4-5\"\n",
        )
        .unwrap();
        let env = Env::for_test(&work, root.path());

        let cfg = env
            .load_config(FlagOverrides {
                provider: Some("ollama".into()),
                ..FlagOverrides::default()
            })
            .unwrap();
        assert_eq!(cfg.provider, "ollama");
        assert_eq!(cfg.model, "qwen2.5-coder:14b");

        // An explicit --model always wins.
        let cfg = env
            .load_config(FlagOverrides {
                provider: Some("ollama".into()),
                model: Some("custom-model".into()),
                ..FlagOverrides::default()
            })
            .unwrap();
        assert_eq!(cfg.model, "custom-model");

        // Same-provider --provider without --model keeps the persisted model.
        let cfg = env
            .load_config(FlagOverrides {
                provider: Some("claude".into()),
                ..FlagOverrides::default()
            })
            .unwrap();
        assert_eq!(cfg.model, "claude-sonnet-4-5");
    }

    #[test]
    fn load_config_applies_flag_overrides() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let env = Env::for_test(&work, root.path());
        let cfg = env
            .load_config(FlagOverrides {
                model: Some("deepseek-v4-pro".into()),
                permission_mode: Some("plan".into()),
                ..FlagOverrides::default()
            })
            .unwrap();
        assert_eq!(cfg.model, "deepseek-v4-pro");
        assert_eq!(cfg.permission_mode, "plan");
    }
}
