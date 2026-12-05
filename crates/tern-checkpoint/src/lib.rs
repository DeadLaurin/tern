//! Shadow-copy file snapshot store for Tern.
//!
//! Ported from `internal/checkpoint`.
//!
//! The store is intentionally independent of git: every turn records the
//! pre-edit state of the files it touches (content-addressed blobs plus file
//! mode) and, on commit, the post-edit state. The recorded turns can then be
//! undone or rewound.
//!
//! Storage layout for a session:
//!
//! ```text
//! <base_dir>/<session_id>/
//!     blobs/<sha256>     content-addressed file contents
//!     turns.json         committed turn metadata (atomic rewrites)
//! ```
//!
//! Only regular files are snapshotted. Paths stored in records are absolute
//! and lexically cleaned so that restoring works regardless of the process
//! working directory. Turn IDs are expected to increase monotonically; rewind
//! operations act on turns in commit order.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use thiserror::Error;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

const BLOBS_DIR_NAME: &str = "blobs";
const TURNS_FILE_NAME: &str = "turns.json";
const STATE_VERSION: i64 = 1;

/// Errors returned by the checkpoint store.
#[derive(Debug, Error)]
pub enum CheckpointError {
    /// Returned by [`Store::undo`] when there is no committed turn.
    #[error("checkpoint: no committed turns")]
    NoTurns,
    /// Returned when a turn is mutated after it has been committed.
    #[error("checkpoint: turn is already committed")]
    TurnCommitted,
    /// Returned for empty or otherwise unusable paths.
    #[error("checkpoint: invalid path: {0}")]
    InvalidPath(String),
    /// Returned when a path to snapshot is not a regular file.
    #[error("checkpoint: not a regular file: {0}")]
    NotRegularFile(String),
    /// Returned when a session ID would escape the base directory.
    #[error("checkpoint: invalid session id: {0}")]
    InvalidSessionId(String),
    /// Returned when operating on a turn that is not attached to a store.
    #[error("checkpoint: turn is not attached to a store")]
    DetachedTurn,
    /// Returned when a turn belongs to a different store than the one used.
    #[error("checkpoint: turn belongs to a different store")]
    ForeignTurn,
    /// Returned when `turns.json` was written by a newer, unknown version.
    #[error("checkpoint: unsupported state version {0}")]
    UnsupportedStateVersion(i64),
    /// Underlying filesystem I/O error.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// `turns.json` encoding or decoding error.
    #[error("checkpoint: state json: {0}")]
    Json(#[from] serde_json::Error),
}

/// The before/after state of a single path in a turn.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRecord {
    /// Absolute, cleaned path of the file.
    pub path: PathBuf,
    /// Whether the file existed before the turn.
    #[serde(default)]
    pub existed_before: bool,
    /// Blob hash of the pre-turn content (empty when it did not exist).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub before_hash: String,
    /// Permission bits of the file before the turn.
    #[serde(default)]
    pub before_mode: u32,
    /// Whether the file existed after the turn.
    #[serde(default)]
    pub existed_after: bool,
    /// Blob hash of the post-turn content (empty when it did not exist).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub after_hash: String,
    /// Permission bits of the file after the turn.
    #[serde(default)]
    pub after_mode: u32,
}

/// A lightweight view of a committed turn returned by [`Store::list`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnInfo {
    /// Caller-supplied turn identifier.
    pub turn_id: i64,
    /// Commit time of the turn (UTC).
    #[serde(with = "go_timestamp")]
    pub timestamp: DateTime<Utc>,
    /// Human-readable turn summary.
    pub summary: String,
    /// Number of files recorded in the turn.
    pub file_count: usize,
    /// Paths recorded in the turn.
    pub paths: Vec<PathBuf>,
}

/// Reports what [`Store::undo`] and the rewind methods changed on disk.
///
/// `restored` contains paths whose pre-turn content was written back.
/// `deleted` contains paths that did not exist before the undone turns and
/// were removed. `turn_ids` lists the turns that were undone, in the order
/// they were applied (newest first).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreResult {
    /// Paths whose pre-turn content was written back.
    pub restored: Vec<PathBuf>,
    /// Paths that were removed because they did not exist before.
    pub deleted: Vec<PathBuf>,
    /// Undone turn IDs, newest first.
    pub turn_ids: Vec<i64>,
}

/// A session's checkpoint store. It is safe for concurrent use.
#[derive(Clone)]
pub struct Store {
    inner: Arc<StoreInner>,
}

struct StoreInner {
    dir: PathBuf,
    session_id: String,
    state: Mutex<State>,
}

/// Committed turn history.
#[derive(Default)]
struct State {
    turns: Vec<StoredTurn>,
}

/// On-disk representation of a committed turn.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredTurn {
    turn_id: i64,
    #[serde(with = "go_timestamp")]
    timestamp: DateTime<Utc>,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    records: Vec<FileRecord>,
}

impl From<&TurnSnapshot> for StoredTurn {
    fn from(turn: &TurnSnapshot) -> Self {
        let state = lock(&turn.state);
        Self {
            turn_id: turn.turn_id,
            timestamp: turn.timestamp,
            summary: turn.summary.clone(),
            records: state.records.clone(),
        }
    }
}

/// An in-progress or committed checkpoint turn.
///
/// Create one with [`Store::begin_turn`], capture paths with
/// [`TurnSnapshot::record_before`], and finish with [`TurnSnapshot::commit`].
/// A snapshot must not be reused after it is committed.
pub struct TurnSnapshot {
    turn_id: i64,
    timestamp: DateTime<Utc>,
    summary: String,
    store: Option<Arc<StoreInner>>,
    state: Mutex<TurnState>,
}

#[derive(Default)]
struct TurnState {
    records: Vec<FileRecord>,
    committed: bool,
}

impl TurnSnapshot {
    /// Creates a turn that is not attached to any store.
    ///
    /// Recording or committing a detached turn fails with
    /// [`CheckpointError::DetachedTurn`].
    pub fn detached(turn_id: i64) -> Self {
        Self {
            turn_id,
            timestamp: Utc::now(),
            summary: String::new(),
            store: None,
            state: Mutex::new(TurnState::default()),
        }
    }

    /// Returns the caller-supplied turn identifier.
    pub fn turn_id(&self) -> i64 {
        self.turn_id
    }

    /// Returns the turn creation time (UTC).
    pub fn timestamp(&self) -> &DateTime<Utc> {
        &self.timestamp
    }

    /// Returns the turn summary.
    pub fn summary(&self) -> &str {
        &self.summary
    }

    /// Returns a copy of the turn's current file records.
    pub fn records(&self) -> Vec<FileRecord> {
        lock(&self.state).records.clone()
    }

    /// Returns the number of file records captured so far.
    pub fn record_count(&self) -> usize {
        lock(&self.state).records.len()
    }

    /// Reports whether the turn has been committed.
    pub fn is_committed(&self) -> bool {
        lock(&self.state).committed
    }

    /// Captures the current (pre-edit) state of `path` into this turn.
    ///
    /// It is idempotent per path within a turn: repeated calls keep the first
    /// captured state. A path that does not exist is recorded with
    /// `existed_before == false`, so undoing the turn deletes it if it was
    /// created.
    pub fn record_before(&self, path: impl AsRef<Path>) -> Result<(), CheckpointError> {
        let store = self.store.as_ref().ok_or(CheckpointError::DetachedTurn)?;
        store.record_before(self, path.as_ref())
    }

    /// Captures the post-edit state of every recorded path and persists the
    /// turn. It may be called exactly once per turn.
    pub fn commit(&self) -> Result<(), CheckpointError> {
        let store = self.store.as_ref().ok_or(CheckpointError::DetachedTurn)?;
        store.commit_turn(self)
    }
}

impl Store {
    /// Opens (or creates) a checkpoint store for `session_id` below `base_dir`.
    ///
    /// Reopening an existing directory reloads all committed turns from disk.
    pub fn new(base_dir: impl AsRef<Path>, session_id: &str) -> Result<Self, CheckpointError> {
        let base_dir = base_dir.as_ref();
        if base_dir.as_os_str().to_string_lossy().trim().is_empty() {
            return Err(CheckpointError::InvalidPath("empty base directory".into()));
        }
        let session_id = session_id.trim();
        validate_session_id(session_id)?;

        let abs_base = to_absolute(base_dir).map_err(|err| {
            CheckpointError::InvalidPath(format!("{}: {err}", base_dir.display()))
        })?;
        let dir = abs_base.join(session_id);
        let blobs = dir.join(BLOBS_DIR_NAME);
        if !blobs.is_dir() {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            builder.mode(0o700);
            builder.create(&blobs)?;
        }

        #[cfg(unix)]
        {
            enforce_private_dir(&dir)?;
            enforce_private_dir(&blobs)?;
        }

        let store = Self {
            inner: Arc::new(StoreInner {
                dir,
                session_id: session_id.to_string(),
                state: Mutex::new(State::default()),
            }),
        };
        store.inner.load()?;
        Ok(store)
    }

    /// Returns the absolute session checkpoint directory.
    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    /// Returns the session identifier this store belongs to.
    pub fn session_id(&self) -> &str {
        &self.inner.session_id
    }

    /// Starts a new turn snapshot. The turn is not recorded until
    /// [`Store::commit_turn`] succeeds.
    pub fn begin_turn(&self, turn_id: i64, summary: impl Into<String>) -> TurnSnapshot {
        TurnSnapshot {
            turn_id,
            timestamp: Utc::now(),
            summary: summary.into(),
            store: Some(Arc::clone(&self.inner)),
            state: Mutex::new(TurnState::default()),
        }
    }

    /// Captures the pre-edit state of `path` into `turn`.
    ///
    /// This is the store-scoped form of [`TurnSnapshot::record_before`].
    pub fn record_before(
        &self,
        turn: &TurnSnapshot,
        path: impl AsRef<Path>,
    ) -> Result<(), CheckpointError> {
        match &turn.store {
            None => Err(CheckpointError::DetachedTurn),
            Some(store) if !Arc::ptr_eq(store, &self.inner) => Err(CheckpointError::ForeignTurn),
            Some(_) => self.inner.record_before(turn, path.as_ref()),
        }
    }

    /// Captures the post-edit state of every recorded path and persists `turn`.
    ///
    /// This is the store-scoped form of [`TurnSnapshot::commit`].
    pub fn commit_turn(&self, turn: &TurnSnapshot) -> Result<(), CheckpointError> {
        match &turn.store {
            None => Err(CheckpointError::DetachedTurn),
            Some(store) if !Arc::ptr_eq(store, &self.inner) => Err(CheckpointError::ForeignTurn),
            Some(_) => self.inner.commit_turn(turn),
        }
    }

    /// Returns committed turns in chronological (commit) order.
    pub fn list(&self) -> Vec<TurnInfo> {
        let state = lock(&self.inner.state);
        state
            .turns
            .iter()
            .map(|turn| TurnInfo {
                turn_id: turn.turn_id,
                timestamp: turn.timestamp,
                summary: turn.summary.clone(),
                file_count: turn.records.len(),
                paths: turn
                    .records
                    .iter()
                    .map(|record| record.path.clone())
                    .collect(),
            })
            .collect()
    }

    /// Restores all files touched by the latest committed turn to their
    /// pre-turn state and drops that turn from the history.
    ///
    /// Newly created files are deleted; modified or deleted files are restored
    /// with their original permissions. Returns [`CheckpointError::NoTurns`]
    /// when the history is empty.
    pub fn undo(&self) -> Result<RestoreResult, CheckpointError> {
        let mut state = lock(&self.inner.state);
        if state.turns.is_empty() {
            return Err(CheckpointError::NoTurns);
        }
        let start = state.turns.len() - 1;
        self.inner.restore_turns(&mut state, start)
    }

    /// Restores the workspace to the state before `turn_id`, undoing `turn_id`
    /// and every later turn (in reverse commit order).
    ///
    /// If no committed turn has an ID greater than or equal to `turn_id`, it is
    /// a no-op.
    pub fn rewind_before(&self, turn_id: i64) -> Result<RestoreResult, CheckpointError> {
        let mut state = lock(&self.inner.state);
        let start = state
            .turns
            .iter()
            .position(|turn| turn.turn_id >= turn_id)
            .unwrap_or(state.turns.len());
        if start == state.turns.len() {
            return Ok(RestoreResult::default());
        }
        self.inner.restore_turns(&mut state, start)
    }

    /// Restores the workspace to the state immediately after `turn_id`,
    /// undoing every turn committed later than `turn_id`.
    ///
    /// It is a no-op when there is no later turn.
    pub fn rewind_after(&self, turn_id: i64) -> Result<RestoreResult, CheckpointError> {
        let mut state = lock(&self.inner.state);
        let start = state
            .turns
            .iter()
            .position(|turn| turn.turn_id > turn_id)
            .unwrap_or(state.turns.len());
        if start == state.turns.len() {
            return Ok(RestoreResult::default());
        }
        self.inner.restore_turns(&mut state, start)
    }

    /// Alias for [`Store::rewind_before`]: restores the workspace to the state
    /// before `turn_id`. Use [`Store::rewind_after`] to keep the turn applied.
    pub fn rewind_to(&self, turn_id: i64) -> Result<RestoreResult, CheckpointError> {
        self.rewind_before(turn_id)
    }
}

/// Captures the pre-edit state of `path` into `turn`.
pub fn record_before(turn: &TurnSnapshot, path: impl AsRef<Path>) -> Result<(), CheckpointError> {
    turn.record_before(path)
}

/// Captures the post-edit state of every recorded path and persists `turn`.
pub fn commit_turn(turn: &TurnSnapshot) -> Result<(), CheckpointError> {
    turn.commit()
}

impl StoreInner {
    fn record_before(&self, turn: &TurnSnapshot, path: &Path) -> Result<(), CheckpointError> {
        // Lock order: store state first, then the turn (also used by commit).
        let _state = lock(&self.state);
        let mut turn_state = lock(&turn.state);

        if turn_state.committed {
            return Err(CheckpointError::TurnCommitted);
        }
        let abs = normalize_path(path)?;
        if turn_state.records.iter().any(|record| record.path == abs) {
            // Already captured in this turn; keep the original pre-turn state.
            return Ok(());
        }

        let captured = self.capture(&abs)?;
        turn_state.records.push(FileRecord {
            path: abs,
            existed_before: captured.exists,
            before_hash: captured.hash.unwrap_or_default(),
            before_mode: captured.mode,
            existed_after: false,
            after_hash: String::new(),
            after_mode: 0,
        });
        Ok(())
    }

    fn commit_turn(&self, turn: &TurnSnapshot) -> Result<(), CheckpointError> {
        let mut state = lock(&self.state);
        let mut turn_state = lock(&turn.state);

        if turn_state.committed {
            return Err(CheckpointError::TurnCommitted);
        }

        for record in &mut turn_state.records {
            let captured = self.capture(&record.path)?;
            record.existed_after = captured.exists;
            match captured.hash {
                Some(hash) => {
                    record.after_hash = hash;
                    record.after_mode = captured.mode;
                }
                None => {
                    record.after_hash.clear();
                    record.after_mode = 0;
                }
            }
        }

        let stored = StoredTurn {
            turn_id: turn.turn_id,
            timestamp: turn.timestamp,
            summary: turn.summary.clone(),
            records: turn_state.records.clone(),
        };
        let mut next = state.turns.clone();
        next.push(stored);
        self.persist_turns(&next)?;

        turn_state.committed = true;
        state.turns = next;
        Ok(())
    }

    fn load(&self) -> Result<(), CheckpointError> {
        #[derive(Deserialize)]
        struct StateFile {
            #[serde(default)]
            version: i64,
            #[serde(default)]
            turns: Option<Vec<Option<StoredTurn>>>,
        }

        let path = self.dir.join(TURNS_FILE_NAME);
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        let state_file: StateFile = serde_json::from_slice(&data)?;
        if state_file.version > STATE_VERSION {
            return Err(CheckpointError::UnsupportedStateVersion(state_file.version));
        }

        let mut state = lock(&self.state);
        state.turns = state_file
            .turns
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .collect();
        Ok(())
    }

    fn persist_turns(&self, turns: &[StoredTurn]) -> Result<(), CheckpointError> {
        #[derive(Serialize)]
        struct StateFileRef<'a> {
            version: i64,
            turns: &'a [StoredTurn],
        }

        let state_file = StateFileRef {
            version: STATE_VERSION,
            turns,
        };
        let mut data = serde_json::to_vec_pretty(&state_file)?;
        data.push(b'\n');
        write_file_atomic(&self.dir.join(TURNS_FILE_NAME), &data, 0o600)?;
        Ok(())
    }

    /// Restores `state.turns[start..]` in reverse commit order and truncates
    /// the history. The caller must hold the state lock.
    fn restore_turns(
        &self,
        state: &mut State,
        start: usize,
    ) -> Result<RestoreResult, CheckpointError> {
        let mut aggregate = RestoreAggregate::default();
        let mut turn_ids = Vec::with_capacity(state.turns.len() - start);
        for turn in state.turns[start..].iter().rev() {
            turn_ids.push(turn.turn_id);
            for record in turn.records.iter().rev() {
                let action = self.restore_record(record)?;
                aggregate.set(&record.path, action);
            }
        }

        let next = state.turns[..start].to_vec();
        self.persist_turns(&next)?;
        state.turns = next;
        Ok(aggregate.into_result(turn_ids))
    }

    /// Applies a single record's pre-turn state.
    fn restore_record(&self, record: &FileRecord) -> Result<RestoreAction, CheckpointError> {
        if !record.existed_before {
            return match fs::metadata(&record.path) {
                Ok(meta) => {
                    if meta.is_dir() {
                        fs::remove_dir(&record.path)?;
                    } else {
                        fs::remove_file(&record.path)?;
                    }
                    Ok(RestoreAction::Delete)
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(RestoreAction::None),
                Err(err) => Err(err.into()),
            };
        }

        let data = self.read_blob(&record.before_hash)?;
        write_file_atomic(&record.path, &data, restore_mode(record.before_mode))?;
        Ok(RestoreAction::Write)
    }

    /// Reads `path` and stores its content as a blob.
    fn capture(&self, path: &Path) -> Result<Captured, CheckpointError> {
        let meta = match fs::metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(Captured::default());
            }
            Err(err) => return Err(err.into()),
        };
        if !meta.is_file() {
            return Err(CheckpointError::NotRegularFile(path.display().to_string()));
        }
        let data = fs::read(path)?;
        let hash = self.put_blob(&data)?;
        Ok(Captured {
            exists: true,
            hash: Some(hash),
            mode: file_mode(&meta),
        })
    }

    /// Writes `data` under its SHA-256 digest, deduplicating identical content.
    fn put_blob(&self, data: &[u8]) -> Result<String, CheckpointError> {
        let hash = hex::encode(Sha256::digest(data));
        let path = self.dir.join(BLOBS_DIR_NAME).join(&hash);
        match fs::metadata(&path) {
            Ok(_) => Ok(hash),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                write_file_atomic(&path, data, 0o600)?;
                Ok(hash)
            }
            Err(err) => Err(err.into()),
        }
    }

    fn read_blob(&self, hash: &str) -> Result<Vec<u8>, CheckpointError> {
        if !valid_hash(hash) {
            return Err(CheckpointError::InvalidPath(format!(
                "invalid blob hash {hash:?}"
            )));
        }
        let data = fs::read(self.dir.join(BLOBS_DIR_NAME).join(hash))?;
        let got = hex::encode(Sha256::digest(&data));
        if got != hash {
            return Err(CheckpointError::InvalidPath(format!(
                "blob {hash} is corrupt (hash {got})"
            )));
        }
        Ok(data)
    }
}

#[derive(Default)]
struct Captured {
    exists: bool,
    hash: Option<String>,
    mode: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RestoreAction {
    None,
    Write,
    Delete,
}

#[derive(Default)]
struct RestoreAggregate {
    order: Vec<PathBuf>,
    actions: HashMap<PathBuf, RestoreAction>,
}

impl RestoreAggregate {
    fn set(&mut self, path: &Path, action: RestoreAction) {
        if action == RestoreAction::None {
            return;
        }
        if !self.actions.contains_key(path) {
            self.order.push(path.to_path_buf());
        }
        self.actions.insert(path.to_path_buf(), action);
    }

    fn into_result(self, turn_ids: Vec<i64>) -> RestoreResult {
        let mut result = RestoreResult {
            turn_ids,
            ..RestoreResult::default()
        };
        for path in self.order {
            match self.actions.get(&path) {
                Some(RestoreAction::Write) => result.restored.push(path),
                Some(RestoreAction::Delete) => result.deleted.push(path),
                _ => {}
            }
        }
        result
    }
}

fn validate_session_id(session_id: &str) -> Result<(), CheckpointError> {
    if session_id.is_empty() {
        return Err(CheckpointError::InvalidSessionId("empty id".into()));
    }
    if session_id == "."
        || session_id == ".."
        || session_id.contains(['/', '\\'])
        || Path::new(session_id)
            .file_name()
            .and_then(|name| name.to_str())
            != Some(session_id)
    {
        return Err(CheckpointError::InvalidSessionId(session_id.to_string()));
    }
    Ok(())
}

fn normalize_path(path: &Path) -> Result<PathBuf, CheckpointError> {
    if path.as_os_str().to_string_lossy().trim().is_empty() {
        return Err(CheckpointError::InvalidPath("empty path".into()));
    }
    let cleaned = clean_path(path);
    if cleaned.is_absolute() {
        return Ok(cleaned);
    }
    to_absolute(&cleaned)
        .map_err(|err| CheckpointError::InvalidPath(format!("{}: {err}", path.display())))
}

/// Lexically cleans `path` (removing `.` and collapsing `..` where possible)
/// without touching the filesystem.
fn clean_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !out.has_root() {
                    out.push(Component::ParentDir.as_os_str());
                }
            }
            Component::Normal(segment) => out.push(segment),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn to_absolute(path: &Path) -> io::Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(clean_path(&joined))
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(unix)]
fn file_mode(meta: &fs::Metadata) -> u32 {
    meta.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn file_mode(_meta: &fs::Metadata) -> u32 {
    0
}

/// Returns the permission bits to restore for a recorded pre-turn mode.
///
/// Old or hand-edited state may contain `0`; restoring that literally would
/// leave the file unreadable, so fall back to a conventional default.
fn restore_mode(before_mode: u32) -> u32 {
    #[cfg(unix)]
    {
        let mode = before_mode & 0o777;
        if mode == 0 { 0o644 } else { mode }
    }
    #[cfg(not(unix))]
    {
        before_mode
    }
}

#[cfg(unix)]
fn enforce_private_dir(path: &Path) -> io::Result<()> {
    let meta = fs::metadata(path)?;
    if meta.permissions().mode() & 0o777 != 0o700 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Writes `data` to `path` via a temporary file in the same directory followed
/// by a rename, creating parent directories as needed.
fn write_file_atomic(path: &Path, data: &[u8], mode: u32) -> Result<(), CheckpointError> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".tern-checkpoint-{}", uuid::Uuid::new_v4()));
    let outcome = write_temp_and_rename(&tmp, path, data, mode);
    if outcome.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    outcome.map_err(CheckpointError::from)
}

fn write_temp_and_rename(tmp: &Path, path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(tmp)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    #[cfg(unix)]
    fs::set_permissions(tmp, fs::Permissions::from_mode(mode))?;
    #[cfg(not(unix))]
    let _ = mode;
    fs::rename(tmp, path)
}

/// Timestamp (de)serialization matching Go's `time.RFC3339Nano` JSON form:
/// UTC timestamps with `Z` and trailing zeros trimmed from the fraction.
mod go_timestamp {
    use super::*;

    pub fn serialize<S: Serializer>(
        timestamp: &DateTime<Utc>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format_rfc3339_nano(timestamp))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<DateTime<Utc>, D::Error> {
        let raw = String::deserialize(deserializer)?;
        DateTime::parse_from_rfc3339(&raw)
            .map(|timestamp| timestamp.with_timezone(&Utc))
            .map_err(serde::de::Error::custom)
    }

    fn format_rfc3339_nano(timestamp: &DateTime<Utc>) -> String {
        let mut out = timestamp.to_rfc3339_opts(SecondsFormat::Nanos, true);
        if let Some(dot) = out.find('.') {
            let zulu = out.len() - 1;
            let mut end = zulu;
            while end > dot + 1 && out.as_bytes()[end - 1] == b'0' {
                end -= 1;
            }
            out.replace_range(end..zulu, "");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    struct Fixture {
        _root: TempDir,
        store: Store,
        work: PathBuf,
    }

    fn test_store(session_id: &str) -> Fixture {
        let root = TempDir::new().unwrap();
        let work = root.path().join("workspace");
        fs::create_dir_all(&work).unwrap();
        let store = Store::new(root.path().join("checkpoints"), session_id).unwrap();
        Fixture {
            _root: root,
            store,
            work,
        }
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(not(unix))]
    fn set_mode(_path: &Path, _mode: u32) {}

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn write_test_file(path: &Path, content: &str, mode: u32) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
        set_mode(path, mode);
    }

    fn read_test_file(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
    }

    fn hash_of(content: &str) -> String {
        hex::encode(Sha256::digest(content.as_bytes()))
    }

    fn require_contains(paths: &[PathBuf], want: &Path) {
        assert!(
            paths.iter().any(|path| path == want),
            "expected {want:?} in {paths:?}"
        );
    }

    fn require_not_contains(paths: &[PathBuf], unwanted: &Path) {
        assert!(
            !paths.iter().any(|path| path == unwanted),
            "did not expect {unwanted:?} in {paths:?}"
        );
    }

    fn require_no_file(path: &Path) {
        let absent = fs::metadata(path).is_err_and(|err| err.kind() == io::ErrorKind::NotFound);
        assert!(absent, "expected {} to be absent", path.display());
    }

    #[test]
    fn undo_restores_modified_file_across_turns() {
        let fixture = test_store("session-1");
        let store = &fixture.store;
        let file = fixture.work.join("a.txt");
        write_test_file(&file, "v0", 0o640);

        let turn1 = store.begin_turn(1, "first edit");
        assert_eq!(turn1.turn_id(), 1);
        assert_eq!(turn1.summary(), "first edit");
        assert!(turn1.timestamp().timestamp() > 0);
        turn1.record_before(&file).unwrap();
        write_test_file(&file, "v1", 0o640);
        turn1.commit().unwrap();

        let records = turn1.records();
        let record = &records[0];
        assert_eq!(record.path, file);
        assert!(record.existed_before);
        assert_eq!(record.before_hash, hash_of("v0"));
        assert!(record.existed_after);
        assert_eq!(record.after_hash, hash_of("v1"));
        #[cfg(unix)]
        {
            assert_eq!(record.before_mode, 0o640);
            assert_eq!(record.after_mode, 0o640);
        }

        let turn2 = store.begin_turn(2, "second edit");
        turn2.record_before(&file).unwrap();
        write_test_file(&file, "v2", 0o600);
        turn2.commit().unwrap();

        let list = store.list();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].turn_id, 1);
        assert_eq!(list[0].summary, "first edit");
        assert_eq!(list[0].file_count, 1);
        assert_eq!(list[0].paths.len(), 1);
        assert_eq!(list[1].turn_id, 2);
        assert_eq!(list[1].summary, "second edit");
        assert_eq!(list[1].file_count, 1);

        let result = store.undo().unwrap();
        require_contains(&result.restored, &file);
        assert_eq!(read_test_file(&file), "v1");
        #[cfg(unix)]
        assert_eq!(mode_of(&file), 0o640);
        let list = store.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].turn_id, 1);

        let result = store.undo().unwrap();
        require_contains(&result.restored, &file);
        assert_eq!(read_test_file(&file), "v0");
        assert!(store.list().is_empty());

        assert!(matches!(store.undo(), Err(CheckpointError::NoTurns)));
    }

    #[test]
    fn undo_deletes_created_file() {
        let fixture = test_store("create");
        let store = &fixture.store;
        let file = fixture.work.join("nested").join("new.txt");

        let turn = store.begin_turn(1, "create file");
        turn.record_before(&file).unwrap();
        write_test_file(&file, "brand new", 0o644);
        turn.commit().unwrap();

        let records = turn.records();
        let record = &records[0];
        assert!(!record.existed_before);
        assert!(record.before_hash.is_empty());
        assert_eq!(record.before_mode, 0);
        assert!(record.existed_after);
        assert_eq!(record.after_hash, hash_of("brand new"));

        let result = store.undo().unwrap();
        require_contains(&result.deleted, &file);
        require_not_contains(&result.restored, &file);
        require_no_file(&file);
        assert!(store.list().is_empty());
    }

    #[test]
    fn undo_restores_deleted_file_and_mode() {
        let fixture = test_store("delete");
        let store = &fixture.store;
        let file = fixture.work.join("gone.txt");
        write_test_file(&file, "important contents", 0o640);

        let turn = store.begin_turn(1, "delete file");
        turn.record_before(&file).unwrap();
        fs::remove_file(&file).unwrap();
        turn.commit().unwrap();

        let records = turn.records();
        let record = &records[0];
        assert!(record.existed_before);
        assert_eq!(record.before_hash, hash_of("important contents"));
        assert!(!record.existed_after);
        assert!(record.after_hash.is_empty());
        assert_eq!(record.after_mode, 0);

        let result = store.undo().unwrap();
        require_contains(&result.restored, &file);
        require_not_contains(&result.deleted, &file);
        assert_eq!(read_test_file(&file), "important contents");
        #[cfg(unix)]
        assert_eq!(mode_of(&file), 0o640);
    }

    #[cfg(unix)]
    #[test]
    fn undo_defaults_zero_before_mode_to_readable() {
        let fixture = test_store("zero-mode");
        let store = &fixture.store;
        let file = fixture.work.join("zero.txt");
        write_test_file(&file, "before", 0o600);

        let turn = store.begin_turn(1, "zero mode");
        turn.record_before(&file).unwrap();
        write_test_file(&file, "after", 0o600);
        turn.commit().unwrap();

        // Simulate legacy/hand-edited state that recorded no mode at all.
        {
            let mut state = lock(&store.inner.state);
            state.turns[0].records[0].before_mode = 0;
            store.inner.persist_turns(&state.turns).unwrap();
        }
        write_test_file(&file, "changed", 0o600);

        let result = store.undo().unwrap();
        require_contains(&result.restored, &file);
        assert_eq!(read_test_file(&file), "before");
        assert_eq!(mode_of(&file), 0o644);
    }

    #[cfg(unix)]
    #[test]
    fn reopening_a_store_enforces_private_directories() {
        let fixture = test_store("private");
        let dir = fixture.store.dir().to_path_buf();
        let blobs = dir.join(BLOBS_DIR_NAME);
        drop(fixture.store);

        set_mode(&dir, 0o755);
        set_mode(&blobs, 0o755);

        let reopened = Store::new(fixture._root.path().join("checkpoints"), "private").unwrap();
        assert_eq!(mode_of(reopened.dir()), 0o700);
        assert_eq!(mode_of(&reopened.dir().join(BLOBS_DIR_NAME)), 0o700);
        assert_eq!(mode_of(&dir), 0o700);
        assert_eq!(mode_of(&blobs), 0o700);
    }

    #[test]
    fn multiple_edits_same_file_in_one_turn() {
        let fixture = test_store("idempotent");
        let store = &fixture.store;
        let file = fixture.work.join("same.txt");
        write_test_file(&file, "original", 0o644);

        let turn = store.begin_turn(1, "many edits");
        turn.record_before(&file).unwrap();
        write_test_file(&file, "intermediate", 0o644);
        turn.record_before(&file).unwrap();
        write_test_file(&file, "final", 0o644);
        turn.record_before(&file).unwrap();
        turn.commit().unwrap();

        let records = turn.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].before_hash, hash_of("original"));
        assert_eq!(records[0].after_hash, hash_of("final"));

        store.undo().unwrap();
        assert_eq!(read_test_file(&file), "original");
    }

    #[test]
    fn rewind_before_across_turns() {
        let fixture = test_store("rewind-before");
        let store = &fixture.store;
        let file = fixture.work.join("tracked.txt");
        write_test_file(&file, "v0", 0o644);
        let created = fixture.work.join("created-late.txt");

        for turn_id in 1..=3 {
            let turn = store.begin_turn(turn_id, format!("edit {turn_id}"));
            turn.record_before(&file).unwrap();
            write_test_file(&file, &format!("v{turn_id}"), 0o644);
            if turn_id == 3 {
                turn.record_before(&created).unwrap();
                write_test_file(&created, "late", 0o644);
            }
            turn.commit().unwrap();
        }

        let result = store.rewind_before(2).unwrap();
        require_contains(&result.restored, &file);
        require_contains(&result.deleted, &created);
        assert_eq!(read_test_file(&file), "v1");
        require_no_file(&created);
        let list = store.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].turn_id, 1);
        assert_eq!(result.turn_ids, vec![3, 2]);

        let result = store.rewind_before(1).unwrap();
        assert_eq!(result.restored, vec![file.clone()]);
        assert_eq!(read_test_file(&file), "v0");
        assert!(store.list().is_empty());

        let result = store.rewind_before(1).unwrap();
        assert!(result.restored.is_empty());
        assert!(result.deleted.is_empty());
        assert!(result.turn_ids.is_empty());
    }

    #[test]
    fn rewind_after_and_rewind_to() {
        let fixture = test_store("rewind-after");
        let store = &fixture.store;
        let file = fixture.work.join("f.txt");
        write_test_file(&file, "v0", 0o644);

        for turn_id in 1..=3 {
            let turn = store.begin_turn(turn_id, format!("edit {turn_id}"));
            turn.record_before(&file).unwrap();
            write_test_file(&file, &format!("v{turn_id}"), 0o644);
            turn.commit().unwrap();
        }

        let result = store.rewind_after(1).unwrap();
        assert_eq!(result.restored.len(), 1);
        assert_eq!(result.turn_ids.len(), 2);
        assert_eq!(read_test_file(&file), "v1");
        let list = store.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].turn_id, 1);

        let result = store.rewind_after(1).unwrap();
        assert!(result.turn_ids.is_empty());

        let result = store.rewind_to(1).unwrap();
        assert_eq!(result.turn_ids, vec![1]);
        assert_eq!(read_test_file(&file), "v0");
    }

    #[test]
    fn reload_from_disk() {
        let root = TempDir::new().unwrap();
        let base = root.path().join("checkpoints");
        let work = root.path().join("workspace");
        fs::create_dir_all(&work).unwrap();

        let store = Store::new(&base, "reload").unwrap();
        let a = work.join("a.txt");
        let b = work.join("b.txt");
        let c = work.join("c.txt");
        write_test_file(&a, "a0", 0o644);
        write_test_file(&b, "b0", 0o644);

        let turn1 = store.begin_turn(1, "edit a");
        turn1.record_before(&a).unwrap();
        write_test_file(&a, "a1", 0o600);
        turn1.commit().unwrap();

        let turn2 = store.begin_turn(2, "edit b and create c");
        for path in [&b, &c] {
            turn2.record_before(path).unwrap();
        }
        write_test_file(&b, "b1", 0o644);
        write_test_file(&c, "b1", 0o644);
        turn2.commit().unwrap();

        let records = turn2.records();
        assert_eq!(records[1].after_hash, records[0].after_hash);

        let blob_entries = fs::read_dir(base.join("reload").join(BLOBS_DIR_NAME)).unwrap();
        assert_eq!(blob_entries.count(), 4);

        let reloaded = Store::new(&base, "reload").unwrap();
        let list = reloaded.list();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].turn_id, 1);
        assert_eq!(list[0].summary, "edit a");
        assert_eq!(list[0].file_count, 1);
        assert_eq!(list[1].turn_id, 2);
        assert_eq!(list[1].summary, "edit b and create c");
        assert_eq!(list[1].file_count, 2);
        assert_eq!(list[0].timestamp, *turn1.timestamp());

        // Commit on the reloaded store must not duplicate history.
        let turn3 = reloaded.begin_turn(3, "noop");
        turn3.commit().unwrap();
        assert_eq!(reloaded.list().len(), 3);
        reloaded.rewind_before(3).unwrap();

        // Undo using the reloaded records and blobs.
        let result = reloaded.undo().unwrap();
        require_contains(&result.restored, &b);
        require_contains(&result.deleted, &c);
        assert_eq!(read_test_file(&b), "b0");
        assert_eq!(read_test_file(&a), "a1");
        require_no_file(&c);

        let list = reloaded.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].turn_id, 1);

        // The truncated history is persisted too.
        let again = Store::new(&base, "reload").unwrap();
        let list = again.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].turn_id, 1);
    }

    #[test]
    fn turn_mutation_after_commit_rejected() {
        let fixture = test_store("errors");
        let store = &fixture.store;
        let file = fixture.work.join("x.txt");
        write_test_file(&file, "x", 0o644);

        let turn = store.begin_turn(1, "commit");
        turn.record_before(&file).unwrap();
        turn.commit().unwrap();
        assert!(matches!(
            turn.record_before(&file),
            Err(CheckpointError::TurnCommitted)
        ));
        assert!(matches!(turn.commit(), Err(CheckpointError::TurnCommitted)));
    }

    #[test]
    fn validation_and_errors() {
        let root = TempDir::new().unwrap();
        let base = root.path().join("checkpoints");
        for session_id in ["", ".", "..", "../escape", "a/b", "a\\b"] {
            assert!(
                matches!(
                    Store::new(&base, session_id),
                    Err(CheckpointError::InvalidSessionId(_))
                ),
                "NewStore(session={session_id:?}) should be rejected"
            );
        }
        assert!(matches!(
            Store::new("", "ok"),
            Err(CheckpointError::InvalidPath(_))
        ));

        let fixture = test_store("validation");
        let store = &fixture.store;
        let detached = TurnSnapshot::detached(1);
        assert!(matches!(
            commit_turn(&detached),
            Err(CheckpointError::DetachedTurn)
        ));
        assert!(matches!(
            detached.record_before("x"),
            Err(CheckpointError::DetachedTurn)
        ));

        let turn = store.begin_turn(1, "bad");
        assert!(matches!(
            turn.record_before("  "),
            Err(CheckpointError::InvalidPath(_))
        ));
        let dir = fixture.work.join("a-directory");
        fs::create_dir_all(&dir).unwrap();
        assert!(matches!(
            turn.record_before(&dir),
            Err(CheckpointError::NotRegularFile(_))
        ));
        assert_eq!(turn.record_count(), 0);
    }

    #[test]
    fn record_before_relative_path() {
        static CWD_LOCK: Mutex<()> = Mutex::new(());

        let fixture = test_store("relative");
        let store = &fixture.store;
        let work = fixture.work.clone();
        let file = work.join("rel.txt");
        write_test_file(&file, "rel", 0o644);

        let _guard = CWD_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let original = std::env::current_dir().unwrap();
        struct RestoreCwd(PathBuf);
        impl Drop for RestoreCwd {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }
        std::env::set_current_dir(&work).unwrap();
        let _restore = RestoreCwd(original);

        let turn = store.begin_turn(1, "relative");
        turn.record_before("./rel.txt").unwrap();
        let expected = fs::canonicalize(&file).unwrap();
        let records = turn.records();
        let got = fs::canonicalize(&records[0].path).unwrap_or_else(|_| records[0].path.clone());
        assert_eq!(got, expected);

        write_test_file(&file, "changed", 0o644);
        turn.commit().unwrap();
        store.undo().unwrap();
        assert_eq!(read_test_file(&file), "rel");
    }
}
