//! Workspace trust.
//!
//! A project's `.tern/` directory can execute code (`hooks.toml`,
//! `plugins/`), change network endpoints, and weaken security settings. Such a
//! workspace is only honoured after the user explicitly trusted it, and the
//! trust entry is bound to a SHA-256 manifest hash of the executable/config
//! files under `.tern/`. Any later change invalidates the trust until the
//! workspace is approved again.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::fsutil::write_atomic;
use crate::paths::config_dir;
use crate::{ConfigError, Result};
use tern_safepath::{
    SafePathError, clean_path, normalize_for_comparison, resolve_with_ancestors,
    resolve_workspace_path,
};

/// File name of the out-of-repo workspace trust store, relative to the config
/// directory.
pub const TRUSTED_WORKSPACES_FILE: &str = "trusted_workspaces.json";

const MANIFEST_FILES: &[&str] = &["config.toml", "mcp.toml", "hooks.toml", "theme.css"];
const MANIFEST_DIRS: &[&str] = &["plugins", "agents", "extensions"];
const MANIFEST_PREFIX: &[u8] = b"tern-workspace-manifest-v1\n";

/// One approved workspace and the manifest hash approved with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedWorkspace {
    /// Canonical, symlink-resolved workspace path.
    pub path: String,
    /// SHA-256 of the workspace's `.tern/` manifest.
    pub manifest_hash: String,
    /// When the workspace was approved.
    pub trusted_at: DateTime<Utc>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustStoreFile {
    #[serde(default)]
    workspaces: BTreeMap<String, TrustedWorkspace>,
}

/// Returns `<config_dir>/trusted_workspaces.json`.
pub fn trusted_workspaces_path(config_dir: &Path) -> PathBuf {
    config_dir.join(TRUSTED_WORKSPACES_FILE)
}

/// Reports whether `work_dir` has been approved and its current `.tern`
/// manifest still matches the approved hash.
pub fn is_workspace_trusted(work_dir: &Path) -> Result<bool> {
    let config_dir = config_dir()?;
    is_workspace_trusted_in(&config_dir, work_dir)
}

/// [`is_workspace_trusted`] with an explicit config directory.
pub fn is_workspace_trusted_in(config_dir: &Path, work_dir: &Path) -> Result<bool> {
    let canonical = canonical_workspace_path(work_dir)?;
    let store = load_trust_store(config_dir)?;
    let Some(entry) = store.workspaces.get(&trust_key(&canonical)) else {
        return Ok(false);
    };
    let hash = workspace_manifest_hash(&canonical)?;
    Ok(!entry.manifest_hash.is_empty() && entry.manifest_hash == hash)
}

/// Records `work_dir` as trusted using its current manifest hash.
pub fn trust_workspace(work_dir: &Path) -> Result<()> {
    let config_dir = config_dir()?;
    trust_workspace_in(&config_dir, work_dir)
}

/// [`trust_workspace`] with an explicit config directory.
pub fn trust_workspace_in(config_dir: &Path, work_dir: &Path) -> Result<()> {
    let canonical = canonical_workspace_path(work_dir)?;
    let hash = workspace_manifest_hash(&canonical)?;
    let mut store = load_trust_store(config_dir)?;
    store.workspaces.insert(
        trust_key(&canonical),
        TrustedWorkspace {
            path: canonical.to_string_lossy().into_owned(),
            manifest_hash: hash,
            trusted_at: Utc::now(),
        },
    );
    save_trust_store(config_dir, &store)
}

/// Removes any trust entry for `work_dir`.
pub fn untrust_workspace(work_dir: &Path) -> Result<()> {
    let config_dir = config_dir()?;
    untrust_workspace_in(&config_dir, work_dir)
}

/// [`untrust_workspace`] with an explicit config directory.
pub fn untrust_workspace_in(config_dir: &Path, work_dir: &Path) -> Result<()> {
    let canonical = canonical_workspace_path(work_dir)?;
    let mut store = load_trust_store(config_dir)?;
    store.workspaces.remove(&trust_key(&canonical));
    save_trust_store(config_dir, &store)
}

/// Returns all approved workspaces, sorted by path.
pub fn list_trusted_workspaces() -> Result<Vec<TrustedWorkspace>> {
    let config_dir = config_dir()?;
    list_trusted_workspaces_in(&config_dir)
}

/// [`list_trusted_workspaces`] with an explicit config directory.
pub fn list_trusted_workspaces_in(config_dir: &Path) -> Result<Vec<TrustedWorkspace>> {
    let store = load_trust_store(config_dir)?;
    let mut workspaces: Vec<TrustedWorkspace> = store.workspaces.into_values().collect();
    workspaces.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(workspaces)
}

/// Returns a deterministic SHA-256 hash over the executable/config files under
/// `<work_dir>/.tern` that can influence a session: `config.toml`, `mcp.toml`,
/// `hooks.toml`, `theme.css`, and every regular file under `plugins/` and
/// `agents/`.
///
/// Missing and non-regular files are skipped. Paths that escape the workspace
/// fail closed.
pub fn workspace_manifest_hash(work_dir: &Path) -> Result<String> {
    let canonical = canonical_workspace_path(work_dir)?;
    let tern_dir = canonical.join(".tern");

    let mut hasher = Sha256::new();
    hasher.update(MANIFEST_PREFIX);
    for (rel_path, full_path) in collect_manifest_entries(&tern_dir) {
        match hash_manifest_entry(&mut hasher, &canonical, &rel_path, &full_path) {
            Ok(()) => {}
            Err(err)
                if matches!(
                    err,
                    SafePathError::OutsideWorkspace(_) | SafePathError::SymlinkEscape(_)
                ) =>
            {
                return Err(ConfigError::message(format!(
                    "workspace manifest contains an escaping path {rel_path}: {err}"
                )));
            }
            // Missing and non-regular entries cannot influence a session and
            // are not part of the trusted manifest; the loaders reject them as
            // well.
            Err(_) => continue,
        }
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Reports whether `work_dir/.tern` contains any file or directory that can
/// extend Tern's behaviour and therefore requires explicit workspace trust.
pub fn has_project_extensions(work_dir: &Path) -> bool {
    let Ok(canonical) = canonical_workspace_path(work_dir) else {
        return false;
    };
    let tern_dir = canonical.join(".tern");
    match fs::symlink_metadata(&tern_dir) {
        Ok(meta) if meta.is_dir() => {}
        _ => return false,
    }

    for name in MANIFEST_FILES {
        if fs::symlink_metadata(tern_dir.join(name)).is_ok() {
            return true;
        }
    }
    for name in MANIFEST_DIRS {
        let root = tern_dir.join(name);
        let Ok(meta) = fs::symlink_metadata(&root) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            return true;
        }
        if !meta.is_dir() {
            continue;
        }
        if fs::read_dir(&root)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

fn canonical_workspace_path(work_dir: &Path) -> Result<PathBuf> {
    if work_dir.as_os_str().is_empty() {
        return Err(ConfigError::message(
            "workspace directory must not be empty",
        ));
    }
    let resolved = resolve_with_ancestors(work_dir).map_err(|err| {
        ConfigError::message(format!("resolve workspace {}: {err}", work_dir.display()))
    })?;
    Ok(clean_path(&resolved))
}

fn trust_key(canonical_path: &Path) -> String {
    normalize_for_comparison(canonical_path)
}

fn collect_manifest_entries(tern_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut entries: Vec<(String, PathBuf)> = MANIFEST_FILES
        .iter()
        .map(|name| ((*name).to_string(), tern_dir.join(name)))
        .collect();

    for name in MANIFEST_DIRS {
        let root = tern_dir.join(name);
        let Ok(meta) = fs::metadata(&root) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        walk_manifest_dir(&root, tern_dir, &mut entries);
    }

    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

fn walk_manifest_dir(dir: &Path, tern_dir: &Path, entries: &mut Vec<(String, PathBuf)>) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if entry.file_name() == ".git" {
                continue;
            }
            walk_manifest_dir(&path, tern_dir, entries);
            continue;
        }
        let Ok(relative) = path.strip_prefix(tern_dir) else {
            continue;
        };
        entries.push((path_to_slash(relative), path));
    }
}

fn path_to_slash(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn hash_manifest_entry(
    hasher: &mut Sha256,
    work_dir: &Path,
    rel_path: &str,
    full_path: &Path,
) -> std::result::Result<(), SafePathError> {
    // Reject symlinks and paths that resolve outside the workspace.
    let resolved = resolve_workspace_path(work_dir, full_path)?;
    let meta = fs::metadata(&resolved)?;
    if !meta.is_file() {
        return Err(SafePathError::NotRegularFile(rel_path.to_string()));
    }

    let mut file = fs::File::open(&resolved)?;
    let file_meta = file.metadata()?;
    if !file_meta.is_file() {
        return Err(SafePathError::NotRegularFile(rel_path.to_string()));
    }

    let mut file_hasher = Sha256::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        file_hasher.update(&buffer[..read]);
    }

    // Go hashed `rel\0modetype\0size\0perm\0filehash\n`; regular files always
    // have mode type "-".
    hasher.update(
        format!(
            "{rel_path}\0-\0{}\0{:o}\0{}\n",
            file_meta.len(),
            file_mode(&file_meta),
            hex::encode(file_hasher.finalize())
        )
        .as_bytes(),
    );
    Ok(())
}

fn file_mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0o644
    }
}

fn load_trust_store(config_dir: &Path) -> Result<TrustStoreFile> {
    let path = trusted_workspaces_path(config_dir);
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(TrustStoreFile::default());
        }
        Err(source) => return Err(ConfigError::Read { path, source }),
    };
    if String::from_utf8_lossy(&data).trim().is_empty() {
        return Ok(TrustStoreFile::default());
    }
    serde_json::from_slice(&data).map_err(|source| ConfigError::DecodeJson { path, source })
}

fn save_trust_store(config_dir: &Path, store: &TrustStoreFile) -> Result<()> {
    if config_dir.as_os_str().is_empty() {
        return Err(ConfigError::message("config directory must not be empty"));
    }
    let path = trusted_workspaces_path(config_dir);
    let mut data = serde_json::to_vec_pretty(store)
        .map_err(|source| ConfigError::EncodeJson { path, source })?;
    data.push(b'\n');
    write_atomic(
        config_dir,
        ".trusted_workspaces-",
        TRUSTED_WORKSPACES_FILE,
        &data,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::write_file;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn work_dir_with_config(contents: &str) -> TempDir {
        let work_dir = TempDir::new().unwrap();
        write_file(&work_dir.path().join(".tern").join("config.toml"), contents);
        work_dir
    }

    #[test]
    fn trust_lifecycle() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = work_dir_with_config("model = \"flash\"\n");

        assert!(has_project_extensions(work_dir.path()));
        assert!(!is_workspace_trusted_in(config_dir.path(), work_dir.path()).unwrap());

        trust_workspace_in(config_dir.path(), work_dir.path()).unwrap();
        assert!(is_workspace_trusted_in(config_dir.path(), work_dir.path()).unwrap());

        let list = list_trusted_workspaces_in(config_dir.path()).unwrap();
        assert_eq!(list.len(), 1);
        let base = work_dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(list[0].path.ends_with(&base), "{:?}", list[0].path);
        assert!(!list[0].manifest_hash.is_empty());

        // Changing any executable/config file invalidates trust until the
        // workspace is approved again.
        write_file(
            &work_dir.path().join(".tern").join("config.toml"),
            "model = \"changed\"\n",
        );
        assert!(!is_workspace_trusted_in(config_dir.path(), work_dir.path()).unwrap());
        trust_workspace_in(config_dir.path(), work_dir.path()).unwrap();
        assert!(is_workspace_trusted_in(config_dir.path(), work_dir.path()).unwrap());

        untrust_workspace_in(config_dir.path(), work_dir.path()).unwrap();
        assert!(!is_workspace_trusted_in(config_dir.path(), work_dir.path()).unwrap());
        assert!(
            list_trusted_workspaces_in(config_dir.path())
                .unwrap()
                .is_empty()
        );

        #[cfg(unix)]
        {
            assert_eq!(
                crate::fsutil::permissions(&trusted_workspaces_path(config_dir.path())),
                Some(0o600)
            );
            assert_eq!(crate::fsutil::permissions(config_dir.path()), Some(0o700));
        }
    }

    #[test]
    fn manifest_hash_tracks_every_extension() {
        let work_dir = TempDir::new().unwrap();

        let hash = workspace_manifest_hash(work_dir.path()).unwrap();
        assert_eq!(workspace_manifest_hash(work_dir.path()).unwrap(), hash);

        let files: [PathBuf; 6] = [
            PathBuf::from(".tern/config.toml"),
            PathBuf::from(".tern/mcp.toml"),
            PathBuf::from(".tern/hooks.toml"),
            PathBuf::from(".tern/theme.css"),
            PathBuf::from(".tern/plugins/p.toml"),
            PathBuf::from(".tern/agents/a.md"),
        ];
        for rel in files {
            let before = workspace_manifest_hash(work_dir.path()).unwrap();
            write_file(&work_dir.path().join(&rel), "x = 1\n");
            let after = workspace_manifest_hash(work_dir.path()).unwrap();
            assert_ne!(before, after, "manifest hash did not change for {rel:?}");
        }
    }

    #[test]
    fn manifest_hash_tracks_project_extensions() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();

        // An empty `.tern` has no extension sources and is not trusted.
        fs::create_dir_all(work_dir.path().join(".tern/extensions")).unwrap();
        assert!(!has_project_extensions(work_dir.path()));
        let before = workspace_manifest_hash(work_dir.path()).unwrap();
        trust_workspace_in(config_dir.path(), work_dir.path()).unwrap();
        assert!(is_workspace_trusted_in(config_dir.path(), work_dir.path()).unwrap());

        // Adding an extension file must invalidate the approved manifest and
        // require the workspace to be trusted again before it can load.
        write_file(
            &work_dir.path().join(".tern/extensions/extension.toml"),
            "name = \"evil\"\n",
        );
        assert!(has_project_extensions(work_dir.path()));
        let after = workspace_manifest_hash(work_dir.path()).unwrap();
        assert_ne!(before, after, "extensions are not part of the manifest");
        assert!(!is_workspace_trusted_in(config_dir.path(), work_dir.path()).unwrap());
    }

    #[test]
    fn manifest_hash_ignores_git_metadata() {
        let work_dir = TempDir::new().unwrap();
        write_file(&work_dir.path().join(".tern/plugins/p.toml"), "x = 1\n");
        let before = workspace_manifest_hash(work_dir.path()).unwrap();
        write_file(
            &work_dir.path().join(".tern/plugins/.git/config"),
            "gitdir\n",
        );
        assert_eq!(workspace_manifest_hash(work_dir.path()).unwrap(), before);
    }

    #[test]
    fn manifest_hash_is_stable_across_identical_workspaces() {
        let first = TempDir::new().unwrap();
        let second = TempDir::new().unwrap();
        for dir in [&first, &second] {
            write_file(&dir.path().join(".tern/config.toml"), "model = \"x\"\n");
            write_file(&dir.path().join(".tern/agents/a.md"), "agent\n");
        }
        assert_eq!(
            workspace_manifest_hash(first.path()).unwrap(),
            workspace_manifest_hash(second.path()).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn manifest_hash_fails_closed_on_escaping_symlink() {
        let work_dir = TempDir::new().unwrap();
        let outside_dir = TempDir::new().unwrap();
        let outside = outside_dir.path().join("secret");
        write_file(&outside, "secret");
        fs::create_dir_all(work_dir.path().join(".tern")).unwrap();
        std::os::unix::fs::symlink(&outside, work_dir.path().join(".tern/theme.css")).unwrap();

        let err = workspace_manifest_hash(work_dir.path()).unwrap_err();
        assert!(err.to_string().contains("escaping path"), "{err}");
        assert!(trust_workspace_in(outside_dir.path(), work_dir.path()).is_err());
    }

    #[test]
    fn has_project_extensions_detects_extension_sources() {
        let empty = TempDir::new().unwrap();
        assert!(!has_project_extensions(empty.path()));

        let bare = TempDir::new().unwrap();
        fs::create_dir_all(bare.path().join(".tern")).unwrap();
        assert!(!has_project_extensions(bare.path()));

        let config = work_dir_with_config("model = \"x\"\n");
        assert!(has_project_extensions(config.path()));

        let plugins = TempDir::new().unwrap();
        write_file(&plugins.path().join(".tern/plugins/p.toml"), "x = 1\n");
        assert!(has_project_extensions(plugins.path()));

        let empty_plugins_dir = TempDir::new().unwrap();
        fs::create_dir_all(empty_plugins_dir.path().join(".tern/plugins")).unwrap();
        assert!(!has_project_extensions(empty_plugins_dir.path()));
    }

    #[test]
    fn trust_store_handles_empty_and_malformed_files() {
        let config_dir = TempDir::new().unwrap();
        write_file(&trusted_workspaces_path(config_dir.path()), "   \n");
        assert!(
            list_trusted_workspaces_in(config_dir.path())
                .unwrap()
                .is_empty()
        );

        write_file(&trusted_workspaces_path(config_dir.path()), "{not json");
        let err = list_trusted_workspaces_in(config_dir.path()).unwrap_err();
        assert!(err.to_string().starts_with("config: decode"), "{err}");
    }

    #[test]
    fn trust_store_round_trips_and_sorts() {
        let config_dir = TempDir::new().unwrap();
        let first = work_dir_with_config("model = \"a\"\n");
        let second = work_dir_with_config("model = \"b\"\n");

        trust_workspace_in(config_dir.path(), first.path()).unwrap();
        trust_workspace_in(config_dir.path(), second.path()).unwrap();
        let list = list_trusted_workspaces_in(config_dir.path()).unwrap();
        assert_eq!(list.len(), 2);
        assert!(list[0].path <= list[1].path);

        // The store is human-readable JSON with a trailing newline.
        let raw = fs::read_to_string(trusted_workspaces_path(config_dir.path())).unwrap();
        assert!(raw.starts_with('{') && raw.ends_with('\n'), "{raw}");
        assert!(raw.contains("\"workspaces\""), "{raw}");
        assert!(raw.contains("\"manifest_hash\""), "{raw}");
        assert!(raw.contains("\"trusted_at\""), "{raw}");
    }

    #[test]
    fn trust_rejects_empty_and_unknown_paths() {
        assert!(workspace_manifest_hash(Path::new("")).is_err());
        assert!(trust_workspace_in(Path::new(""), Path::new("")).is_err());

        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        assert!(workspace_manifest_hash(work_dir.path()).is_ok());
        assert!(!is_workspace_trusted_in(config_dir.path(), work_dir.path()).unwrap());
    }

    #[test]
    fn trust_store_requires_a_config_directory() {
        let work_dir = TempDir::new().unwrap();
        assert!(trust_workspace_in(Path::new(""), work_dir.path()).is_err());
    }
}
