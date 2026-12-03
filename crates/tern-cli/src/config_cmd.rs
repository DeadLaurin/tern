//! `tern config` — render the effective, secret-free configuration.

use std::io::Write;

use tern_config::FlagOverrides;

use crate::Env;

/// Prints the effective TOML configuration with the API key redacted.
pub fn run(env: &Env, flags: &FlagOverrides, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let config = match env.load_config(flags.clone()) {
        Ok(config) => config,
        Err(error) => {
            let _ = writeln!(err, "tern config: {error}");
            return 1;
        }
    };
    if let Err(error) = out.write_all(config.format_effective().as_bytes()) {
        let _ = writeln!(err, "tern config: write output: {error}");
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn redacts_the_api_key_and_merges_flags() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(root.path().join("config")).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(
            root.path().join("config").join("config.toml"),
            "permission_mode = \"auto-edit\"\n",
        )
        .unwrap();
        let env = Env::for_test(&work, root.path());
        let flags = FlagOverrides {
            model: Some("deepseek-v4-pro".into()),
            ..FlagOverrides::default()
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(run(&env, &flags, &mut out, &mut err), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("permission_mode = \"auto-edit\""), "{text}");
        assert!(text.contains("model = \"deepseek-v4-pro\""), "{text}");
        assert!(text.contains("api_key = \"[not set]\""), "{text}");
        assert!(err.is_empty());
    }
}
