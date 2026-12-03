//! Cooperative per-path write locks and isolated workspace copies.
//!
//! Ported from `internal/subagent/locks.go`.
//!
//! [`PathLocker`] exists so two write-capable sub-agents never edit the same
//! file at the same time. A lock is advisory: the runner acquires it before
//! invoking any mutating tool.
//!
//! [`Workcopy`] is a disposable copy of a workspace. Write agents running in
//! isolated mode edit the copy; the parent receives a unified patch.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use thiserror::Error;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;

use tern_permission::unified_diff;
use tern_safepath::clean_path;

/// Errors returned while waiting for or taking a write lock.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PathLockError {
    /// The wait was cancelled before the lock became free.
    #[error("subagent: waiting for write lock on {key}: cancelled")]
    Cancelled {
        /// Canonical lock key.
        key: String,
    },
    /// Another agent already holds the lock.
    #[error(
        "subagent: {key} is already being edited by {holder}; wait for it to finish or use a different file"
    )]
    Busy {
        /// Canonical lock key.
        key: String,
        /// Label of the current holder.
        holder: String,
    },
}

/// One lock table shared by every agent of a [`Manager`](crate::Manager).
#[derive(Debug, Clone, Default)]
pub struct PathLocker {
    inner: Arc<LockerInner>,
}

#[derive(Debug, Default)]
struct LockerInner {
    locks: Mutex<HashMap<String, Arc<LockEntry>>>,
}

#[derive(Debug)]
struct LockEntry {
    gate: Arc<AsyncMutex<()>>,
    holder: Mutex<String>,
    waiters: AtomicUsize,
    held: AtomicBool,
}

impl LockEntry {
    fn new() -> Self {
        Self {
            gate: Arc::new(AsyncMutex::new(())),
            holder: Mutex::new(String::new()),
            waiters: AtomicUsize::new(0),
            held: AtomicBool::new(false),
        }
    }

    fn holder_name(&self) -> String {
        let holder = lock(&self.holder).clone();
        if holder.is_empty() {
            "another sub-agent".to_string()
        } else {
            holder
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl LockerInner {
    fn entry(&self, key: &str) -> Arc<LockEntry> {
        let mut locks = lock(&self.locks);
        locks
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(LockEntry::new()))
            .clone()
    }

    fn existing(&self, key: &str) -> Option<Arc<LockEntry>> {
        lock(&self.locks).get(key).cloned()
    }

    fn remove_if_idle(&self, key: &str, entry: &Arc<LockEntry>) {
        let mut locks = lock(&self.locks);
        let idle = locks
            .get(key)
            .map(|current| Arc::ptr_eq(current, entry) && entry.waiters.load(Ordering::SeqCst) == 0)
            .unwrap_or(false);
        if idle {
            locks.remove(key);
        }
    }
}

/// A held write lock. Dropping it releases the lock; dropping twice is
/// impossible, so release is inherently idempotent.
#[derive(Debug)]
pub struct PathRelease {
    guard: Option<OwnedMutexGuard<()>>,
    entry: Arc<LockEntry>,
    key: String,
    locker: Arc<LockerInner>,
}

impl PathRelease {
    /// The canonical lock key this release owns.
    pub fn key(&self) -> &str {
        &self.key
    }
}

impl Drop for PathRelease {
    fn drop(&mut self) {
        self.entry.held.store(false, Ordering::SeqCst);
        if let Some(guard) = self.guard.take() {
            drop(guard);
        }
        *lock(&self.entry.holder) = String::new();
        self.locker.remove_if_idle(&self.key, &self.entry);
    }
}

impl PathLocker {
    /// Returns an empty lock table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Waits until `path` is free or `cancel` fires.
    pub async fn acquire(
        &self,
        cancel: &CancellationToken,
        path: impl AsRef<Path>,
    ) -> Result<PathRelease, PathLockError> {
        self.acquire_as(cancel, path, "").await
    }

    /// [`PathLocker::acquire`] with a holder label used in conflict messages.
    pub async fn acquire_as(
        &self,
        cancel: &CancellationToken,
        path: impl AsRef<Path>,
        holder: &str,
    ) -> Result<PathRelease, PathLockError> {
        let key = lock_key(path);
        if cancel.is_cancelled() {
            return Err(PathLockError::Cancelled { key });
        }
        let entry = self.inner.entry(&key);
        entry.waiters.fetch_add(1, Ordering::SeqCst);
        let acquired = {
            let gate = Arc::clone(&entry.gate);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                guard = gate.lock_owned() => Some(guard),
            }
        };
        entry.waiters.fetch_sub(1, Ordering::SeqCst);
        let Some(guard) = acquired else {
            self.inner.remove_if_idle(&key, &entry);
            return Err(PathLockError::Cancelled { key });
        };
        // Cancellation may have won the race above; honour it instead of
        // leaving the lock orphaned.
        if cancel.is_cancelled() {
            drop(guard);
            self.inner.remove_if_idle(&key, &entry);
            return Err(PathLockError::Cancelled { key });
        }
        *lock(&entry.holder) = holder.to_string();
        entry.held.store(true, Ordering::SeqCst);
        Ok(PathRelease {
            guard: Some(guard),
            entry,
            key,
            locker: Arc::clone(&self.inner),
        })
    }

    /// Acquires `path` immediately or returns a descriptive error.
    pub fn try_acquire(&self, path: impl AsRef<Path>) -> Result<PathRelease, PathLockError> {
        self.try_acquire_as(path, "")
    }

    /// [`PathLocker::try_acquire`] with a holder label.
    pub fn try_acquire_as(
        &self,
        path: impl AsRef<Path>,
        holder: &str,
    ) -> Result<PathRelease, PathLockError> {
        let key = lock_key(path);
        let entry = self.inner.entry(&key);
        let guard = match Arc::clone(&entry.gate).try_lock_owned() {
            Ok(guard) => guard,
            Err(_) => {
                return Err(PathLockError::Busy {
                    key,
                    holder: entry.holder_name(),
                });
            }
        };
        *lock(&entry.holder) = holder.to_string();
        entry.held.store(true, Ordering::SeqCst);
        Ok(PathRelease {
            guard: Some(guard),
            entry,
            key,
            locker: Arc::clone(&self.inner),
        })
    }

    /// Acquires several paths in sorted order to avoid deadlocks.
    ///
    /// Duplicate paths are canonicalized first: acquiring the same key twice
    /// would make the caller wait forever on its own lock.
    pub async fn acquire_many(
        &self,
        cancel: &CancellationToken,
        paths: &[&str],
    ) -> Result<Vec<PathRelease>, PathLockError> {
        let mut keys: Vec<String> = paths.iter().map(lock_key).collect();
        keys.sort();
        keys.dedup();

        let mut releases = Vec::with_capacity(keys.len());
        for key in keys {
            match self.acquire(cancel, &key).await {
                Ok(release) => releases.push(release),
                Err(err) => {
                    // Dropping the releases frees every lock taken so far.
                    drop(releases);
                    return Err(err);
                }
            }
        }
        Ok(releases)
    }

    /// Reports whether `path` is currently locked.
    ///
    /// Intended for tests and diagnostics.
    pub fn is_locked(&self, path: impl AsRef<Path>) -> bool {
        let key = lock_key(path);
        match self.inner.existing(&key) {
            Some(entry) => entry.held.load(Ordering::SeqCst),
            None => false,
        }
    }
}

/// Returns the canonical lock key for `path`.
///
/// Relative paths are resolved against the process working directory and then
/// lexically cleaned, so `a.go`, `./a.go` and `a.go/../a.go` share one key.
pub fn lock_key(path: impl AsRef<Path>) -> String {
    let raw = path.as_ref();
    let text = raw.to_string_lossy().trim().to_string();
    if text.is_empty() {
        return "<unknown>".to_string();
    }
    let absolute = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(dir) => dir.join(raw),
            Err(_) => raw.to_path_buf(),
        }
    };
    clean_path(&absolute).to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------
// Isolated workcopy
// ---------------------------------------------------------------------------

/// Errors returned while preparing, patching or cleaning up a [`Workcopy`].
#[derive(Debug, Error)]
pub enum WorkcopyError {
    /// The workcopy could not be prepared or read.
    #[error("subagent: {0}")]
    Message(String),
    /// A filesystem operation failed.
    #[error("subagent: {context}: {source}")]
    Io {
        /// What was being attempted.
        context: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
}

impl WorkcopyError {
    fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }

    fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}

/// A disposable copy of a workspace.
///
/// Dropping the value removes the temporary directory.
#[derive(Debug)]
pub struct Workcopy {
    source: PathBuf,
    dir: PathBuf,
}

impl Workcopy {
    /// Copies `work_dir` into a fresh temporary directory, skipping VCS
    /// metadata, dependency trees and common build artifacts.
    pub fn prepare(work_dir: impl AsRef<Path>) -> Result<Self, WorkcopyError> {
        let raw = work_dir.as_ref();
        let source = if raw.is_absolute() {
            clean_path(raw)
        } else {
            let cwd =
                std::env::current_dir().map_err(|err| WorkcopyError::io("resolve workdir", err))?;
            clean_path(&cwd.join(raw))
        };
        let meta = fs::metadata(&source)
            .map_err(|err| WorkcopyError::io(format!("stat workdir {}", source.display()), err))?;
        if !meta.is_dir() {
            return Err(WorkcopyError::message(format!(
                "workdir {} is not a directory",
                source.display()
            )));
        }
        let dir = std::env::temp_dir().join(format!("tern-subagent-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).map_err(|err| WorkcopyError::io("create workcopy", err))?;
        if let Err(err) = copy_workspace(&source, &dir) {
            let _ = fs::remove_dir_all(&dir);
            return Err(err);
        }
        Ok(Self { source, dir })
    }

    /// Alias for [`Workcopy::prepare`].
    pub fn new(work_dir: impl AsRef<Path>) -> Result<Self, WorkcopyError> {
        Self::prepare(work_dir)
    }

    /// The original workspace.
    pub fn source(&self) -> &Path {
        &self.source
    }

    /// The temporary copy.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Removes the temporary copy, refusing when it aliases the source.
    pub fn cleanup(self) -> Result<(), WorkcopyError> {
        if self.dir.as_os_str().is_empty() || self.dir.file_name() == self.source.file_name() {
            return Err(WorkcopyError::message(format!(
                "refusing to remove workcopy {}",
                self.dir.display()
            )));
        }
        let dir = self.dir.clone();
        // Prevent `Drop` from repeating the removal.
        std::mem::forget(self);
        fs::remove_dir_all(&dir).map_err(|err| WorkcopyError::io("remove workcopy", err))
    }

    /// Computes a unified diff of every changed, added and deleted file
    /// relative to the source workspace.
    ///
    /// Paths use forward slashes and are sorted.
    pub fn patch(&self) -> Result<(String, Vec<String>), WorkcopyError> {
        let original = workspace_files(&self.source)?;
        let copied = workspace_files(&self.dir)?;

        let mut relatives: Vec<&String> = original.keys().chain(copied.keys()).collect();
        relatives.sort();
        relatives.dedup();

        let mut patch = String::new();
        let mut changed = Vec::new();
        for rel in relatives {
            let old_path = original.get(rel);
            let new_path = copied.get(rel);
            let old_content = match old_path {
                Some(path) => read_text(path)?,
                None => String::new(),
            };
            let new_content = match new_path {
                Some(path) => read_text(path)?,
                None => String::new(),
            };
            let diff = unified_diff_for(rel, &old_content, &new_content);
            if diff.is_empty() {
                continue;
            }
            patch.push_str(&diff);
            if !diff.ends_with('\n') {
                patch.push('\n');
            }
            changed.push(rel.clone());
        }
        Ok((patch, changed))
    }

    /// Returns just the sorted relative paths that differ.
    pub fn changed_files(&self) -> Result<Vec<String>, WorkcopyError> {
        self.patch().map(|(_, changed)| changed)
    }
}

impl Drop for Workcopy {
    fn drop(&mut self) {
        if !self.dir.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn read_text(path: &Path) -> Result<String, WorkcopyError> {
    let data =
        fs::read(path).map_err(|err| WorkcopyError::io(format!("read {}", path.display()), err))?;
    Ok(String::from_utf8_lossy(&data).into_owned())
}

fn workspace_files(root: &Path) -> Result<HashMap<String, PathBuf>, WorkcopyError> {
    let mut out = HashMap::new();
    walk(root, root, &mut |rel, path| {
        out.insert(rel, path.to_path_buf());
    })?;
    Ok(out)
}

fn walk(
    root: &Path,
    dir: &Path,
    visit: &mut impl FnMut(String, &Path),
) -> Result<(), WorkcopyError> {
    let entries = fs::read_dir(dir)
        .map_err(|err| WorkcopyError::io(format!("walk {}", root.display()), err))?;
    let mut children: Vec<(String, PathBuf, fs::FileType)> = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|err| WorkcopyError::io(format!("walk {}", root.display()), err))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        children.push((name, entry.path(), file_type));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, path, file_type) in children {
        if skip_workspace_entry(&name) {
            continue;
        }
        if file_type.is_symlink() {
            // Symlinks are not copied, so they cannot be safely patched.
            continue;
        }
        if file_type.is_dir() {
            walk(root, &path, visit)?;
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let rel = relative.to_string_lossy().replace('\\', "/");
        visit(rel, &path);
    }
    Ok(())
}

fn copy_workspace(src: &Path, dst: &Path) -> Result<(), WorkcopyError> {
    let entries = fs::read_dir(src)
        .map_err(|err| WorkcopyError::io(format!("walk {}", src.display()), err))?;
    for entry in entries {
        let entry =
            entry.map_err(|err| WorkcopyError::io(format!("walk {}", src.display()), err))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if skip_workspace_entry(&name) {
            continue;
        }
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        let target = dst.join(&name);
        if file_type.is_symlink() || !(file_type.is_dir() || file_type.is_file()) {
            continue;
        }
        if file_type.is_dir() {
            fs::create_dir_all(&target)
                .map_err(|err| WorkcopyError::io(format!("create {}", target.display()), err))?;
            copy_workspace(&path, &target)?;
            continue;
        }
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(_) => continue,
        };
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| WorkcopyError::io(format!("create {}", parent.display()), err))?;
        }
        fs::write(&target, data)
            .map_err(|err| WorkcopyError::io(format!("write {}", target.display()), err))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = entry.metadata() {
                let mode = meta.permissions().mode() & 0o777;
                if mode != 0 {
                    let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode));
                }
            }
        }
    }
    Ok(())
}

/// Reports whether a workspace entry is skipped when copying or diffing.
pub fn skip_workspace_entry(name: &str) -> bool {
    const SKIP: &[&str] = &[
        ".git",
        ".hg",
        ".svn",
        "node_modules",
        "dist",
        "build",
        "target",
        "bin",
        "obj",
        "out",
        ".next",
        ".nuxt",
        ".cache",
        "coverage",
        ".pytest_cache",
        ".mypy_cache",
        "__pycache__",
        ".venv",
        "venv",
        ".tox",
        ".gradle",
        ".terraform",
        ".DS_Store",
    ];
    if SKIP.contains(&name) {
        return true;
    }
    const SKIP_SUFFIXES: &[&str] = &[
        ".o", ".a", ".so", ".dylib", ".dll", ".exe", ".class", ".pyc", ".pyo", ".wasm", ".test",
    ];
    let lower = name.to_ascii_lowercase();
    SKIP_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix))
}

/// Diffs two text blobs, skipping binary (NUL-containing) content.
fn unified_diff_for(rel: &str, old_content: &str, new_content: &str) -> String {
    if old_content == new_content {
        return String::new();
    }
    if old_content.contains('\0') || new_content.contains('\0') {
        return String::new();
    }
    unified_diff(rel, old_content, new_content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_key_canonicalizes_relative_spellings() {
        let a = lock_key("a.go");
        assert_eq!(a, lock_key("./a.go"));
        assert_eq!(a, lock_key("a.go/../a.go"));
        assert_eq!(lock_key("   "), "<unknown>");
    }

    #[test]
    fn try_acquire_reports_conflicts_and_is_idempotent() {
        let locker = PathLocker::new();
        let release = locker.try_acquire("conflict.txt").unwrap();
        assert!(locker.is_locked("conflict.txt"));
        let err = locker.try_acquire("conflict.txt").unwrap_err();
        assert!(err.to_string().contains("already being edited"), "{err}");
        drop(release);
        assert!(!locker.is_locked("conflict.txt"));
        // Dropping twice is impossible, but acquiring again must work.
        let again = locker.try_acquire("conflict.txt").unwrap();
        drop(again);
    }

    #[test]
    fn skip_list_covers_vcs_and_build_output() {
        for name in [".git", "node_modules", "target", "dist", "__pycache__"] {
            assert!(skip_workspace_entry(name), "{name}");
        }
        for name in ["main.rs", "README.md", ".tern"] {
            assert!(!skip_workspace_entry(name), "{name}");
        }
        assert!(skip_workspace_entry("libfoo.so"));
        assert!(!skip_workspace_entry("solong.rs"));
    }
}
