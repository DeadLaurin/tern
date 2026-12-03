//! Test-only helpers for creating fixture scripts.

use std::path::{Path, PathBuf};

/// Writes `contents` to `<dir>/<name>`.
pub fn write_file(dir: &Path, name: &str, contents: &str) -> PathBuf {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture directory");
    }
    std::fs::write(&path, contents).expect("write fixture file");
    path
}

/// Writes an executable shell script to `<dir>/<name>`.
pub fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = write_file(dir, name, body);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fixture script");
    }
    path
}
