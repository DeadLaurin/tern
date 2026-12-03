//! `tern uninstall` — remove the binary and optionally tern-owned data.
//!
//! `--purge` is destructive, so every directory is validated first. A
//! misconfigured `TERN_CONFIG_DIR`/`TERN_DATA_DIR` must never be able to wipe a
//! home directory, a system directory or the current workspace.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use crate::Env;
use crate::cli::UninstallArgs;

/// One path the uninstall command will act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Absolute path.
    pub path: PathBuf,
    /// `binary`, `symlink`, `config` or `sessions`.
    pub kind: &'static str,
}

/// Options for [`perform`].
pub struct UninstallOptions<'a> {
    /// Skip the confirmation prompt.
    pub yes: bool,
    /// Also remove config and data directories.
    pub purge: bool,
    /// Show what would be removed without deleting anything.
    pub dry_run: bool,
    /// Overrides the running binary path.
    pub executable: Option<PathBuf>,
    /// Config directory.
    pub config_dir: PathBuf,
    /// Data directory.
    pub data_dir: PathBuf,
    /// Confirmation input.
    pub input: &'a mut dyn BufRead,
    /// Normal output.
    pub out: &'a mut dyn Write,
    /// Error output.
    pub err: &'a mut dyn Write,
    /// Whether stdin is a terminal.
    pub stdin_tty: bool,
}

/// Runs `tern uninstall`.
pub fn run(
    args: UninstallArgs,
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
    input: &mut dyn BufRead,
    stdin_tty: bool,
) -> i32 {
    let executable = std::env::current_exe().ok();
    let mut options = UninstallOptions {
        yes: args.yes,
        purge: args.purges(),
        dry_run: args.dry_run,
        executable,
        config_dir: env.config_dir.clone(),
        data_dir: env.data_dir.clone(),
        input,
        out,
        err,
        stdin_tty,
    };
    match perform(&mut options) {
        Ok(()) => 0,
        Err(error) => {
            let _ = writeln!(options.err, "tern uninstall: {error}");
            1
        }
    }
}

/// Performs an uninstall; returns an error instead of exiting.
pub fn perform(options: &mut UninstallOptions<'_>) -> anyhow::Result<()> {
    let targets = collect_targets(
        options.executable.as_deref(),
        options.purge,
        &options.config_dir,
        &options.data_dir,
    )?;

    writeln!(options.out, "tern uninstall will remove:")?;
    if targets.is_empty() {
        writeln!(options.out, "  (nothing found)")?;
    }
    for target in &targets {
        writeln!(options.out, "  {} ({})", target.path.display(), target.kind)?;
    }

    if options.dry_run {
        writeln!(options.out)?;
        writeln!(options.out, "Dry run: no changes were made.")?;
        return Ok(());
    }

    if !options.yes {
        if !options.stdin_tty {
            anyhow::bail!("refusing to uninstall without confirmation; re-run with --yes (or -y)");
        }
        write!(options.out, "Uninstall tern? [y/N]: ")?;
        options.out.flush()?;
        let mut line = String::new();
        options.input.read_line(&mut line)?;
        let answer = line.trim().to_ascii_lowercase();
        if answer != "y" && answer != "yes" {
            writeln!(options.out, "Uninstall cancelled.")?;
            return Ok(());
        }
    }

    for target in &targets {
        if matches!(target.kind, "config" | "sessions") {
            std::fs::remove_dir_all(&target.path).or_else(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(error)
                }
            })?;
        } else {
            remove_binary(&target.path)?;
        }
        writeln!(options.out, "Removed {}", target.path.display())?;
    }

    if !options.purge {
        writeln!(options.out)?;
        writeln!(
            options.out,
            "Config and sessions were kept so nothing is lost unexpectedly:"
        )?;
        writeln!(options.out, "  config:   {}", options.config_dir.display())?;
        writeln!(options.out, "  sessions: {}", options.data_dir.display())?;
        writeln!(
            options.out,
            "Run 'tern uninstall --purge' to remove them too."
        )?;
    }
    Ok(())
}

fn remove_binary(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) if cfg!(windows) => {
            let backup = path.with_extension("old");
            let _ = std::fs::remove_file(&backup);
            std::fs::rename(path, &backup)?;
            anyhow::bail!(
                "renamed the running binary to {}; it can be deleted after tern exits: {error}",
                backup.display()
            );
        }
        Err(error) => Err(anyhow::anyhow!("remove {}: {error}", path.display())),
    }
}

/// Collects the paths to remove.
pub fn collect_targets(
    executable: Option<&Path>,
    purge: bool,
    config_dir: &Path,
    data_dir: &Path,
) -> anyhow::Result<Vec<Target>> {
    let executable = match executable {
        Some(path) => path.to_path_buf(),
        None => std::env::current_exe()
            .map_err(|error| anyhow::anyhow!("locate current executable: {error}"))?,
    };
    let executable = tern_safepath::clean_path(&executable);
    let resolved = std::fs::canonicalize(&executable).unwrap_or_else(|_| executable.clone());

    let mut targets = Vec::new();
    let mut seen = Vec::new();
    let is_symlink = std::fs::symlink_metadata(&executable)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false);
    if is_symlink {
        push_target(&mut targets, &mut seen, executable.clone(), "symlink");
        push_target(&mut targets, &mut seen, resolved, "binary");
    } else {
        push_target(&mut targets, &mut seen, executable, "binary");
    }

    if purge {
        if config_dir.exists() {
            validate_purge_dir(config_dir)
                .map_err(|error| anyhow::anyhow!("refusing to purge config: {error}"))?;
            push_target(&mut targets, &mut seen, config_dir.to_path_buf(), "config");
        }
        if data_dir.exists() {
            validate_purge_dir(data_dir)
                .map_err(|error| anyhow::anyhow!("refusing to purge data: {error}"))?;
            push_target(&mut targets, &mut seen, data_dir.to_path_buf(), "sessions");
        }
    }
    Ok(targets)
}

fn push_target(
    targets: &mut Vec<Target>,
    seen: &mut Vec<PathBuf>,
    path: PathBuf,
    kind: &'static str,
) {
    let path = tern_safepath::clean_path(&path);
    if path.as_os_str().is_empty() || seen.contains(&path) {
        return;
    }
    seen.push(path.clone());
    targets.push(Target { path, kind });
}

/// Rejects destructive paths that are obviously not a tern config/data dir.
pub fn validate_purge_dir(path: &Path) -> anyhow::Result<()> {
    let raw = path.to_string_lossy();
    let raw = raw.trim();
    if raw.is_empty() {
        anyhow::bail!("empty path");
    }
    let cleaned = tern_safepath::clean_path(path);
    if cleaned == Path::new(".") || cleaned == Path::new("..") {
        anyhow::bail!("refusing to remove relative directory {raw:?}");
    }
    let abs = if cleaned.is_absolute() {
        cleaned
    } else {
        std::env::current_dir()?.join(cleaned)
    };
    let resolved = std::fs::canonicalize(&abs).unwrap_or(abs);

    if resolved.parent().is_none() {
        anyhow::bail!("refusing to remove filesystem root {}", resolved.display());
    }
    if let Some(home) = user_home_dir()
        && same_path(&resolved, &home)
    {
        anyhow::bail!("refusing to remove the home directory");
    }
    if let Ok(cwd) = std::env::current_dir()
        && same_path(&resolved, &cwd)
    {
        anyhow::bail!("refusing to remove the current directory");
    }
    for dir in [
        "/etc",
        "/usr",
        "/var",
        "/tmp",
        "/Users",
        "/home",
        "/opt",
        "/root",
        "/bin",
        "/sbin",
        "/lib",
        "/System",
        "/Library",
        "/Applications",
    ] {
        if same_path(&resolved, Path::new(dir)) {
            anyhow::bail!("refusing to remove system directory {dir}");
        }
    }

    let base = resolved
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if base.contains("tern") || looks_like_standard_tern_dir(&resolved) {
        return Ok(());
    }
    anyhow::bail!(
        "path {} does not look like a tern config or data directory",
        resolved.display()
    )
}

fn user_home_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(home));
    }
    if let Some(profile) = std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(profile));
    }
    match (
        std::env::var_os("HOMEDRIVE").filter(|value| !value.is_empty()),
        std::env::var_os("HOMEPATH").filter(|value| !value.is_empty()),
    ) {
        (Some(drive), Some(path)) => {
            let mut joined = drive;
            joined.push(path);
            Some(PathBuf::from(joined))
        }
        _ => None,
    }
}

fn looks_like_standard_tern_dir(path: &Path) -> bool {
    let mut standards = Vec::new();
    if let Some(home) = user_home_dir() {
        standards.push(home.join(".config").join("tern"));
        standards.push(home.join(".local").join("share").join("tern"));
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        standards.push(PathBuf::from(appdata).join("tern"));
    }
    if let Ok(local_appdata) = std::env::var("LOCALAPPDATA") {
        standards.push(PathBuf::from(local_appdata).join("tern"));
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        standards.push(PathBuf::from(xdg).join("tern"));
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        standards.push(PathBuf::from(xdg).join("tern"));
    }
    standards.iter().any(|standard| path.starts_with(standard))
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => tern_safepath::clean_path(a) == tern_safepath::clean_path(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn setup(root: &TempDir) -> (PathBuf, PathBuf, PathBuf) {
        let config = root.path().join("tern-config");
        let data = root.path().join("tern-data");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(config.join("config.toml"), "model = \"test\"\n").unwrap();
        std::fs::write(data.join("session.json"), "{}\n").unwrap();
        let binary = root.path().join("bin").join("tern");
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, "fake-binary").unwrap();
        (binary, config, data)
    }

    fn options<'a>(
        binary: &Path,
        config: PathBuf,
        data: PathBuf,
        out: &'a mut Vec<u8>,
        err: &'a mut Vec<u8>,
        input: &'a mut std::io::Cursor<Vec<u8>>,
    ) -> UninstallOptions<'a> {
        UninstallOptions {
            yes: true,
            purge: false,
            dry_run: false,
            executable: Some(binary.to_path_buf()),
            config_dir: config,
            data_dir: data,
            input,
            out,
            err,
            stdin_tty: false,
        }
    }

    #[test]
    fn dry_run_reports_every_target_and_keeps_files() {
        let root = TempDir::new().unwrap();
        let (binary, config, data) = setup(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input = std::io::Cursor::new(Vec::new());
        let mut opts = options(
            &binary,
            config.clone(),
            data.clone(),
            &mut out,
            &mut err,
            &mut input,
        );
        opts.dry_run = true;
        opts.purge = true;
        perform(&mut opts).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(&binary.display().to_string()), "{text}");
        assert!(text.contains(&config.display().to_string()), "{text}");
        assert!(text.contains(&data.display().to_string()), "{text}");
        assert!(text.contains("Dry run: no changes were made."), "{text}");
        assert!(binary.exists());
        assert!(config.join("config.toml").exists());
    }

    #[test]
    fn yes_removes_the_binary_and_keeps_data_by_default() {
        let root = TempDir::new().unwrap();
        let (binary, config, data) = setup(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input = std::io::Cursor::new(Vec::new());
        let mut opts = options(
            &binary,
            config.clone(),
            data.clone(),
            &mut out,
            &mut err,
            &mut input,
        );
        perform(&mut opts).unwrap();
        assert!(!binary.exists());
        assert!(config.join("config.toml").exists());
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Config and sessions were kept"), "{text}");
    }

    #[test]
    fn purge_removes_tern_directories() {
        let root = TempDir::new().unwrap();
        let (binary, config, data) = setup(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input = std::io::Cursor::new(Vec::new());
        let mut opts = options(
            &binary,
            config.clone(),
            data.clone(),
            &mut out,
            &mut err,
            &mut input,
        );
        opts.purge = true;
        perform(&mut opts).unwrap();
        assert!(!binary.exists());
        assert!(!config.exists());
        assert!(!data.exists());
    }

    #[test]
    fn purge_rejects_unsafe_directories() {
        let root = TempDir::new().unwrap();
        let (binary, _config, _data) = setup(&root);
        let home = user_home_dir().expect("home directory");
        let cwd = std::env::current_dir().unwrap();
        for unsafe_dir in [
            PathBuf::from("/"),
            home,
            cwd,
            PathBuf::from("."),
            PathBuf::from(".."),
            root.path().to_path_buf(),
        ] {
            let error = validate_purge_dir(&unsafe_dir).unwrap_err();
            let message = error.to_string();
            assert!(
                message.contains("refusing") || message.contains("does not look like"),
                "{unsafe_dir:?}: {message}"
            );
        }
        let _ = binary;
    }

    #[test]
    fn non_terminal_confirmation_is_refused() {
        let root = TempDir::new().unwrap();
        let (binary, config, data) = setup(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input = std::io::Cursor::new(Vec::new());
        let mut opts = options(&binary, config, data, &mut out, &mut err, &mut input);
        opts.yes = false;
        let error = perform(&mut opts).unwrap_err();
        assert!(error.to_string().contains("--yes"), "{error}");
        assert!(binary.exists());
    }
}
