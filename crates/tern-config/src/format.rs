//! Human-readable rendering of the effective configuration.

use crate::Config;

/// Renders the effective configuration as TOML.
///
/// The API key is redacted to `"[set]"` or `"[not set]"` and can never leak
/// through this function.
pub fn format_effective(config: &Config) -> String {
    let marker = if config.api_key.trim().is_empty() {
        "[not set]"
    } else {
        "[set]"
    };
    let header = format!("api_key = \"{marker}\"\n");

    match toml::to_string(config) {
        Ok(body) => format!("{header}{body}"),
        // Encoding the config should be infallible; keep the output useful and
        // secret-free even if a future field breaks encoding.
        Err(_) => header,
    }
}

impl Config {
    /// See [`format_effective`].
    pub fn format_effective(&self) -> String {
        format_effective(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_a_set_api_key() {
        let config = Config {
            api_key: "sk-super-secret-value".to_string(),
            ..Config::default()
        };

        let out = config.format_effective();
        assert!(!out.contains("sk-super-secret-value"), "{out}");
        assert!(out.contains("api_key = \"[set]\""), "{out}");
        assert!(out.contains("model = \"deepseek-flash\""), "{out}");
        assert!(out.contains("[pricing.deepseek-flash]"), "{out}");
    }

    #[test]
    fn redacts_an_unset_api_key() {
        let config = Config::default();
        let out = config.format_effective();
        assert!(out.contains("api_key = \"[not set]\""), "{out}");
        assert!(!out.contains("sk-"), "{out}");
    }

    #[test]
    fn output_is_valid_toml_and_round_trips() {
        let config = Config {
            api_key: "sk-do-not-leak".to_string(),
            ..Config::default()
        };
        let out = config.format_effective();

        let parsed: Config = toml::from_str(&out).unwrap_or_else(|err| {
            panic!("effective config is not valid TOML: {err}\n{out}");
        });
        assert_eq!(parsed.model, config.model);
        assert_eq!(parsed.max_steps, config.max_steps);
        assert_eq!(parsed.pricing, config.pricing);
        // The key is never part of the parsed document.
        assert_eq!(parsed.api_key, "");

        assert_eq!(format_effective(&config), config.format_effective());
    }

    #[test]
    fn debug_output_never_contains_the_api_key() {
        let config = Config {
            api_key: "sk-debug-secret".to_string(),
            ..Config::default()
        };
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("sk-debug-secret"), "{rendered}");
        assert!(rendered.contains("\"[set]\""), "{rendered}");

        let unset = format!("{:?}", Config::default());
        assert!(unset.contains("\"[not set]\""), "{unset}");
    }

    #[test]
    fn serialization_never_contains_the_api_key() {
        let config = Config {
            api_key: "sk-must-not-serialize".to_string(),
            ..Config::default()
        };
        let data = toml::to_string(&config).unwrap();
        assert!(!data.contains("sk-must-not-serialize"), "{data}");
        assert!(!data.contains("api_key"), "{data}");
    }
}
