//! Atomic, permission-restricted file writes for credentials and trust data.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{ConfigError, Result};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Creates `dir` if needed and tightens its permissions to `0700`.
pub(crate) fn ensure_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).map_err(|err| {
        ConfigError::io(format!("create config directory {}", dir.display()), err)
    })?;
    set_mode(dir, 0o700)
        .map_err(|err| ConfigError::io(format!("secure config directory {}", dir.display()), err))
}

/// Writes `data` to `dir/file_name` atomically via a `0600` temporary file.
pub(crate) fn write_atomic(dir: &Path, prefix: &str, file_name: &str, data: &[u8]) -> Result<()> {
    ensure_private_dir(dir)?;
    let (tmp_path, mut file) = create_temp(dir, prefix)?;

    let write_result = file.write_all(data).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(ConfigError::io(
            format!("write temporary file in {}", dir.display()),
            err,
        ));
    }

    let target = dir.join(file_name);
    if let Err(err) = fs::rename(&tmp_path, &target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ConfigError::io(
            format!("install {}", target.display()),
            err,
        ));
    }
    // Rename preserves the temporary file's mode, but enforce it anyway: some
    // platforms and filesystems do not.
    set_mode(&target, 0o600)
        .map_err(|err| ConfigError::io(format!("secure {}", target.display()), err))?;
    Ok(())
}

fn create_temp(dir: &Path, prefix: &str) -> Result<(PathBuf, File)> {
    for _ in 0..64 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or(0);
        let name = format!("{prefix}{}-{nanos}-{counter}.tmp", std::process::id());
        let path = dir.join(name);

        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }

        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(ConfigError::io(
                    format!("create temporary file in {}", dir.display()),
                    err,
                ));
            }
        }
    }
    Err(ConfigError::message(format!(
        "create temporary file in {}: too many collisions",
        dir.display()
    )))
}

pub(crate) fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Returns the permission bits of `path` (Unix) or `None` on other platforms.
#[cfg(all(test, unix))]
pub(crate) fn permissions(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .ok()
        .map(|meta| meta.permissions().mode() & 0o777)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn writes_atomically_with_restrictive_permissions() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("nested");
        write_atomic(&nested, ".test-", "value.txt", b"hello").unwrap();

        assert_eq!(fs::read(nested.join("value.txt")).unwrap(), b"hello");
        assert!(nested.join("value.txt").is_file());

        // Overwrites in place without leaving temporaries behind.
        write_atomic(&nested, ".test-", "value.txt", b"bye").unwrap();
        assert_eq!(fs::read(nested.join("value.txt")).unwrap(), b"bye");

        let leftovers: Vec<_> = fs::read_dir(&nested)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".test-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temporaries: {leftovers:?}");

        #[cfg(unix)]
        {
            assert_eq!(permissions(&nested.join("value.txt")), Some(0o600));
            assert_eq!(permissions(&nested), Some(0o700));
        }
    }

    #[test]
    fn reports_directory_creation_failure() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("plain-file");
        fs::write(&file, b"x").unwrap();
        // A regular file cannot be used as a parent directory.
        let err = write_atomic(&file, ".test-", "value.txt", b"x").unwrap_err();
        assert!(err.to_string().starts_with("config: "), "{err}");
    }
}
