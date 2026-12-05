//! `tern accounts` — manage multiple API accounts per provider.
//!
//! Accounts live in `<configDir>/accounts.toml`. Each account may carry its own
//! API key and base URL so several keys for the same provider can be used
//! round-robin with automatic failover and cooldowns.

use std::collections::BTreeSet;
use std::io::{BufRead, Write};

use serde::Serialize;
use tern_config::{
    AccountStore, ProviderAccount, clear_account_cooldown, delete_api_key_for_provider,
    load_account_store, mask_api_key, remove_account, sanitize_api_key, set_active_account,
    set_auto_failover, slugify_account_id, upsert_account,
};

use crate::Env;
use crate::cli::{
    AccountsAddArgs, AccountsArgs, AccountsCommand, AccountsFailoverArgs, AccountsFailoverState,
    AccountsListArgs, AccountsLogoutArgs, AccountsRemoveArgs, AccountsResetCooldownArgs,
    AccountsUseArgs,
};
use crate::util::render_table;

/// One account entry rendered by `tern accounts list`.
#[derive(Debug, Clone, Serialize)]
pub struct AccountRow {
    pub provider: String,
    pub id: String,
    pub label: String,
    pub active: bool,
    pub priority: u32,
    pub enabled: bool,
    /// Masked API key (never the raw value), when one is stored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_until: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cooldown_reason: String,
    pub auto_failover: bool,
}

/// Runs `tern accounts [list|add|logout|use|failover|reset-cooldown|remove]`.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    args: AccountsArgs,
    env: &Env,
    provider_filter: Option<&str>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    input: &mut dyn BufRead,
    stdin_tty: bool,
) -> i32 {
    match args
        .command
        .unwrap_or(AccountsCommand::List(AccountsListArgs::default()))
    {
        AccountsCommand::List(list) => run_list(list, env, provider_filter, out, err).await,
        AccountsCommand::Add(add) => run_add(add, env, out, err, input, stdin_tty),
        AccountsCommand::Logout(logout) => run_logout(logout, env, out, err),
        AccountsCommand::Use(use_args) => run_use(use_args, env, out, err),
        AccountsCommand::Failover(failover) => run_failover(failover, env, out, err),
        AccountsCommand::ResetCooldown(reset) => run_reset_cooldown(reset, env, out, err),
        AccountsCommand::Remove(remove) => run_remove(remove, env, out, err),
    }
}

async fn run_list(
    args: AccountsListArgs,
    env: &Env,
    provider_filter: Option<&str>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let store = match load_account_store(&env.config_dir) {
        Ok(store) => store,
        Err(error) => {
            let _ = writeln!(err, "tern accounts: {error}");
            return 1;
        }
    };

    let providers = account_providers(&store, provider_filter);
    let mut rows = Vec::new();
    for provider in &providers {
        let active = store.active_account_id(provider);
        let auto = store.is_auto_failover(provider);
        for account in store.accounts_for(provider) {
            rows.push(AccountRow {
                provider: provider.clone(),
                id: account.id.clone(),
                label: account.label.clone(),
                active: active == Some(account.id.as_str()),
                priority: account.priority,
                enabled: account.enabled,
                api_key: (!account.api_key.is_empty()).then(|| mask_api_key(&account.api_key)),
                cooldown_until: account.cooldown_until.clone(),
                cooldown_reason: account.cooldown_reason.clone(),
                auto_failover: auto,
            });
        }
    }

    if args.json {
        return write_json(&rows, out, err);
    }

    let mut text = String::from("tern accounts\n");
    if providers.is_empty() {
        text.push_str("\nNo accounts configured.\n");
    }
    for provider in &providers {
        let provider_rows = rows
            .iter()
            .filter(|row| &row.provider == provider)
            .collect::<Vec<_>>();
        text.push_str(&format!(
            "\n{} (auto-failover: {})\n",
            provider,
            auto_failover_label(provider_rows.first().map(|row| row.auto_failover))
        ));
        text.push_str(&render_table(
            &[
                "ACTIVE", "ACCOUNT", "LABEL", "PRIORITY", "KEY", "COOLDOWN", "ENABLED",
            ],
            &provider_rows
                .iter()
                .map(|row| {
                    vec![
                        if row.active { "*" } else { "" }.to_string(),
                        row.id.clone(),
                        row.label.clone(),
                        row.priority.to_string(),
                        row.api_key.clone().unwrap_or_else(|| "-".to_string()),
                        cooldown_label(row),
                        if row.enabled { "yes" } else { "no" }.to_string(),
                    ]
                })
                .collect::<Vec<_>>(),
        ));
    }
    text.push_str(
        "\nAdd: tern accounts add <provider> <label> --api-key <key>   |   Activate: tern accounts use <provider> <account>\n",
    );
    text.push_str(
        "Log out: tern accounts logout <provider> [account]   |   Toggle failover: tern accounts failover <provider> on|off\n",
    );
    if let Err(error) = out.write_all(text.as_bytes()) {
        let _ = writeln!(err, "tern accounts: write output: {error}");
        return 1;
    }
    0
}

fn account_providers(store: &AccountStore, filter: Option<&str>) -> Vec<String> {
    let filter = filter.map(|value| value.trim().to_ascii_lowercase());
    store
        .accounts
        .iter()
        .map(|account| account.provider.trim().to_ascii_lowercase())
        .filter(|provider| {
            filter
                .as_deref()
                .map(|filter| provider == filter)
                .unwrap_or(true)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn auto_failover_label(enabled: Option<bool>) -> &'static str {
    match enabled {
        Some(true) => "on",
        Some(false) => "off",
        None => "?",
    }
}

fn cooldown_label(row: &AccountRow) -> String {
    match &row.cooldown_until {
        Some(until) => {
            if row.cooldown_reason.is_empty() {
                until.clone()
            } else {
                format!("{until} ({})", row.cooldown_reason)
            }
        }
        None => "-".to_string(),
    }
}

fn run_add(
    args: AccountsAddArgs,
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
    input: &mut dyn BufRead,
    stdin_tty: bool,
) -> i32 {
    let provider = args.provider.trim().to_ascii_lowercase();
    if provider.is_empty() {
        let _ = writeln!(err, "tern accounts: provider name must not be empty");
        return 2;
    }
    if args.label.trim().is_empty() {
        let _ = writeln!(err, "tern accounts: account label must not be empty");
        return 2;
    }

    let id = slugify_account_id(&args.label);
    let base_url = args.base_url.unwrap_or_default().trim().to_string();

    // Local providers run without authentication, so an account there is just
    // a stored base URL / label pair.
    let needs_key = tern_config::lookup_provider(&provider)
        .map(|preset| preset.requires_key)
        .unwrap_or(true)
        && !crate::provider_factory::is_loopback_base_url(&base_url);

    let key = match args.api_key {
        Some(key) => sanitize_api_key(&key),
        None if !needs_key => String::new(),
        None => {
            if stdin_tty {
                let _ = writeln!(
                    err,
                    "tern accounts: no --api-key given; pass `--api-key <key>` or pipe it on stdin"
                );
                return 1;
            }
            let mut line = String::new();
            if let Err(error) = std::io::Read::read_to_string(input, &mut line) {
                let _ = writeln!(err, "tern accounts: read API key: {error}");
                return 1;
            }
            sanitize_api_key(&line)
        }
    };
    if key.is_empty() && needs_key {
        let _ = writeln!(err, "tern accounts: API key must not be empty");
        return 1;
    }

    let account = ProviderAccount {
        id: id.clone(),
        provider: provider.clone(),
        label: args.label.trim().to_string(),
        api_key: key.clone(),
        base_url,
        enabled: true,
        ..ProviderAccount::default()
    };
    if let Err(error) = upsert_account(&env.config_dir, account) {
        let _ = writeln!(err, "tern accounts: {error}");
        return 1;
    }
    if key.is_empty() {
        let _ = writeln!(
            out,
            "Added {provider} account `{id}` (no API key required)."
        );
    } else {
        let _ = writeln!(
            out,
            "Added {provider} account `{id}` (API key: {}).",
            mask_api_key(&key)
        );
    }
    let _ = writeln!(
        out,
        "\nSelect it with `tern accounts use {provider} {id}` or fail over automatically with `tern accounts failover {provider} on`."
    );
    0
}

fn run_logout(
    args: AccountsLogoutArgs,
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let provider = args.provider.trim().to_ascii_lowercase();
    let account = match resolve_account(env, &provider, args.account.as_deref()) {
        Ok(account) => account,
        Err(message) => {
            let _ = writeln!(err, "tern accounts: {message}");
            return 1;
        }
    };
    let id = account.id.clone();

    let mut cleared = account.clone();
    cleared.api_key.clear();
    if let Err(error) = upsert_account(&env.config_dir, cleared) {
        let _ = writeln!(err, "tern accounts: clear account key: {error}");
        return 1;
    }
    let removed = match delete_api_key_for_provider(&env.config_dir, &provider) {
        Ok(removed) => removed,
        Err(error) => {
            let _ = writeln!(err, "tern accounts: {error}");
            return 1;
        }
    };
    let mut message = if removed {
        format!("Cleared the stored API key for {provider}/{id} and the provider default.")
    } else {
        format!("Cleared the stored API key for {provider}/{id}.")
    };
    message.push_str(&format!(
        "\nNext: `tern accounts add {provider} <label> --api-key <key>` or `tern auth login --provider {provider}`."
    ));

    if args.json {
        let payload = serde_json::json!({
            "provider": provider,
            "account": id,
            "logged_out": true,
            "message": message,
        });
        return write_json(&payload, out, err);
    }
    let _ = writeln!(out, "{message}");
    0
}

fn run_use(args: AccountsUseArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let provider = args.provider.trim().to_ascii_lowercase();
    let id = slugify_account_id(&args.account);
    match set_active_account(&env.config_dir, &provider, &id) {
        Ok(_) => {
            let _ = writeln!(out, "Active {provider} account: `{id}`.");
            0
        }
        Err(error) => {
            let _ = writeln!(err, "tern accounts: {error}");
            1
        }
    }
}

fn run_failover(
    args: AccountsFailoverArgs,
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let provider = args.provider.trim().to_ascii_lowercase();
    let enabled = args.state == AccountsFailoverState::On;
    match set_auto_failover(&env.config_dir, &provider, enabled) {
        Ok(_) => {
            let _ = writeln!(
                out,
                "Auto-failover for {provider}: {}.",
                if enabled { "on" } else { "off" }
            );
            0
        }
        Err(error) => {
            let _ = writeln!(err, "tern accounts: {error}");
            1
        }
    }
}

fn run_reset_cooldown(
    args: AccountsResetCooldownArgs,
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let provider = args.provider.trim().to_ascii_lowercase();
    let id = slugify_account_id(&args.account);
    match clear_account_cooldown(&env.config_dir, &provider, &id) {
        Ok(_) => {
            let _ = writeln!(out, "Cleared the cooldown for {provider}/{id}.");
            0
        }
        Err(error) => {
            let _ = writeln!(err, "tern accounts: {error}");
            1
        }
    }
}

fn run_remove(
    args: AccountsRemoveArgs,
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let provider = args.provider.trim().to_ascii_lowercase();
    let id = slugify_account_id(&args.account);

    match remove_account(&env.config_dir, &provider, &id) {
        Ok(true) => {}
        Ok(false) => {
            let _ = writeln!(
                err,
                "tern accounts: unknown account {id} for provider {provider}"
            );
            return 1;
        }
        Err(error) => {
            let _ = writeln!(err, "tern accounts: {error}");
            return 1;
        }
    }

    let _ = writeln!(out, "Removed {provider} account `{id}`.");
    0
}

fn resolve_account(
    env: &Env,
    provider: &str,
    requested: Option<&str>,
) -> Result<ProviderAccount, String> {
    let store = load_account_store(&env.config_dir).map_err(|error| error.to_string())?;
    let accounts = store.accounts_for(provider);
    if accounts.is_empty() {
        return Err(format!("no {provider} accounts are configured"));
    }
    match requested {
        Some(raw) => {
            let id = slugify_account_id(raw);
            accounts
                .into_iter()
                .find(|account| account.id == id || account.label.eq_ignore_ascii_case(raw.trim()))
                .cloned()
                .ok_or_else(|| format!("unknown account {id} for provider {provider}"))
        }
        None => {
            let active = store.active_account_id(provider);
            accounts
                .iter()
                .copied()
                .find(|account| Some(account.id.as_str()) == active)
                .or_else(|| accounts.first().copied())
                .cloned()
                .ok_or_else(|| format!("no {provider} accounts are configured"))
        }
    }
}

fn write_json<T: Serialize>(value: &T, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match serde_json::to_string_pretty(value) {
        Ok(text) => {
            if let Err(error) = writeln!(out, "{text}") {
                let _ = writeln!(err, "tern accounts: write output: {error}");
                return 1;
            }
            0
        }
        Err(error) => {
            let _ = writeln!(err, "tern accounts: encode JSON: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tempfile::TempDir;

    fn env(root: &TempDir) -> Env {
        Env::for_test(root.path().join("work"), root.path())
    }

    fn add_args(provider: &str, label: &str) -> AccountsAddArgs {
        AccountsAddArgs {
            provider: provider.into(),
            label: label.into(),
            api_key: None,
            base_url: None,
        }
    }

    async fn run_command(
        command: AccountsCommand,
        env: &Env,
        filter: Option<&str>,
        stdin: &str,
        stdin_tty: bool,
    ) -> (i32, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input = Cursor::new(stdin.as_bytes());
        let code = run(
            AccountsArgs {
                command: Some(command),
            },
            env,
            filter,
            &mut out,
            &mut err,
            &mut input,
            stdin_tty,
        )
        .await;
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[tokio::test]
    async fn add_local_account_skips_the_key() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let (code, out, err) = run_command(
            AccountsCommand::Add(add_args("ollama", "Local GPU")),
            &env,
            None,
            "",
            true,
        )
        .await;
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("no API key required"), "{out}");

        let store = load_account_store(&env.config_dir).unwrap();
        assert_eq!(store.accounts.len(), 1);
        assert_eq!(store.accounts[0].provider, "ollama");
        assert_eq!(store.accounts[0].id, "local-gpu");
        assert_eq!(store.active_account_id("ollama"), Some("local-gpu"));
    }

    #[tokio::test]
    async fn add_api_account_reads_a_piped_key_and_masks_it() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let (code, out, err) = run_command(
            AccountsCommand::Add(add_args("deepseek", "Personal")),
            &env,
            None,
            "sk-super-secret-value\n",
            false,
        )
        .await;
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("••••alue"), "{out}");
        assert!(!out.contains("sk-super-secret-value"), "{out}");

        let store = load_account_store(&env.config_dir).unwrap();
        assert_eq!(store.accounts[0].api_key, "sk-super-secret-value");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(tern_config::accounts_path(&env.config_dir))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn add_api_account_requires_a_key() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let (code, _, err) = run_command(
            AccountsCommand::Add(add_args("deepseek", "Personal")),
            &env,
            None,
            "",
            true,
        )
        .await;
        assert_eq!(code, 1);
        assert!(err.contains("--api-key"), "{err}");
    }

    #[tokio::test]
    async fn list_never_leaks_raw_api_keys() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let mut with_key = add_args("deepseek", "Personal");
        with_key.api_key = Some("sk-live-very-secret".into());
        let (code, _, err) =
            run_command(AccountsCommand::Add(with_key), &env, None, "", true).await;
        assert_eq!(code, 0, "{err}");
        run_command(
            AccountsCommand::Add(add_args("openrouter", "Work")),
            &env,
            None,
            "sk-or-secret\n",
            false,
        )
        .await;

        let (code, text, err) = run_command(
            AccountsCommand::List(AccountsListArgs::default()),
            &env,
            None,
            "",
            true,
        )
        .await;
        assert_eq!(code, 0, "{err}");
        assert!(!text.contains("sk-live-very-secret"), "{text}");
        assert!(text.contains("••••cret"), "{text}");
        assert!(text.contains("deepseek"), "{text}");
        assert!(text.contains("openrouter"), "{text}");
        assert!(text.contains("auto-failover: on"), "{text}");
        assert!(text.contains('*'), "{text}");

        let (code, json, err) = run_command(
            AccountsCommand::List(AccountsListArgs { json: true }),
            &env,
            None,
            "",
            true,
        )
        .await;
        assert_eq!(code, 0, "{err}");
        assert!(!json.contains("sk-live-very-secret"), "{json}");
        let rows: serde_json::Value = serde_json::from_str(&json).unwrap();
        let rows = rows.as_array().unwrap();
        assert!(rows.iter().any(|row| row["provider"] == "deepseek"));
        assert!(rows.iter().any(|row| row["provider"] == "openrouter"));

        let (_, filtered, _) = run_command(
            AccountsCommand::List(AccountsListArgs::default()),
            &env,
            Some("deepseek"),
            "",
            true,
        )
        .await;
        assert!(filtered.contains("deepseek"));
        assert!(!filtered.contains("openrouter"), "{filtered}");
    }

    #[tokio::test]
    async fn use_switches_the_active_account() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        for label in ["One", "Two"] {
            run_command(
                AccountsCommand::Add(add_args("deepseek", label)),
                &env,
                None,
                "sk-test\n",
                false,
            )
            .await;
        }
        let (code, out, err) = run_command(
            AccountsCommand::Use(AccountsUseArgs {
                provider: "deepseek".into(),
                account: "Two".into(),
            }),
            &env,
            None,
            "",
            true,
        )
        .await;
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("two"), "{out}");
        assert_eq!(
            load_account_store(&env.config_dir)
                .unwrap()
                .active_account_id("deepseek"),
            Some("two")
        );
    }

    #[tokio::test]
    async fn failover_toggle_persists() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let (code, out, _) = run_command(
            AccountsCommand::Failover(AccountsFailoverArgs {
                provider: "deepseek".into(),
                state: AccountsFailoverState::Off,
            }),
            &env,
            None,
            "",
            true,
        )
        .await;
        assert_eq!(code, 0);
        assert!(out.contains("off"));
        assert!(
            !load_account_store(&env.config_dir)
                .unwrap()
                .is_auto_failover("deepseek")
        );
    }

    #[tokio::test]
    async fn reset_cooldown_clears_the_account() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let mut args = add_args("deepseek", "Personal");
        args.api_key = Some("sk-test".into());
        run_command(AccountsCommand::Add(args), &env, None, "", true).await;
        tern_config::mark_account_cooldown(
            &env.config_dir,
            "deepseek",
            "personal",
            "2030-01-01T00:00:00Z",
            "quota",
        )
        .unwrap();

        let (code, out, err) = run_command(
            AccountsCommand::ResetCooldown(AccountsResetCooldownArgs {
                provider: "deepseek".into(),
                account: "personal".into(),
            }),
            &env,
            None,
            "",
            true,
        )
        .await;
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("cooldown"));
        let store = load_account_store(&env.config_dir).unwrap();
        assert!(store.accounts[0].cooldown_until.is_none());
    }

    #[tokio::test]
    async fn logout_clears_an_api_account_key() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        let mut args = add_args("deepseek", "Personal");
        args.api_key = Some("sk-secret".into());
        run_command(AccountsCommand::Add(args), &env, None, "", true).await;

        let (code, out, err) = run_command(
            AccountsCommand::Logout(AccountsLogoutArgs {
                provider: "deepseek".into(),
                account: None,
                json: false,
            }),
            &env,
            None,
            "",
            true,
        )
        .await;
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("Cleared"), "{out}");
        let store = load_account_store(&env.config_dir).unwrap();
        assert!(store.accounts[0].api_key.is_empty());
    }

    #[tokio::test]
    async fn remove_deletes_the_account() {
        let root = TempDir::new().unwrap();
        let env = env(&root);
        run_command(
            AccountsCommand::Add(add_args("deepseek", "Work")),
            &env,
            None,
            "sk-work\n",
            false,
        )
        .await;

        let (code, out, err) = run_command(
            AccountsCommand::Remove(AccountsRemoveArgs {
                provider: "deepseek".into(),
                account: "work".into(),
            }),
            &env,
            None,
            "",
            true,
        )
        .await;
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("Removed"), "{out}");
        assert!(
            load_account_store(&env.config_dir)
                .unwrap()
                .accounts
                .is_empty()
        );
    }
}
