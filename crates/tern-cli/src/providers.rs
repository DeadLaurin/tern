//! `tern providers` — list built-in provider presets (hosted APIs and local
//! LLM servers) and forget stored API keys.

use std::io::Write;

use serde::Serialize;
use tern_config::{
    Config, ProviderKind, builtin_providers, delete_api_key_for_provider, load_account_store,
    load_api_key_for_provider, slugify_account_id, upsert_account,
};

use crate::Env;
use crate::cli::{ProvidersArgs, ProvidersCommand, ProvidersLogoutArgs};
use crate::util::{or_dash, render_table};

/// One provider row.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct ProviderRow {
    /// Stable preset identifier.
    pub name: &'static str,
    /// Human-readable name.
    pub display_name: &'static str,
    /// Canonical base URL.
    pub base_url: &'static str,
    /// Environment variable holding the key, when any.
    #[serde(skip_serializing_if = "str::is_empty")]
    pub env_var: &'static str,
    /// Model used when the user did not choose one.
    pub default_model: &'static str,
    /// `[set]`, `[not set]` or `[local]`.
    pub key_status: String,
    /// Privacy notice shown when selecting the provider.
    #[serde(skip_serializing_if = "str::is_empty")]
    pub data_notice: &'static str,
    /// `api` or `local`.
    pub kind: String,
}

/// Collects the provider rows for `config_dir`.
pub fn rows(config_dir: &std::path::Path, config: Option<&Config>) -> Vec<ProviderRow> {
    builtin_providers()
        .iter()
        .map(|preset| {
            let local = preset.kind == ProviderKind::Local
                || config
                    .map(|config| {
                        crate::provider_factory::is_loopback_base_url(&config.base_url)
                            && config.provider.eq_ignore_ascii_case(preset.name)
                    })
                    .unwrap_or(false);
            let key_status = if local {
                "[local]"
            } else {
                match load_api_key_for_provider(config_dir, preset.name) {
                    Ok(key) if !key.trim().is_empty() => "[set]",
                    _ => "[not set]",
                }
            };
            ProviderRow {
                name: preset.name,
                display_name: preset.display_name,
                base_url: preset.base_url,
                env_var: preset.env_var,
                default_model: preset.default_model,
                key_status: key_status.to_string(),
                data_notice: preset.data_notice,
                kind: if local {
                    "local".to_string()
                } else {
                    preset.kind.as_str().to_string()
                },
            }
        })
        .collect()
}

/// Runs `tern providers`.
pub async fn run(args: ProvidersArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match args.command.unwrap_or(ProvidersCommand::List) {
        ProvidersCommand::List => run_list(args.json, env, out, err),
        ProvidersCommand::Logout(logout) => run_logout(args.json, logout, env, out, err),
    }
}

fn run_list(json: bool, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let config = env.load_config(Default::default()).ok();
    let rows = rows(&env.config_dir, config.as_ref());

    if json {
        return write_json(&rows, out, err);
    }

    let api = rows
        .iter()
        .filter(|row| row.kind == "api")
        .collect::<Vec<_>>();
    let local = rows
        .iter()
        .filter(|row| row.kind == "local")
        .collect::<Vec<_>>();

    let mut text = String::from("tern providers\n");
    text.push_str("\nAPI Providers\n");
    text.push_str(&render_table(
        &["PROVIDER", "KEY", "ENV VAR", "DEFAULT MODEL", "BASE URL"],
        &api.iter()
            .map(|row| {
                vec![
                    row.name.to_string(),
                    row.key_status.clone(),
                    or_dash(row.env_var).to_string(),
                    row.default_model.to_string(),
                    row.base_url.to_string(),
                ]
            })
            .collect::<Vec<_>>(),
    ));

    text.push_str("\nLocal LLMs\n");
    text.push_str(&render_table(
        &["PROVIDER", "DEFAULT MODEL", "BASE URL"],
        &local
            .iter()
            .map(|row| {
                vec![
                    row.name.to_string(),
                    row.default_model.to_string(),
                    row.base_url.to_string(),
                ]
            })
            .collect::<Vec<_>>(),
    ));

    text.push_str(
        "\nNote: Free tiers (Google Gemini AI Studio, OpenRouter ':free' models) may log prompts/outputs for provider training — do not send secrets or private code.\n",
    );
    text.push_str(
        "Sign in: tern auth login --provider <name>   |   Accounts: tern accounts add <provider> <label> --api-key <key>   |   Check balance: tern balance\n",
    );
    text.push_str(
        "Forget a stored key: tern providers logout <provider>   |   Manage accounts: tern accounts\n",
    );
    if let Err(error) = out.write_all(text.as_bytes()) {
        let _ = writeln!(err, "tern providers: write output: {error}");
        return 1;
    }
    0
}

fn run_logout(
    json: bool,
    args: ProvidersLogoutArgs,
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let provider = args.provider.trim().to_ascii_lowercase();
    if provider.is_empty() {
        let _ = writeln!(err, "tern providers: provider name must not be empty");
        return 2;
    }

    let explicit_account = args.account.as_deref().is_some();
    let account = match resolve_account(env, &provider, args.account.as_deref()) {
        Ok(account) => account,
        Err(message) => {
            let _ = writeln!(err, "tern providers: {message}");
            return 1;
        }
    };

    // An explicit `--account` only touches that account in `accounts.toml`.
    // The provider-wide key in `credentials.toml` is cleared only when no
    // account was requested, so logging out one account cannot silently break
    // the others.
    let (removed, account_id) = if explicit_account {
        let Some(mut account) = account else {
            let _ = writeln!(err, "tern providers: no {provider} account was selected");
            return 1;
        };
        let account_id = account.id.clone();
        account.api_key.clear();
        if let Err(error) = upsert_account(&env.config_dir, account) {
            let _ = writeln!(err, "tern providers: clear account key: {error}");
            return 1;
        }
        (false, Some(account_id))
    } else {
        match delete_api_key_for_provider(&env.config_dir, &provider) {
            Ok(removed) => (removed, None),
            Err(error) => {
                let _ = writeln!(err, "tern providers: {error}");
                return 1;
            }
        }
    };

    if json {
        let payload = serde_json::json!({
            "provider": provider,
            "account": account_id,
            "logged_out": removed || account_id.is_some(),
        });
        return write_json(&payload, out, err);
    }
    if removed {
        let _ = writeln!(out, "Removed the stored {provider} API key.");
    } else if let Some(id) = account_id.as_deref() {
        let _ = writeln!(out, "Cleared the stored API key for {provider}/{id}.");
    } else {
        let _ = writeln!(out, "No stored {provider} API key was found.");
    }
    let _ = writeln!(
        out,
        "Next: `tern auth login --provider {provider}` or `tern accounts add {provider} <label> --api-key <key>`."
    );
    0
}

/// Resolves the optional account argument against the account store.
///
/// `Ok(None)` means no account was requested and none is configured (for
/// example when clearing only the provider-wide API key).
pub(crate) fn resolve_account(
    env: &Env,
    provider: &str,
    requested: Option<&str>,
) -> Result<Option<tern_config::ProviderAccount>, String> {
    let store = load_account_store(&env.config_dir).map_err(|error| error.to_string())?;
    let accounts = store.accounts_for(provider);
    if accounts.is_empty() {
        return if requested.is_some() {
            Err(format!("no {provider} accounts are configured"))
        } else {
            Ok(None)
        };
    }
    let target = match requested {
        Some(raw) => {
            let id = slugify_account_id(raw);
            accounts
                .into_iter()
                .find(|account| account.id == id || account.label.eq_ignore_ascii_case(raw.trim()))
                .cloned()
                .ok_or_else(|| format!("unknown account {id} for provider {provider}"))?
        }
        None => {
            let active = store.active_account_id(provider);
            accounts
                .iter()
                .copied()
                .find(|account| Some(account.id.as_str()) == active)
                .or_else(|| accounts.first().copied())
                .cloned()
                .ok_or_else(|| format!("no {provider} accounts are configured"))?
        }
    };
    Ok(Some(target))
}

fn write_json<T: Serialize>(value: &T, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match serde_json::to_string_pretty(value) {
        Ok(text) => {
            if let Err(error) = writeln!(out, "{text}") {
                let _ = writeln!(err, "tern providers: write output: {error}");
                return 1;
            }
            0
        }
        Err(error) => {
            let _ = writeln!(err, "tern providers: encode JSON: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn lists_every_preset_and_marks_local_providers() {
        let root = TempDir::new().unwrap();
        let env = Env::for_test(root.path(), root.path());
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(
                ProvidersArgs {
                    command: None,
                    json: true
                },
                &env,
                &mut out,
                &mut err
            )
            .await,
            0
        );
        let rows: serde_json::Value = serde_json::from_slice(&out).unwrap();
        let rows = rows.as_array().unwrap();
        assert!(rows.len() >= 8);
        let deepseek = rows.iter().find(|row| row["name"] == "deepseek").unwrap();
        assert_eq!(deepseek["key_status"], "[not set]");
        assert_eq!(deepseek["kind"], "api");
        let ollama = rows.iter().find(|row| row["name"] == "ollama").unwrap();
        assert_eq!(ollama["key_status"], "[local]");
        assert_eq!(ollama["kind"], "local");
        assert!(!rows.iter().any(|row| row["kind"] == "cli_subscription"));
    }

    #[tokio::test]
    async fn text_output_has_groups_status_and_note() {
        let root = TempDir::new().unwrap();
        let env = Env::for_test(root.path(), root.path());
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(
                ProvidersArgs {
                    command: Some(ProvidersCommand::List),
                    json: false
                },
                &env,
                &mut out,
                &mut err
            )
            .await,
            0
        );
        let text = String::from_utf8(out).unwrap();
        for wanted in [
            "API Providers",
            "Local LLMs",
            "deepseek",
            "claude",
            "ollama",
            "lmstudio",
            "tern auth login",
            "tern balance",
        ] {
            assert!(text.contains(wanted), "missing {wanted:?}:\n{text}");
        }
        assert!(!text.contains("CLI Subscriptions"), "{text}");
    }

    #[tokio::test]
    async fn logout_clears_api_keys_and_reports_next_steps() {
        let root = TempDir::new().unwrap();
        let env = Env::for_test(root.path(), root.path());
        tern_config::save_api_key_for_provider(&env.config_dir, "deepseek", "sk-test").unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(
                ProvidersArgs {
                    command: Some(ProvidersCommand::Logout(ProvidersLogoutArgs {
                        provider: "deepseek".into(),
                        account: None,
                    })),
                    json: true,
                },
                &env,
                &mut out,
                &mut err
            )
            .await,
            0
        );
        let payload: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(payload["provider"], "deepseek");
        assert_eq!(payload["logged_out"], true);
        assert!(
            tern_config::load_api_key_for_provider(&env.config_dir, "deepseek")
                .unwrap()
                .is_empty()
        );

        // Plain output tells the user how to sign in again.
        let mut plain_out = Vec::new();
        let mut plain_err = Vec::new();
        assert_eq!(
            run_logout(
                false,
                ProvidersLogoutArgs {
                    provider: "deepseek".into(),
                    account: None,
                },
                &env,
                &mut plain_out,
                &mut plain_err
            ),
            0
        );
        let text = String::from_utf8(plain_out).unwrap();
        assert!(text.contains("tern auth login"), "{text}");
    }

    #[tokio::test]
    async fn logout_can_clear_a_single_account_key() {
        let root = TempDir::new().unwrap();
        let env = Env::for_test(root.path(), root.path());
        tern_config::save_api_key_for_provider(&env.config_dir, "deepseek", "sk-provider").unwrap();
        tern_config::upsert_account(
            &env.config_dir,
            tern_config::ProviderAccount {
                provider: "deepseek".into(),
                label: "Work".into(),
                api_key: "sk-work".into(),
                enabled: true,
                ..tern_config::ProviderAccount::default()
            },
        )
        .unwrap();
        tern_config::upsert_account(
            &env.config_dir,
            tern_config::ProviderAccount {
                provider: "deepseek".into(),
                label: "Home".into(),
                api_key: "sk-home".into(),
                enabled: true,
                ..tern_config::ProviderAccount::default()
            },
        )
        .unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run_logout(
                false,
                ProvidersLogoutArgs {
                    provider: "deepseek".into(),
                    account: Some("work".into()),
                },
                &env,
                &mut out,
                &mut err
            ),
            0
        );
        let store = load_account_store(&env.config_dir).unwrap();
        let work = store
            .accounts
            .iter()
            .find(|account| account.label == "Work")
            .unwrap();
        assert!(work.api_key.is_empty());
        let home = store
            .accounts
            .iter()
            .find(|account| account.label == "Home")
            .unwrap();
        assert_eq!(home.api_key, "sk-home");
        // The provider-wide key is untouched by an explicit account logout.
        assert_eq!(
            tern_config::load_api_key_for_provider(&env.config_dir, "deepseek").unwrap(),
            "sk-provider"
        );
    }

    #[tokio::test]
    async fn logout_without_an_account_clears_only_the_provider_key() {
        let root = TempDir::new().unwrap();
        let env = Env::for_test(root.path(), root.path());
        tern_config::save_api_key_for_provider(&env.config_dir, "deepseek", "sk-provider").unwrap();
        tern_config::upsert_account(
            &env.config_dir,
            tern_config::ProviderAccount {
                provider: "deepseek".into(),
                label: "Work".into(),
                api_key: "sk-work".into(),
                enabled: true,
                ..tern_config::ProviderAccount::default()
            },
        )
        .unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run_logout(
                false,
                ProvidersLogoutArgs {
                    provider: "deepseek".into(),
                    account: None,
                },
                &env,
                &mut out,
                &mut err
            ),
            0
        );
        // The provider-wide key is gone: deleting it again is a no-op and the
        // resolver falls back to the untouched account key.
        assert!(!tern_config::delete_api_key_for_provider(&env.config_dir, "deepseek").unwrap());
        assert_eq!(
            tern_config::load_api_key_for_provider(&env.config_dir, "deepseek").unwrap(),
            "sk-work"
        );
        let store = load_account_store(&env.config_dir).unwrap();
        assert_eq!(store.accounts[0].api_key, "sk-work");
    }
}
