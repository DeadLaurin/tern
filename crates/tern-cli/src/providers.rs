//! `tern providers` — list built-in provider presets and key status.

use std::io::Write;

use serde::Serialize;
use tern_config::{Config, builtin_providers, load_api_key_for_provider};

use crate::Env;
use crate::cli::ProvidersArgs;
use crate::util::{or_dash, render_table};

/// One provider row.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct ProviderRow {
    /// Stable preset identifier.
    pub name: &'static str,
    /// Human-readable name.
    pub display_name: &'static str,
    /// Canonical OpenAI-compatible base URL.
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
}

/// Collects the provider rows for `config_dir`.
pub fn rows(config_dir: &std::path::Path, config: Option<&Config>) -> Vec<ProviderRow> {
    builtin_providers()
        .iter()
        .map(|preset| {
            let local = !preset.requires_key
                || config
                    .map(|config| {
                        crate::provider_factory::is_loopback_base_url(&config.base_url)
                            && config.provider.eq_ignore_ascii_case(preset.name)
                    })
                    .unwrap_or(false);
            let status = if local {
                "[local]".to_string()
            } else {
                match load_api_key_for_provider(config_dir, preset.name) {
                    Ok(key) if !key.trim().is_empty() => "[set]".to_string(),
                    _ => "[not set]".to_string(),
                }
            };
            ProviderRow {
                name: preset.name,
                display_name: preset.display_name,
                base_url: preset.base_url,
                env_var: preset.env_var,
                default_model: preset.default_model,
                key_status: status,
                data_notice: preset.data_notice,
            }
        })
        .collect()
}

/// Runs `tern providers`.
pub fn run(args: ProvidersArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let config = env.load_config(Default::default()).ok();
    let rows = rows(&env.config_dir, config.as_ref());

    if args.json {
        match serde_json::to_string_pretty(&rows) {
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
    } else {
        let table_rows = rows
            .iter()
            .map(|row| {
                vec![
                    row.name.to_string(),
                    row.key_status.clone(),
                    or_dash(row.env_var).to_string(),
                    row.default_model.to_string(),
                    row.base_url.to_string(),
                ]
            })
            .collect::<Vec<_>>();
        let table = render_table(
            &["PROVIDER", "KEY", "ENV VAR", "DEFAULT MODEL", "BASE URL"],
            &table_rows,
        );
        if let Err(error) = out.write_all(table.as_bytes()) {
            let _ = writeln!(err, "tern providers: write output: {error}");
            return 1;
        }
        let _ = writeln!(
            out,
            "\nNote: Free tiers (Google Gemini AI Studio, OpenRouter ':free' models) may log prompts/outputs for provider training — do not send secrets or private code."
        );
        let _ = writeln!(
            out,
            "Check remaining balance: tern balance   |   Switch provider: tern --provider <name>"
        );
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn lists_every_preset_and_marks_local_providers() {
        let root = TempDir::new().unwrap();
        let env = Env::for_test(root.path(), root.path());
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(ProvidersArgs { json: true }, &env, &mut out, &mut err),
            0
        );
        let rows: serde_json::Value = serde_json::from_slice(&out).unwrap();
        let rows = rows.as_array().unwrap();
        assert!(rows.len() >= 8);
        let deepseek = rows.iter().find(|row| row["name"] == "deepseek").unwrap();
        assert_eq!(deepseek["key_status"], "[not set]");
        let ollama = rows.iter().find(|row| row["name"] == "ollama").unwrap();
        assert_eq!(ollama["key_status"], "[local]");
    }

    #[test]
    fn text_output_has_a_header_and_note() {
        let root = TempDir::new().unwrap();
        let env = Env::for_test(root.path(), root.path());
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(ProvidersArgs { json: false }, &env, &mut out, &mut err),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("PROVIDER"));
        assert!(text.contains("deepseek"));
        assert!(text.contains("tern balance"));
    }
}
