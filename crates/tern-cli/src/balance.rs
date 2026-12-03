//! `tern balance` — query the provider's remaining credit.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use tern_config::FlagOverrides;
use tern_provider::{
    BalanceChecker, DeepSeekClient, ProviderError, balance::format_currency_amount,
};

use crate::Env;
use crate::cli::BalanceArgs;

/// Runs `tern balance`.
pub async fn run(
    args: BalanceArgs,
    env: &Env,
    flags: &FlagOverrides,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let config = match env.load_config(flags.clone()) {
        Ok(config) => config,
        Err(error) => {
            let _ = writeln!(err, "tern balance: {error}");
            return 1;
        }
    };

    // Balance checking is implemented by the OpenAI-compatible client.
    let client = DeepSeekClient::new_openai_compat(
        config.provider.clone(),
        config.base_url.clone(),
        config.api_key.clone(),
        std::iter::empty(),
    );

    let checker: Arc<dyn BalanceChecker> = Arc::new(client);
    let balance = match tokio::time::timeout(Duration::from_secs(12), checker.get_balance()).await {
        Ok(Ok(balance)) => balance,
        Ok(Err(ProviderError::BalanceUnsupported)) => {
            if args.json {
                let value = serde_json::json!({
                    "provider": config.provider,
                    "supported": false,
                    "note": "This provider does not expose a balance endpoint.",
                });
                if let Ok(text) = serde_json::to_string_pretty(&value) {
                    let _ = writeln!(out, "{text}");
                }
            } else {
                let _ = writeln!(
                    out,
                    "Provider {} does not expose a balance endpoint.",
                    config.provider
                );
            }
            return 0;
        }
        Ok(Err(error)) => {
            let _ = writeln!(err, "tern balance: {error}");
            return 1;
        }
        Err(_) => {
            let _ = writeln!(err, "tern balance: request timed out");
            return 1;
        }
    };

    if args.json {
        match serde_json::to_string_pretty(&balance) {
            Ok(text) => {
                let _ = writeln!(out, "{text}");
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern balance: encode JSON: {error}");
                1
            }
        }
    } else {
        let _ = writeln!(out, "Provider:  {}", balance.provider);
        let _ = writeln!(out, "Balance:   {}", balance.format_compact());
        if !balance.balances.is_empty() {
            for currency in &balance.balances {
                let _ = writeln!(
                    out,
                    "  {:<4}     {:.4} (granted {:.4} · topped up {:.4})",
                    currency.currency, currency.total, currency.granted, currency.topped_up
                );
            }
        } else {
            if balance.total > 0.0 {
                let _ = writeln!(out, "Total:     {:.4} {}", balance.total, balance.currency);
            }
            if balance.used > 0.0 {
                let _ = writeln!(
                    out,
                    "Used:      {} {}",
                    format_currency_amount(balance.used, &balance.currency),
                    balance.currency
                );
            }
            if balance.granted > 0.0 || balance.topped_up > 0.0 {
                let _ = writeln!(
                    out,
                    "Breakdown: granted {:.4} · topped up {:.4} {}",
                    balance.granted, balance.topped_up, balance.currency
                );
            }
        }
        if !balance.note.is_empty() {
            let _ = writeln!(out, "Note:      {}", balance.note);
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn local_providers_report_a_free_balance() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let env = Env::for_test(&work, root.path());
        let flags = FlagOverrides {
            provider: Some("ollama".into()),
            base_url: Some("http://localhost:11434/v1".into()),
            ..FlagOverrides::default()
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(BalanceArgs { json: true }, &env, &flags, &mut out, &mut err).await;
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["provider"], "ollama");
        assert_eq!(value["available"], true);
    }
}
