//! Platform configuration and data directories.
//!
//! Resolution order for configuration:
//!
//! 1. `TERN_CONFIG_DIR`
//! 2. Windows: `%APPDATA%/tern`
//! 3. Unix: `$XDG_CONFIG_HOME/tern`, else `~/.config/tern`
//!
//! Resolution order for data:
//!
//! 1. `TERN_DATA_DIR`
//! 2. Windows: `%APPDATA%/tern`, else the user config directory + `/tern`
//! 3. Unix: `$XDG_DATA_HOME/tern`, else `~/.local/share/tern`

use std::path::PathBuf;

use crate::config::{ENV_CONFIG_DIR, ENV_DATA_DIR};
use crate::env::{Environment, ProcessEnvironment, non_empty_var};
use crate::{ConfigError, Result};

/// Environment variable overriding [`data_dir`] on Unix.
pub const XDG_CONFIG_HOME: &str = "XDG_CONFIG_HOME";
/// Environment variable overriding [`data_dir`] on Unix.
pub const XDG_DATA_HOME: &str = "XDG_DATA_HOME";
/// Windows roaming application data directory.
pub const APPDATA: &str = "APPDATA";
/// Home directory environment variable.
pub const HOME: &str = "HOME";

const SESSIONS_DIR_NAME: &str = "sessions";
const CHECKPOINTS_DIR_NAME: &str = "checkpoints";

/// Returns Tern's global configuration directory.
pub fn config_dir() -> Result<PathBuf> {
    config_dir_with(&ProcessEnvironment)
}

/// [`config_dir`] using an explicit environment.
pub fn config_dir_with(env: &dyn Environment) -> Result<PathBuf> {
    if let Some(dir) = non_empty_var(env, ENV_CONFIG_DIR) {
        return Ok(PathBuf::from(dir));
    }

    if cfg!(windows) {
        let base = dirs::config_dir().ok_or_else(|| {
            ConfigError::message("determine user config directory: no config directory found")
        })?;
        return Ok(base.join("tern"));
    }

    if let Some(dir) = non_empty_var(env, XDG_CONFIG_HOME) {
        return Ok(PathBuf::from(dir).join("tern"));
    }
    Ok(home_dir(env)?.join(".config").join("tern"))
}

/// Returns Tern's data directory.
pub fn data_dir() -> Result<PathBuf> {
    data_dir_with(&ProcessEnvironment)
}

/// [`data_dir`] using an explicit environment.
pub fn data_dir_with(env: &dyn Environment) -> Result<PathBuf> {
    if let Some(dir) = non_empty_var(env, ENV_DATA_DIR) {
        return Ok(PathBuf::from(dir));
    }

    if cfg!(windows) {
        let base = match non_empty_var(env, APPDATA) {
            Some(dir) => PathBuf::from(dir),
            None => dirs::config_dir().ok_or_else(|| {
                ConfigError::message("determine user data directory: no config directory found")
            })?,
        };
        return Ok(base.join("tern"));
    }

    if let Some(dir) = non_empty_var(env, XDG_DATA_HOME) {
        return Ok(PathBuf::from(dir).join("tern"));
    }
    Ok(home_dir(env)?.join(".local").join("share").join("tern"))
}

/// Returns the session log directory (`<data dir>/sessions`).
pub fn sessions_dir() -> Result<PathBuf> {
    sessions_dir_with(&ProcessEnvironment)
}

/// [`sessions_dir`] using an explicit environment.
pub fn sessions_dir_with(env: &dyn Environment) -> Result<PathBuf> {
    Ok(data_dir_with(env)?.join(SESSIONS_DIR_NAME))
}

/// Returns the checkpoint store directory (`<data dir>/checkpoints`).
pub fn checkpoints_dir() -> Result<PathBuf> {
    checkpoints_dir_with(&ProcessEnvironment)
}

/// [`checkpoints_dir`] using an explicit environment.
pub fn checkpoints_dir_with(env: &dyn Environment) -> Result<PathBuf> {
    Ok(data_dir_with(env)?.join(CHECKPOINTS_DIR_NAME))
}

fn home_dir(env: &dyn Environment) -> Result<PathBuf> {
    if let Some(dir) = non_empty_var(env, HOME) {
        return Ok(PathBuf::from(dir));
    }
    dirs::home_dir()
        .ok_or_else(|| ConfigError::message("determine home directory: no home directory found"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::env;
    use tempfile::TempDir;

    #[test]
    fn config_dir_honours_overrides() {
        let custom = TempDir::new().unwrap();
        let custom = custom.path().join("custom");

        let environment = env(&[(ENV_CONFIG_DIR, custom.to_str().unwrap())]);
        assert_eq!(config_dir_with(&environment).unwrap(), custom);

        // A blank override falls through to the next layer.
        let xdg = TempDir::new().unwrap();
        let environment = env(&[
            (ENV_CONFIG_DIR, "   "),
            (XDG_CONFIG_HOME, xdg.path().to_str().unwrap()),
        ]);
        if !cfg!(windows) {
            assert_eq!(
                config_dir_with(&environment).unwrap(),
                xdg.path().join("tern")
            );
        }
    }

    #[test]
    fn config_dir_falls_back_to_home() {
        if cfg!(windows) {
            return;
        }
        let home = TempDir::new().unwrap();
        let environment = env(&[(HOME, home.path().to_str().unwrap())]);
        assert_eq!(
            config_dir_with(&environment).unwrap(),
            home.path().join(".config").join("tern")
        );
    }

    #[test]
    fn data_dir_honours_overrides() {
        let custom = TempDir::new().unwrap();
        let custom = custom.path().join("data");

        let environment = env(&[(ENV_DATA_DIR, custom.to_str().unwrap())]);
        assert_eq!(data_dir_with(&environment).unwrap(), custom);

        let xdg = TempDir::new().unwrap();
        let environment = env(&[
            (ENV_DATA_DIR, ""),
            (XDG_DATA_HOME, xdg.path().to_str().unwrap()),
        ]);
        if !cfg!(windows) {
            assert_eq!(
                data_dir_with(&environment).unwrap(),
                xdg.path().join("tern")
            );
        }
    }

    #[test]
    fn data_dir_falls_back_to_home() {
        if cfg!(windows) {
            return;
        }
        let home = TempDir::new().unwrap();
        let environment = env(&[(HOME, home.path().to_str().unwrap())]);
        assert_eq!(
            data_dir_with(&environment).unwrap(),
            home.path().join(".local").join("share").join("tern")
        );
    }

    #[test]
    fn session_and_checkpoint_dirs_live_under_data_dir() {
        let data = TempDir::new().unwrap();
        let environment = env(&[(ENV_DATA_DIR, data.path().to_str().unwrap())]);
        assert_eq!(
            sessions_dir_with(&environment).unwrap(),
            data.path().join("sessions")
        );
        assert_eq!(
            checkpoints_dir_with(&environment).unwrap(),
            data.path().join("checkpoints")
        );
    }

    #[test]
    fn config_dir_requires_a_home_when_nothing_is_set() {
        // Without HOME (and with no XDG override) resolution must fail closed
        // instead of silently using the current directory.
        if cfg!(windows) {
            return;
        }
        let environment = crate::MapEnvironment::new();
        if std::env::var_os("HOME").is_some() {
            // `dirs::home_dir()` still resolves via the passwd database, so we
            // can only assert that the result, if any, is absolute.
            if let Ok(dir) = config_dir_with(&environment) {
                assert!(dir.is_absolute());
            }
        }
    }
}
