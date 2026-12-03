//! `tern auth` — inspect, store and clear provider credentials.
//!
//! Credentials are written through [`tern_config::save_api_key_for_provider`],
//! which sanitizes the value and preserves keys of other providers. The key is
//! never echoed back to the terminal.

use std::io::{BufRead, Write};
use std::path::Path;

use tern_config::FlagOverrides;

use crate::Env;
use crate::cli::AuthArgs;
use crate::provider_factory::is_loopback_base_url;

/// Runs `tern auth [status|login|logout]`.
pub fn run(
    args: AuthArgs,
    env: &Env,
    flags: &FlagOverrides,
    out: &mut dyn Write,
    err: &mut dyn Write,
    input: &mut dyn BufRead,
    stdin_tty: bool,
) -> i32 {
    let action = args
        .action
        .as_deref()
        .unwrap_or("status")
        .trim()
        .to_ascii_lowercase();
    match action.as_str() {
        "status" | "show" => status(env, flags, out, err),
        "login" | "set" => login(args, env, flags, out, err, input, stdin_tty),
        "logout" | "remove" | "clear" => logout(env, flags, out, err),
        other => {
            let _ = writeln!(
                err,
                "tern auth: unknown action {other:?} (want status, login or logout)"
            );
            2
        }
    }
}

fn status(env: &Env, flags: &FlagOverrides, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let config = match env.load_config(flags.clone()) {
        Ok(config) => config,
        Err(error) => {
            let _ = writeln!(err, "tern auth: {error}");
            return 1;
        }
    };
    let marker = if is_loopback_base_url(&config.base_url) {
        "[local]"
    } else if config.api_key.trim().is_empty() {
        "[not set]"
    } else {
        "[set]"
    };
    let _ = writeln!(out, "provider: {}", config.provider);
    let _ = writeln!(out, "base_url: {}", config.base_url);
    let _ = writeln!(out, "api_key:  {marker}");
    let _ = writeln!(out, "config:   {}", env.config_dir.display());
    0
}

fn login(
    args: AuthArgs,
    env: &Env,
    flags: &FlagOverrides,
    out: &mut dyn Write,
    err: &mut dyn Write,
    input: &mut dyn BufRead,
    stdin_tty: bool,
) -> i32 {
    let config = match env.load_config(flags.clone()) {
        Ok(config) => config,
        Err(error) => {
            let _ = writeln!(err, "tern auth: {error}");
            return 1;
        }
    };
    let provider_name = flags
        .provider
        .clone()
        .unwrap_or_else(|| config.provider.clone());

    let key = match args.key {
        Some(key) => tern_config::sanitize_api_key(&key),
        None => {
            if !stdin_tty {
                let _ = writeln!(
                    err,
                    "tern auth: no terminal available; pass --key or run `tern auth login` interactively"
                );
                return 1;
            }
            let env_name = tern_config::lookup_provider(&provider_name)
                .map(|preset| preset.env_var)
                .filter(|name| !name.is_empty())
                .unwrap_or(tern_config::ENV_GENERIC_API_KEY);
            let _ = write!(out, "Enter {env_name}: ");
            let _ = out.flush();
            let mut line = String::new();
            if let Err(error) = input.read_line(&mut line) {
                let _ = writeln!(err, "tern auth: read API key: {error}");
                return 1;
            }
            let _ = writeln!(out);
            tern_config::sanitize_api_key(&line)
        }
    };

    if key.is_empty() {
        let _ = writeln!(err, "tern auth: API key must not be empty");
        return 1;
    }
    if let Err(error) =
        tern_config::save_api_key_for_provider(&env.config_dir, &provider_name, &key)
    {
        let _ = writeln!(err, "tern auth: {error}");
        return 1;
    }
    let _ = writeln!(
        out,
        "saved {provider_name} API key to {}",
        env.config_dir.display()
    );
    0
}

fn logout(env: &Env, flags: &FlagOverrides, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let provider_name = match flags.provider.clone() {
        Some(provider) => provider,
        None => match env.load_config(flags.clone()) {
            Ok(config) => config.provider,
            Err(error) => {
                let _ = writeln!(err, "tern auth: {error}");
                return 1;
            }
        },
    };
    if let Err(error) = remove_key(&env.config_dir, &provider_name) {
        let _ = writeln!(err, "tern auth: {error}");
        return 1;
    }
    let _ = writeln!(out, "removed stored credentials for {provider_name}");
    0
}

fn remove_key(config_dir: &Path, provider_name: &str) -> anyhow::Result<()> {
    // An empty value is the crate's canonical way to clear a provider entry
    // while preserving the rest of the credentials file.
    tern_config::save_api_key_for_provider(config_dir, provider_name, "")
        .map_err(|error| anyhow::anyhow!("{error}"))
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
    fn status_reports_a_missing_key_without_leaking_it() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input = std::io::Cursor::new(Vec::new());
        let code = run(
            AuthArgs {
                action: Some("status".into()),
                key: None,
            },
            &env,
            &FlagOverrides::default(),
            &mut out,
            &mut err,
            &mut input,
            false,
        );
        assert_eq!(code, 0);
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("provider: deepseek"), "{text}");
        assert!(text.contains("api_key:  [not set]"), "{text}");
    }

    #[test]
    fn login_persists_the_key_and_logout_clears_it() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input = std::io::Cursor::new(Vec::new());
        let code = run(
            AuthArgs {
                action: Some("login".into()),
                key: Some("sk-test-secret".into()),
            },
            &env,
            &FlagOverrides::default(),
            &mut out,
            &mut err,
            &mut input,
            false,
        );
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        let stored = tern_config::load_api_key_for_provider(&env.config_dir, "deepseek").unwrap();
        assert_eq!(stored, "sk-test-secret");

        out.clear();
        let code = run(
            AuthArgs {
                action: Some("logout".into()),
                key: None,
            },
            &env,
            &FlagOverrides::default(),
            &mut out,
            &mut err,
            &mut input,
            false,
        );
        assert_eq!(code, 0);
        let stored = tern_config::load_api_key_for_provider(&env.config_dir, "deepseek").unwrap();
        assert!(stored.is_empty());
    }

    #[test]
    fn unknown_actions_return_two() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input = std::io::Cursor::new(Vec::new());
        let code = run(
            AuthArgs {
                action: Some("wat".into()),
                key: None,
            },
            &env,
            &FlagOverrides::default(),
            &mut out,
            &mut err,
            &mut input,
            false,
        );
        assert_eq!(code, 2);
        assert!(String::from_utf8(err).unwrap().contains("unknown action"));
    }
}
