//! Append-only JSONL session persistence.
//!
//! A [`Store`] owns the `<base_dir>/sessions/` directory. Every transcript is
//! a JSONL file whose first line is a [`SessionMeta`] header; later lines are
//! [`Record`]s. Appends are serialized with an advisory exclusive file lock
//! (`flock` on Unix, `LockFileEx` on Windows via [`fs2`]) and fsynced before
//! returning, so a crash can at worst leave a truncated final line, which the
//! next append repairs.
//!
//! Transcripts may contain untrusted tool output and prompts, so the sessions
//! directory is `0o700` and every transcript file is `0o600` on Unix.
//!
//! # Concurrent use
//!
//! A [`Session`] is cheap to share behind an `Arc`: every mutation takes an
//! internal mutex in addition to the cross-process file lock. Replay reads the
//! file again and therefore never depends on the process that wrote it.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use tern_provider::{Message, Role, Usage};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

/// Name of the sessions directory below the store's base directory.
pub const SESSIONS_DIR_NAME: &str = "sessions";
/// Transcript file extension.
pub const SESSIONS_EXT: &str = ".jsonl";
/// Marker separating a parent session id from a sub-agent id.
pub const SUB_MARKER: &str = ".sub.";

/// Record type discriminator for the session header.
pub const RECORD_META: &str = "meta";
/// Record type discriminator for a chat message.
pub const RECORD_MESSAGE: &str = "message";
/// Record type discriminator for token usage accounting.
pub const RECORD_USAGE: &str = "usage";
/// Record type discriminator for a reversible compaction.
pub const RECORD_COMPACTION: &str = "compaction";
/// Record type discriminator for a sub-agent link.
pub const RECORD_SUBAGENT_LINK: &str = "subagent_link";
/// Record type discriminator for a rename.
pub const RECORD_RENAME: &str = "rename";

/// Errors returned by the session store.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// The store was constructed with an empty base directory.
    #[error("session: empty base dir")]
    EmptyBaseDir,
    /// No transcript exists for the requested session.
    #[error("session: not found")]
    NotFound,
    /// The id would escape the store or produce an ambiguous filename.
    #[error("session: invalid session id: {0:?}")]
    InvalidId(String),
    /// The transcript does not begin with a usable header.
    #[error("session: invalid meta")]
    InvalidMeta,
    /// A transcript with the requested id already exists.
    #[error("session: already exists: {0}")]
    AlreadyExists(String),
    /// A filesystem operation failed.
    #[error("session: {context}: {source}")]
    Io {
        /// What the store was doing when the operation failed.
        context: String,
        /// The underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// A JSONL line could not be decoded. Only interior corruption is an
    /// error; a truncated final line is treated as an interrupted append.
    #[error("session: decode {path}: {source}")]
    Decode {
        /// Transcript that contained the malformed line.
        path: String,
        /// The JSON decoding error.
        #[source]
        source: serde_json::Error,
    },
    /// A record could not be encoded.
    #[error("session: encode record: {0}")]
    Encode(#[from] serde_json::Error),
}

impl SessionError {
    pub(crate) fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }

    /// Whether this error is [`SessionError::NotFound`].
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound)
    }

    /// Whether this error is [`SessionError::InvalidId`].
    pub fn is_invalid_id(&self) -> bool {
        matches!(self, Self::InvalidId(_))
    }

    /// Whether this error is [`SessionError::AlreadyExists`].
    pub fn is_already_exists(&self) -> bool {
        matches!(self, Self::AlreadyExists(_))
    }
}

/// Timestamp (de)serialization that mirrors Go's `time.Time` JSON encoding.
///
/// Timestamps are RFC 3339 strings with trailing fractional zeros trimmed, and
/// Go's zero time (`0001-01-01T00:00:00Z`) is mapped to `None`.
mod ts {
    use chrono::{DateTime, Datelike, Utc};
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn format(timestamp: &DateTime<Utc>) -> String {
        let base = timestamp.format("%Y-%m-%dT%H:%M:%S").to_string();
        let nanos = timestamp.timestamp_subsec_nanos();
        if nanos == 0 {
            return format!("{base}Z");
        }
        let fraction = format!("{nanos:09}");
        format!("{base}.{}Z", fraction.trim_end_matches('0'))
    }

    pub(super) fn parse(raw: &str) -> Result<Option<DateTime<Utc>>, String> {
        if raw.trim().is_empty() {
            return Ok(None);
        }
        let parsed = DateTime::parse_from_rfc3339(raw).map_err(|err| err.to_string())?;
        let utc = parsed.with_timezone(&Utc);
        // Go marshals the zero time as year 1; treat it as "unset".
        if utc.year() <= 1 {
            Ok(None)
        } else {
            Ok(Some(utc))
        }
    }

    pub(super) fn serialize<S: Serializer>(
        value: &Option<DateTime<Utc>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(timestamp) => serializer.serialize_str(&format(timestamp)),
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<DateTime<Utc>>, D::Error> {
        let raw = Option::<String>::deserialize(deserializer)?;
        match raw {
            None => Ok(None),
            Some(raw) => parse(&raw).map_err(D::Error::custom),
        }
    }
}

/// The session header stored in the first JSONL record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMeta {
    /// Session identifier (also the transcript filename stem).
    #[serde(default)]
    pub id: String,
    /// Display name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Model used for the conversation.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// Provider that powered the conversation (`deepseek`, `openai`,
    /// `claude-code`, `ollama`, …).
    ///
    /// Older transcripts predate this field, so it defaults to the empty
    /// string and is only serialized when set. Use
    /// [`SessionMeta::resolved_provider`] to fall back to
    /// [`infer_provider_from_model`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    /// Working directory the session was started in.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub work_dir: String,
    /// Creation timestamp.
    #[serde(default, with = "ts", skip_serializing_if = "Option::is_none")]
    pub created_at: Option<DateTime<Utc>>,
    /// Parent session id for sub-agent transcripts.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub parent_session_id: String,
    /// Parent tool call that spawned a sub-agent transcript.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub parent_tool_call_id: String,
    /// Sub-agent type (for example `explore`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent_type: String,
    /// System prompt captured at session creation.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub system_prompt: String,
}

impl SessionMeta {
    /// Whether the header describes a sub-agent transcript.
    pub fn is_child(&self) -> bool {
        !self.parent_session_id.is_empty()
    }

    /// Records the provider that powers this session.
    pub fn set_provider(&mut self, provider: impl Into<String>) {
        self.provider = provider.into();
    }

    /// Builder-style [`SessionMeta::set_provider`].
    #[must_use]
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.set_provider(provider);
        self
    }

    /// The explicitly recorded provider, or one inferred from the model name
    /// for transcripts that predate the `provider` field.
    pub fn resolved_provider(&self) -> &str {
        if self.provider.trim().is_empty() {
            infer_provider_from_model(&self.model)
        } else {
            self.provider.trim()
        }
    }
}

/// Infers the provider family from a model name.
///
/// Older transcripts and sub-agent headers only carry a model, so analytics
/// group them by this best-effort family. Vendor prefixes (`openai/gpt-4o`,
/// `deepseek-ai/DeepSeek-V3`) are ignored by matching on the last path
/// segment.
///
/// ```
/// use tern_session::infer_provider_from_model;
/// assert_eq!(infer_provider_from_model("deepseek-v4-pro"), "deepseek");
/// assert_eq!(infer_provider_from_model("openai/gpt-4o"), "openai");
/// assert_eq!(infer_provider_from_model("claude-sonnet-4"), "claude");
/// assert_eq!(infer_provider_from_model("qwen2.5-coder"), "local");
/// assert_eq!(infer_provider_from_model("mystery-model"), "other");
/// ```
pub fn infer_provider_from_model(model: &str) -> &'static str {
    let model = model.trim().to_lowercase();
    if model.is_empty() {
        return "other";
    }
    // Drop a vendor/namespace prefix such as `anthropic/` or `openai/`.
    let name = model.rsplit('/').next().unwrap_or(model.as_str()).trim();
    if name.starts_with("deepseek") {
        "deepseek"
    } else if name.starts_with("claude") || name.starts_with("anthropic") {
        "claude"
    } else if name.starts_with("gpt-")
        || name.starts_with("gpt4")
        || name.starts_with("chatgpt")
        || name.starts_with("o1")
        || name.starts_with("o3")
        || name.starts_with("o4")
    {
        "openai"
    } else if name.starts_with("gemini") {
        "gemini"
    } else if name.starts_with("grok") {
        "xai"
    } else if name.starts_with("qwen") || name.starts_with("llama") {
        "local"
    } else {
        "other"
    }
}

/// A reversible context compaction.
///
/// `summary_message` replaces the compacted history and `keep_from_index` is
/// the index into the active message slice at the time of compaction from
/// which messages are retained verbatim:
///
/// ```text
/// active = [summary_message] ++ active[keep_from_index..]
/// ```
///
/// The original message records are never deleted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionEvent {
    /// Message that replaces the compacted history.
    pub summary_message: Message,
    /// Index into the active message slice at compaction time.
    #[serde(default)]
    pub keep_from_index: i64,
    /// Why the compaction happened.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// When the compaction happened.
    #[serde(default, with = "ts", skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<DateTime<Utc>>,
}

/// Links a parent tool call to the child transcript it spawned.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SubagentLink {
    /// Parent tool call id.
    #[serde(default)]
    pub parent_tool_call_id: String,
    /// Sub-agent id (also the suffix of the child transcript id).
    #[serde(default)]
    pub agent_id: String,
    /// Sub-agent type.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent_type: String,
    /// Human-readable description.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Lifecycle status (for example `running` or `done`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    /// Result summary.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    /// Token usage of the sub-agent.
    #[serde(default)]
    pub usage: Usage,
    /// Estimated cost in US dollars.
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub cost_usd: f64,
    /// Wall-clock duration in milliseconds.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub duration_ms: i64,
}

/// Lightweight listing entry returned by [`Store::list`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    /// Session id.
    pub id: String,
    /// Display name (rename record, header name, or derived title).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Model used for the conversation.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// Working directory.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub work_dir: String,
    /// Creation timestamp.
    #[serde(default, with = "ts", skip_serializing_if = "Option::is_none")]
    pub created_at: Option<DateTime<Utc>>,
    /// Timestamp of the newest record.
    #[serde(default, with = "ts", skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
    /// Number of active messages after compactions.
    #[serde(default)]
    pub message_count: usize,
    /// Aggregated usage for this session only (excluding children).
    #[serde(default)]
    pub usage: Usage,
    /// Aggregated cost for this session only (excluding children).
    #[serde(default)]
    pub cost_usd: f64,
    /// Preview of the newest non-empty message.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub preview: String,
}

/// One full-text search result returned by [`Store::search`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchHit {
    /// Session id of the matching parent transcript.
    pub session_id: String,
    /// Display name of the session.
    pub name: String,
    /// Working directory recorded in the session header.
    pub work_dir: String,
    /// Timestamp of the newest record in the transcript.
    pub updated_at: DateTime<Utc>,
    /// Where the first match was found: `name`, `user`, `assistant`, `tool`
    /// or `system`.
    pub role: String,
    /// Clean single-line snippet around the first match.
    pub snippet: String,
    /// Total number of term occurrences across the name and messages.
    pub match_count: usize,
}

/// The on-disk envelope for every JSONL line.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Record {
    /// Record type discriminator, for example [`RECORD_MESSAGE`].
    #[serde(rename = "type")]
    pub record_type: String,
    /// When the record was written.
    #[serde(default, with = "ts", skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<DateTime<Utc>>,
    /// Session header, set on [`RECORD_META`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<SessionMeta>,
    /// Chat message, set on [`RECORD_MESSAGE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    /// Marks untrusted external output (tool, web, sub-agent results).
    #[serde(default, skip_serializing_if = "is_false")]
    pub external: bool,
    /// Token usage, set on [`RECORD_USAGE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Estimated request cost in US dollars.
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub cost_usd: f64,
    /// Hash of the request prefix used for the request.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prefix_hash: String,
    /// Wall-clock request duration in milliseconds.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub duration_ms: i64,
    /// Compaction event, set on [`RECORD_COMPACTION`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionEvent>,
    /// Sub-agent link, set on [`RECORD_SUBAGENT_LINK`].
    #[serde(
        rename = "subagent_link",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub subagent: Option<SubagentLink>,
    /// New display name, set on [`RECORD_RENAME`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rename: String,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

#[derive(Debug)]
struct StoreInner {
    sessions_dir: PathBuf,
}

/// Owns the sessions directory.
#[derive(Debug, Clone)]
pub struct Store {
    inner: Arc<StoreInner>,
}

impl Store {
    /// Creates (if needed) and opens the session store below `base_dir`.
    ///
    /// The sessions directory is created with `0o700` and tightened again if
    /// it already existed, because transcripts can contain untrusted tool
    /// output and prompts.
    pub fn new(base_dir: impl AsRef<Path>) -> Result<Self, SessionError> {
        let base = base_dir.as_ref().to_string_lossy();
        let base = base.trim();
        if base.is_empty() {
            return Err(SessionError::EmptyBaseDir);
        }
        let absolute = absolute_clean(Path::new(base))
            .map_err(|err| SessionError::io("resolve base dir", err))?;
        let sessions_dir = absolute.join(SESSIONS_DIR_NAME);
        create_private_dir(&sessions_dir)
            .map_err(|err| SessionError::io("create sessions dir", err))?;
        secure_private_dir(&sessions_dir)
            .map_err(|err| SessionError::io("secure sessions dir", err))?;
        Ok(Self {
            inner: Arc::new(StoreInner { sessions_dir }),
        })
    }

    /// The absolute sessions directory.
    pub fn dir(&self) -> &Path {
        &self.inner.sessions_dir
    }

    pub(crate) fn sessions_dir(&self) -> &Path {
        self.dir()
    }

    /// The transcript path for a session id.
    ///
    /// The id is not validated here; callers that accept untrusted input go
    /// through [`validate_id`] first.
    pub fn path(&self, session_id: &str) -> PathBuf {
        self.inner
            .sessions_dir
            .join(format!("{session_id}{SESSIONS_EXT}"))
    }

    /// Writes a new parent or child transcript and returns it open.
    ///
    /// A missing id is generated and a missing creation timestamp is set to
    /// now. An invalid or already used id is rejected.
    pub fn create(&self, meta: SessionMeta) -> Result<Session, SessionError> {
        let now = Utc::now();
        let mut meta = meta;
        if meta.created_at.is_none() {
            meta.created_at = Some(now);
        }
        if meta.id.trim().is_empty() {
            meta.id = generate_id(now);
        }
        meta.id = meta.id.trim().to_string();
        validate_id(&meta.id)?;

        let path = self.path(&meta.id);
        let mut file = open_create_exclusive(&path).map_err(|err| {
            if err.kind() == io::ErrorKind::AlreadyExists {
                SessionError::AlreadyExists(meta.id.clone())
            } else {
                SessionError::io(format!("create {}", path.display()), err)
            }
        })?;

        let record = Record {
            record_type: RECORD_META.to_string(),
            timestamp: meta.created_at,
            meta: Some(meta.clone()),
            ..Record::default()
        };
        let written = (|| -> Result<(), SessionError> {
            FileExt::lock_exclusive(&file)
                .map_err(|err| SessionError::io(format!("lock {}", path.display()), err))?;
            let mut line = serde_json::to_vec(&record)?;
            line.push(b'\n');
            file.write_all(&line)
                .map_err(|err| SessionError::io(format!("write meta {}", path.display()), err))?;
            file.sync_all()
                .map_err(|err| SessionError::io(format!("sync meta {}", path.display()), err))
        })();
        let _ = FileExt::unlock(&file);
        drop(file);
        if let Err(err) = written {
            let _ = fs::remove_file(&path);
            return Err(err);
        }

        Ok(Session {
            store: self.clone(),
            meta: meta.clone(),
            path,
            state: Mutex::new(SessionState {
                name: meta.name.clone(),
                provider: meta.provider.clone(),
                updated: meta.created_at,
                ..SessionState::default()
            }),
        })
    }

    /// Reads an existing transcript from disk.
    pub fn open(&self, session_id: &str) -> Result<Session, SessionError> {
        validate_id(session_id)?;
        let path = self.path(session_id);
        let parsed = parse_file(&path)?;
        if !parsed.has_meta {
            return Err(SessionError::InvalidMeta);
        }
        let name = if parsed.name.is_empty() {
            parsed.meta.name.clone()
        } else {
            parsed.name
        };
        Ok(Session {
            store: self.clone(),
            state: Mutex::new(SessionState {
                name,
                provider: parsed.meta.provider.clone(),
                updated: parsed.updated,
                active: parsed.active,
                active_flags: parsed.active_flags,
                usage: parsed.usage,
                cost_usd: parsed.cost_usd,
                subagents: parsed.subagents,
                compactions: parsed.compactions,
            }),
            meta: parsed.meta,
            path,
        })
    }

    /// Finds the most recently updated parent session for `work_dir`.
    ///
    /// When no session matches `work_dir` it falls back to the newest parent
    /// session overall, which is what `--continue` wants. Use
    /// [`Store::latest_for_work_dir`] when a cross-directory fallback would be
    /// wrong (for example `tern undo`).
    pub fn latest(&self, work_dir: &str) -> Result<Session, SessionError> {
        let scanned = self.scan_parents()?;
        let Some(newest) = scanned.first() else {
            return Err(SessionError::NotFound);
        };
        let want = canonical_work_dir(work_dir);
        if !want.as_os_str().is_empty()
            && let Some(found) = scanned
                .iter()
                .find(|candidate| canonical_work_dir(&candidate.meta.work_dir) == want)
        {
            return self.open(&found.meta.id);
        }
        self.open(&newest.meta.id)
    }

    /// Returns the newest parent session whose recorded `work_dir` matches.
    ///
    /// Unlike [`Store::latest`] it never falls back to a session from another
    /// directory: this is the safe lookup for destructive or workspace-scoped
    /// operations.
    pub fn latest_for_work_dir(&self, work_dir: &str) -> Result<Session, SessionError> {
        let scanned = self.scan_parents()?;
        let want = canonical_work_dir(work_dir);
        scanned
            .iter()
            .find(|candidate| canonical_work_dir(&candidate.meta.work_dir) == want)
            .map(|found| self.open(&found.meta.id))
            .unwrap_or(Err(SessionError::NotFound))
    }

    /// Returns parent sessions newest-first.
    ///
    /// A non-empty query filters on a case-insensitive substring of id, name,
    /// work dir and message text.
    pub fn list(&self, query: &str) -> Result<Vec<SessionSummary>, SessionError> {
        let scanned = self.scan_parents()?;
        let query = query.trim().to_lowercase();
        let mut out = Vec::with_capacity(scanned.len());
        for entry in scanned {
            if !query.is_empty() && !entry.matches(&query) {
                continue;
            }
            out.push(SessionSummary {
                id: entry.meta.id.clone(),
                name: entry.display_name(),
                model: entry.meta.model.clone(),
                work_dir: entry.meta.work_dir.clone(),
                created_at: entry.meta.created_at,
                updated_at: entry.updated,
                message_count: entry.active.len(),
                usage: entry.usage.clone(),
                cost_usd: entry.cost_usd,
                preview: entry.preview(),
            });
        }
        Ok(out)
    }

    /// Full-text searches parent sessions.
    ///
    /// The query is split on whitespace into lowercase terms; a session
    /// matches when every term occurs in its display name or replayed
    /// messages (case-insensitive). Results are ordered by total term
    /// occurrences and then by recency. A `work_dir` limits the search to one
    /// workspace, normalized the same way as [`Store::latest_for_work_dir`].
    ///
    /// Child (`.sub.`) transcripts are never returned as top-level hits. A
    /// `limit` of `0` defaults to 25 results.
    pub fn search(
        &self,
        query: &str,
        work_dir: Option<&Path>,
        limit: usize,
    ) -> Result<Vec<SessionSearchHit>, SessionError> {
        let terms: Vec<String> = query
            .split_whitespace()
            .map(|term| term.to_lowercase())
            .collect();
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let limit = if limit == 0 { 25 } else { limit };
        let want_work_dir = work_dir.map(|dir| canonical_work_dir(&dir.to_string_lossy()));

        let mut hits = Vec::new();
        for entry in self.scan_parents()? {
            if let Some(want) = &want_work_dir
                && canonical_work_dir(&entry.meta.work_dir) != *want
            {
                continue;
            }

            // The name participates in the search exactly like a message.
            let name = entry.display_name();
            let mut texts: Vec<(&'static str, String)> = Vec::with_capacity(entry.active.len() + 1);
            texts.push(("name", name.clone()));
            for message in &entry.active {
                texts.push((message.role.as_str(), message_text(message)));
            }

            let mut match_count = 0usize;
            let mut matches_all = true;
            for term in &terms {
                let mut occurrences = 0usize;
                for (_, text) in &texts {
                    occurrences += count_occurrences(text, term);
                }
                if occurrences == 0 {
                    matches_all = false;
                    break;
                }
                match_count += occurrences;
            }
            if !matches_all {
                continue;
            }

            // The first matching text decides the reported role and snippet.
            let Some((role, snippet)) = texts.iter().find_map(|(role, text)| {
                let (start, len) = find_term(text, &terms)?;
                Some((role.to_string(), make_snippet(text, start, len)))
            }) else {
                continue;
            };

            hits.push(SessionSearchHit {
                session_id: entry.meta.id.clone(),
                name,
                work_dir: entry.meta.work_dir.clone(),
                updated_at: entry.updated.unwrap_or(DateTime::<Utc>::MIN_UTC),
                role,
                snippet,
                match_count,
            });
        }

        hits.sort_by(|a, b| {
            b.match_count
                .cmp(&a.match_count)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        hits.truncate(limit);
        Ok(hits)
    }

    /// Copies a transcript (and its child transcripts) to a fresh session id.
    pub fn fork(&self, session_id: &str, new_name: &str) -> Result<Session, SessionError> {
        validate_id(session_id)?;
        let source = self.path(session_id);
        let parsed = parse_file(&source)?;
        if !parsed.has_meta {
            return Err(SessionError::InvalidMeta);
        }

        let now = Utc::now();
        let mut new_id = generate_id(now);
        while self.path(&new_id).exists() {
            new_id = generate_id(Utc::now());
        }

        let mut parent_meta = parsed.meta.clone();
        parent_meta.id = new_id.clone();
        parent_meta.created_at = Some(now);
        parent_meta.parent_session_id.clear();
        parent_meta.parent_tool_call_id.clear();
        parent_meta.agent_type.clear();
        parent_meta.system_prompt.clear();
        if !new_name.trim().is_empty() {
            parent_meta.name = new_name.to_string();
        } else if !parent_meta.name.is_empty() {
            parent_meta.name = format!("{} (fork)", parent_meta.name);
        }

        let target = self.path(&new_id);
        let fork_meta = parent_meta.clone();
        copy_transcript(&source, &target, move |_| fork_meta.clone())?;

        // A copied rename record would otherwise win over the fork header name.
        if !new_name.trim().is_empty() {
            append_record(
                &target,
                &Record {
                    record_type: RECORD_RENAME.to_string(),
                    timestamp: Some(now),
                    rename: new_name.to_string(),
                    ..Record::default()
                },
            )?;
        }

        // Copy child transcripts, renaming ids so they stay linked to the fork.
        for child_id in self.child_ids(session_id)? {
            let agent_id = child_id
                .strip_prefix(&format!("{session_id}{SUB_MARKER}"))
                .unwrap_or(&child_id)
                .to_string();
            let new_child_id = format!("{new_id}{SUB_MARKER}{agent_id}");
            let source_child = self.path(&child_id);
            let mut child_meta = match parse_file(&source_child) {
                Ok(parsed) if parsed.has_meta => parsed.meta,
                _ => SessionMeta::default(),
            };
            child_meta.id = new_child_id.clone();
            child_meta.parent_session_id = new_id.clone();
            child_meta.created_at = Some(now);
            let transformed = child_meta.clone();
            copy_transcript(&source_child, &self.path(&new_child_id), move |_| {
                transformed.clone()
            })?;
        }

        self.open(&new_id)
    }

    /// Removes a parent transcript and every linked child transcript.
    ///
    /// The session id is validated first so a crafted id cannot escape the
    /// store.
    pub fn delete(&self, session_id: &str) -> Result<(), SessionError> {
        validate_id(session_id)?;
        let path = self.path(session_id);
        match fs::metadata(&path) {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(SessionError::NotFound);
            }
            Err(err) => {
                return Err(SessionError::io(format!("stat {}", path.display()), err));
            }
        }
        for child_id in self.child_ids(session_id)? {
            match fs::remove_file(self.path(&child_id)) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(SessionError::io(format!("delete {child_id}"), err));
                }
            }
        }
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(SessionError::io(format!("delete {session_id}"), err)),
        }
    }

    /// Appends a rename record to the transcript.
    pub fn rename(&self, session_id: &str, name: &str) -> Result<(), SessionError> {
        self.open(session_id)?.rename(name)
    }

    /// Returns the ids of every child transcript (including deeper
    /// descendants, whose filenames share the same prefix).
    pub(crate) fn child_ids(&self, parent_id: &str) -> Result<Vec<String>, SessionError> {
        let entries = match fs::read_dir(self.dir()) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(SessionError::io("read dir", err)),
        };
        let prefix = format!("{parent_id}{SUB_MARKER}");
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| SessionError::io("read dir entry", err))?;
            if entry.path().is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !name.starts_with(&prefix) || !name.ends_with(SESSIONS_EXT) {
                continue;
            }
            let id = name.trim_end_matches(SESSIONS_EXT).to_string();
            if id.contains(std::path::MAIN_SEPARATOR) {
                continue;
            }
            ids.push(id);
        }
        ids.sort();
        Ok(ids)
    }

    /// Returns only the immediate child transcripts of `parent_id`.
    ///
    /// [`Store::child_ids`] also returns deeper descendants (their filenames
    /// share the same prefix), so rolling those up recursively would
    /// double-count depth-2+ agents.
    pub(crate) fn direct_child_ids(&self, parent_id: &str) -> Result<Vec<String>, SessionError> {
        let prefix = format!("{parent_id}{SUB_MARKER}");
        Ok(self
            .child_ids(parent_id)?
            .into_iter()
            .filter(|id| {
                let rest = id.strip_prefix(&prefix).unwrap_or(id);
                rest != id && !rest.contains(SUB_MARKER)
            })
            .collect())
    }

    /// Reads all parent transcripts, newest-first.
    fn scan_parents(&self) -> Result<Vec<ScannedSession>, SessionError> {
        let entries = match fs::read_dir(self.dir()) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(SessionError::io("read dir", err)),
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| SessionError::io("read dir entry", err))?;
            if entry.path().is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !name.ends_with(SESSIONS_EXT) || name.contains(SUB_MARKER) {
                continue;
            }
            let id = name.trim_end_matches(SESSIONS_EXT).to_string();
            if validate_id(&id).is_err() {
                continue;
            }
            let parsed = match parse_file(&self.path(&id)) {
                Ok(parsed) if parsed.has_meta && !parsed.meta.is_child() => parsed,
                _ => continue,
            };
            out.push(ScannedSession {
                meta: parsed.meta,
                updated: parsed.updated,
                active: parsed.active,
                usage: parsed.usage,
                cost_usd: parsed.cost_usd,
                name: parsed.name,
            });
        }
        out.sort_by(|a, b| {
            b.updated
                .cmp(&a.updated)
                .then_with(|| b.meta.id.cmp(&a.meta.id))
        });
        Ok(out)
    }
}

/// Parameters for [`Session::create_child`].
#[derive(Debug, Clone, Default)]
pub struct ChildSpec {
    /// Parent tool call that spawned the sub-agent.
    pub parent_tool_call_id: String,
    /// Sub-agent id; must be a valid session id component.
    pub agent_id: String,
    /// Sub-agent type (for example `explore`).
    pub agent_type: String,
    /// Human-readable description, also used as the child display name.
    pub description: String,
    /// System prompt captured for the child transcript.
    pub system_prompt: String,
    /// Model override; defaults to the parent's model.
    pub model: String,
}

#[derive(Debug, Default)]
struct SessionState {
    name: String,
    provider: String,
    updated: Option<DateTime<Utc>>,
    active: Vec<Message>,
    active_flags: Vec<bool>,
    usage: Usage,
    cost_usd: f64,
    subagents: Vec<SubagentLink>,
    compactions: Vec<CompactionEvent>,
}

/// One open transcript. All mutations are safe for concurrent use.
#[derive(Debug)]
pub struct Session {
    store: Store,
    meta: SessionMeta,
    path: PathBuf,
    state: Mutex<SessionState>,
}

impl Session {
    fn lock_state(&self) -> MutexGuard<'_, SessionState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The session identifier.
    pub fn id(&self) -> &str {
        &self.meta.id
    }

    /// The session header.
    pub fn meta(&self) -> &SessionMeta {
        &self.meta
    }

    /// The transcript path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The current display name (including rename records).
    pub fn name(&self) -> String {
        self.lock_state().name.clone()
    }

    /// The provider currently recorded for this session (possibly empty for
    /// older transcripts; see [`SessionMeta::resolved_provider`]).
    pub fn provider(&self) -> String {
        let state = self.lock_state();
        if state.provider.trim().is_empty() {
            self.meta.provider.clone()
        } else {
            state.provider.clone()
        }
    }

    /// Appends an updated header record carrying `provider` and updates the
    /// in-memory value.
    ///
    /// The original header line stays on disk; replay uses the newest meta
    /// record, so the provider survives reopening and forking. [`Session::meta`]
    /// keeps describing the original header for the lifetime of this handle.
    pub fn set_provider(&self, provider: impl Into<String>) -> Result<(), SessionError> {
        let provider = provider.into();
        let mut state = self.lock_state();
        let metadata = SessionMeta {
            provider: provider.clone(),
            ..self.meta.clone()
        };
        let now = Utc::now();
        append_record(
            &self.path,
            &Record {
                record_type: RECORD_META.to_string(),
                timestamp: Some(now),
                meta: Some(metadata),
                ..Record::default()
            },
        )?;
        state.provider = provider;
        state.updated = Some(now);
        Ok(())
    }

    /// The parent session id for child transcripts.
    pub fn parent_session_id(&self) -> &str {
        &self.meta.parent_session_id
    }

    /// Appends a rename record and updates the in-memory display name.
    pub fn rename(&self, name: impl Into<String>) -> Result<(), SessionError> {
        let name = name.into();
        let mut state = self.lock_state();
        let now = Utc::now();
        append_record(
            &self.path,
            &Record {
                record_type: RECORD_RENAME.to_string(),
                timestamp: Some(now),
                rename: name.clone(),
                ..Record::default()
            },
        )?;
        state.name = name;
        state.updated = Some(now);
        Ok(())
    }

    /// Appends a message record.
    pub fn append_message(&self, message: Message) -> Result<(), SessionError> {
        self.append_message_external(message, false)
    }

    /// Appends a message and marks it as untrusted external output (tool, web
    /// or sub-agent results).
    ///
    /// The flag is kept on disk next to the message because
    /// [`tern_provider::Message`] has no such field.
    pub fn append_message_external(
        &self,
        message: Message,
        external: bool,
    ) -> Result<(), SessionError> {
        let mut state = self.lock_state();
        let now = Utc::now();
        append_record(
            &self.path,
            &Record {
                record_type: RECORD_MESSAGE.to_string(),
                timestamp: Some(now),
                message: Some(message.clone()),
                external,
                ..Record::default()
            },
        )?;
        state.active.push(message);
        state.active_flags.push(external);
        state.updated = Some(now);
        Ok(())
    }

    /// Records token usage, estimated cost and the request prefix hash.
    pub fn append_usage(
        &self,
        usage: Usage,
        cost_usd: f64,
        prefix_hash: &str,
    ) -> Result<(), SessionError> {
        self.append_usage_with_duration(usage, cost_usd, prefix_hash, Duration::ZERO)
    }

    /// Records usage plus the wall-clock time the request took.
    ///
    /// A non-positive duration is omitted so older records stay readable.
    pub fn append_usage_with_duration(
        &self,
        usage: Usage,
        cost_usd: f64,
        prefix_hash: &str,
        duration: Duration,
    ) -> Result<(), SessionError> {
        let mut state = self.lock_state();
        let now = Utc::now();
        let duration_ms = if duration.is_zero() {
            0
        } else {
            i64::try_from(duration.as_millis())
                .unwrap_or(i64::MAX)
                .max(1)
        };
        append_record(
            &self.path,
            &Record {
                record_type: RECORD_USAGE.to_string(),
                timestamp: Some(now),
                usage: Some(usage.clone()),
                cost_usd,
                prefix_hash: prefix_hash.to_string(),
                duration_ms,
                ..Record::default()
            },
        )?;
        state.usage = add_usage(&state.usage, &usage);
        state.cost_usd += cost_usd;
        state.updated = Some(now);
        Ok(())
    }

    /// Records a reversible compaction event and applies it to the active
    /// in-memory view. Original message records stay on disk.
    pub fn append_compaction(&self, event: CompactionEvent) -> Result<(), SessionError> {
        let mut state = self.lock_state();
        let mut event = event;
        if event.timestamp.is_none() {
            event.timestamp = Some(Utc::now());
        }
        append_record(
            &self.path,
            &Record {
                record_type: RECORD_COMPACTION.to_string(),
                timestamp: event.timestamp,
                compaction: Some(event.clone()),
                ..Record::default()
            },
        )?;
        state.active = apply_compaction(&state.active, &event);
        state.active_flags = apply_compaction_flags(&state.active_flags, &event);
        state.compactions.push(event.clone());
        state.updated = event.timestamp;
        Ok(())
    }

    /// Records or updates the status of a child agent.
    pub fn append_subagent_link(&self, link: SubagentLink) -> Result<(), SessionError> {
        let mut state = self.lock_state();
        let now = Utc::now();
        append_record(
            &self.path,
            &Record {
                record_type: RECORD_SUBAGENT_LINK.to_string(),
                timestamp: Some(now),
                subagent: Some(link.clone()),
                ..Record::default()
            },
        )?;
        if let Some(existing) = state
            .subagents
            .iter_mut()
            .find(|existing| existing.agent_id == link.agent_id)
        {
            *existing = link;
        } else {
            state.subagents.push(link);
        }
        state.updated = Some(now);
        Ok(())
    }

    /// Creates a sub-agent transcript linked to the spawning tool call.
    pub fn create_child(&self, spec: ChildSpec) -> Result<Session, SessionError> {
        let agent_id = spec.agent_id.trim().to_string();
        validate_id(&agent_id)?;

        let parent_id = self.meta.id.clone();
        let model = if spec.model.trim().is_empty() {
            self.meta.model.clone()
        } else {
            spec.model.clone()
        };
        let meta = SessionMeta {
            id: format!("{parent_id}{SUB_MARKER}{agent_id}"),
            name: spec.description.clone(),
            model,
            provider: self.meta.provider.clone(),
            work_dir: self.meta.work_dir.clone(),
            created_at: Some(Utc::now()),
            parent_session_id: parent_id,
            parent_tool_call_id: spec.parent_tool_call_id.clone(),
            agent_type: spec.agent_type.clone(),
            system_prompt: spec.system_prompt.clone(),
        };
        let child = self.store.create(meta)?;
        self.append_subagent_link(SubagentLink {
            parent_tool_call_id: spec.parent_tool_call_id,
            agent_id,
            agent_type: spec.agent_type,
            description: spec.description,
            status: "running".to_string(),
            ..SubagentLink::default()
        })?;
        Ok(child)
    }

    /// Opens every child transcript of this session.
    pub fn list_children(&self) -> Result<Vec<Session>, SessionError> {
        let ids = self.store.child_ids(&self.meta.id)?;
        let mut children = Vec::with_capacity(ids.len());
        for id in ids {
            children.push(self.store.open(&id)?);
        }
        Ok(children)
    }

    /// Rebuilds the active message slice from the JSONL file on disk,
    /// applying compaction records while leaving originals untouched.
    pub fn replay_messages(&self) -> Vec<Message> {
        let state = self.lock_state();
        match parse_file(&self.path) {
            Ok(parsed) => parsed.active,
            // Fall back to the in-memory view; the file was readable at open.
            Err(_) => state.active.clone(),
        }
    }

    /// Replays messages and their external-output flags.
    pub fn replay_messages_with_flags(&self) -> (Vec<Message>, Vec<bool>) {
        let state = self.lock_state();
        match parse_file(&self.path) {
            Ok(parsed) => (parsed.active, parsed.active_flags),
            Err(_) => (state.active.clone(), state.active_flags.clone()),
        }
    }

    /// Rolls up this session's usage/cost plus every descendant child.
    ///
    /// Each descendant contributes its own usage exactly once: a depth-2
    /// sub-agent is counted through its direct parent, never again at the
    /// root.
    pub fn total_usage(&self) -> (Usage, f64) {
        let (mut usage, mut cost) = {
            let state = self.lock_state();
            (state.usage.clone(), state.cost_usd)
        };
        let children = match self.store.direct_child_ids(&self.meta.id) {
            Ok(children) => children,
            Err(_) => return (usage, cost),
        };
        for child_id in children {
            let Ok(child) = self.store.open(&child_id) else {
                continue;
            };
            let (child_usage, child_cost) = child.total_usage();
            usage = add_usage(&usage, &child_usage);
            cost += child_cost;
        }
        (usage, cost)
    }

    /// This session's own usage and cost, excluding children.
    pub fn usage(&self) -> (Usage, f64) {
        let state = self.lock_state();
        (state.usage.clone(), state.cost_usd)
    }

    /// A copy of the recorded sub-agent links.
    pub fn subagents(&self) -> Vec<SubagentLink> {
        self.lock_state().subagents.clone()
    }

    /// A copy of the applied compaction events.
    pub fn compactions(&self) -> Vec<CompactionEvent> {
        self.lock_state().compactions.clone()
    }

    /// Rewinds the transcript to the start of `turn`.
    ///
    /// A turn begins at each user message, so `turn = 0` addresses the first
    /// user turn and `turn = 1` the second. Every message, usage, compaction
    /// and sub-agent-link record written from that point on is dropped;
    /// records before it, the header, and rename records are preserved. The
    /// file is rewritten atomically and the in-memory view is reloaded.
    ///
    /// `turn` at or past the number of user turns is a no-op. Returns the
    /// number of records removed.
    pub fn truncate_to_turn(&self, turn: usize) -> Result<usize, SessionError> {
        let mut state = self.lock_state();
        // Best-effort cross-process lock: a concurrent append either lands
        // before the rewrite or blocks until the replacement file is in place.
        let mut lock = File::open(&self.path).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                SessionError::NotFound
            } else {
                SessionError::io(format!("open {}", self.path.display()), err)
            }
        })?;
        FileExt::lock_exclusive(&lock)
            .map_err(|err| SessionError::io(format!("lock {}", self.path.display()), err))?;
        let mut data = Vec::new();
        lock.read_to_end(&mut data)
            .map_err(|err| SessionError::io(format!("read {}", self.path.display()), err))?;

        let mut line_count = 0usize;
        let mut user_count = 0usize;
        let mut boundary: Option<usize> = None;
        for line in data.split_inclusive(|byte| *byte == b'\n') {
            let index = line_count;
            line_count += 1;
            if boundary.is_some() {
                continue;
            }
            if line_is_user_message(line) {
                if user_count == turn {
                    boundary = Some(index);
                }
                user_count += 1;
            }
        }
        let Some(boundary) = boundary else {
            let _ = FileExt::unlock(&lock);
            return Ok(0);
        };

        let mut kept: Vec<&[u8]> = Vec::with_capacity(line_count);
        let mut dropped = 0usize;
        for (index, line) in data.split_inclusive(|byte| *byte == b'\n').enumerate() {
            if index < boundary || line_is_metadata(line) {
                kept.push(line);
            } else {
                dropped += 1;
            }
        }
        if dropped == 0 {
            let _ = FileExt::unlock(&lock);
            return Ok(0);
        }

        let mut rewritten = Vec::with_capacity(data.len());
        for line in &kept {
            rewritten.extend_from_slice(line);
        }
        let _ = FileExt::unlock(&lock);
        drop(lock);
        rewrite_transcript(&self.path, &rewritten)?;
        reload_state(&self.path, &mut state)?;
        Ok(dropped)
    }
}

fn line_is_user_message(line: &[u8]) -> bool {
    let trimmed = trim_ascii(line);
    if trimmed.is_empty() {
        return false;
    }
    let Ok(record) = serde_json::from_slice::<Record>(trimmed) else {
        return false;
    };
    record.record_type == RECORD_MESSAGE
        && record
            .message
            .is_some_and(|message| message.role == Role::User)
}

/// Header updates and renames are metadata, not conversation content, so a
/// rewind preserves them.
fn line_is_metadata(line: &[u8]) -> bool {
    let trimmed = trim_ascii(line);
    if trimmed.is_empty() {
        return false;
    }
    serde_json::from_slice::<Record>(trimmed).is_ok_and(|record| {
        record.record_type == RECORD_RENAME || record.record_type == RECORD_META
    })
}

fn reload_state(path: &Path, state: &mut SessionState) -> Result<(), SessionError> {
    let parsed = parse_file(path)?;
    state.name = if parsed.name.is_empty() {
        parsed.meta.name.clone()
    } else {
        parsed.name
    };
    state.provider = parsed.meta.provider.clone();
    state.updated = parsed.updated;
    state.active = parsed.active;
    state.active_flags = parsed.active_flags;
    state.usage = parsed.usage;
    state.cost_usd = parsed.cost_usd;
    state.subagents = parsed.subagents;
    state.compactions = parsed.compactions;
    Ok(())
}

/// Atomically replaces `path` with `contents`.
fn rewrite_transcript(path: &Path, contents: &[u8]) -> Result<(), SessionError> {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "session.jsonl".to_string());
    let temp = path.with_file_name(format!("{file_name}.tmp-{}", uuid::Uuid::new_v4().simple()));
    let written = (|| -> Result<(), SessionError> {
        let mut file = open_create_exclusive(&temp)
            .map_err(|err| SessionError::io(format!("create {}", temp.display()), err))?;
        file.write_all(contents)
            .map_err(|err| SessionError::io(format!("write {}", temp.display()), err))?;
        file.sync_all()
            .map_err(|err| SessionError::io(format!("sync {}", temp.display()), err))
    })();
    if let Err(err) = written {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }
    fs::rename(&temp, path)
        .map_err(|err| SessionError::io(format!("replace {}", path.display()), err))
}

#[derive(Debug, Default)]
struct ParsedFile {
    has_meta: bool,
    meta: SessionMeta,
    active: Vec<Message>,
    active_flags: Vec<bool>,
    all_messages: Vec<Message>,
    all_flags: Vec<bool>,
    usage: Usage,
    cost_usd: f64,
    subagents: Vec<SubagentLink>,
    compactions: Vec<CompactionEvent>,
    name: String,
    updated: Option<DateTime<Utc>>,
}

/// Streams one JSON record per line to `f`.
///
/// A final line that is not newline-terminated and does not parse is treated
/// as a truncated tail from an interrupted append and skipped; corruption
/// anywhere else is an error so real damage is not silently hidden.
pub(crate) fn read_record_lines<R: Read>(
    reader: R,
    path: &Path,
    mut f: impl FnMut(Record) -> Result<(), SessionError>,
) -> Result<(), SessionError> {
    let mut reader = BufReader::with_capacity(1 << 16, reader);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .map_err(|err| SessionError::io(format!("read {}", path.display()), err))?;
        if read == 0 {
            return Ok(());
        }
        let terminated = line.last() == Some(&b'\n');
        let trimmed = trim_ascii(&line);
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_slice::<Record>(trimmed) {
            Ok(record) => f(record)?,
            Err(_) if !terminated => return Ok(()),
            Err(source) => {
                return Err(SessionError::Decode {
                    path: path.display().to_string(),
                    source,
                });
            }
        }
    }
}

fn parse_file(path: &Path) -> Result<ParsedFile, SessionError> {
    let file = File::open(path).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            SessionError::NotFound
        } else {
            SessionError::io(format!("open {}", path.display()), err)
        }
    })?;
    let modified = file
        .metadata()
        .ok()
        .and_then(|meta| meta.modified().ok())
        .map(DateTime::<Utc>::from);

    let mut parsed = ParsedFile::default();
    read_record_lines(&file, path, |record| {
        let Record {
            record_type,
            timestamp,
            meta,
            message,
            external,
            usage,
            cost_usd,
            compaction,
            subagent,
            rename,
            ..
        } = record;
        match record_type.as_str() {
            RECORD_META => {
                if let Some(meta) = meta {
                    if meta.created_at > parsed.updated {
                        parsed.updated = meta.created_at;
                    }
                    parsed.name = meta.name.clone();
                    parsed.meta = meta;
                    parsed.has_meta = true;
                }
            }
            RECORD_MESSAGE => {
                if let Some(message) = message {
                    parsed.all_messages.push(message.clone());
                    parsed.all_flags.push(external);
                    parsed.active.push(message);
                    parsed.active_flags.push(external);
                }
            }
            RECORD_USAGE => {
                if let Some(usage) = usage {
                    parsed.usage = add_usage(&parsed.usage, &usage);
                    parsed.cost_usd += cost_usd;
                }
            }
            RECORD_COMPACTION => {
                if let Some(event) = compaction {
                    parsed.active = apply_compaction(&parsed.active, &event);
                    parsed.active_flags = apply_compaction_flags(&parsed.active_flags, &event);
                    parsed.compactions.push(event);
                }
            }
            RECORD_SUBAGENT_LINK => {
                if let Some(link) = subagent {
                    if let Some(existing) = parsed
                        .subagents
                        .iter_mut()
                        .find(|existing| existing.agent_id == link.agent_id)
                    {
                        *existing = link;
                    } else {
                        parsed.subagents.push(link);
                    }
                }
            }
            RECORD_RENAME => parsed.name = rename,
            _ => {}
        }
        if timestamp > parsed.updated {
            parsed.updated = timestamp;
        }
        Ok(())
    })?;
    if parsed.updated.is_none() {
        parsed.updated = modified;
    }
    Ok(parsed)
}

/// Applies the reversible active-view transform.
fn apply_compaction(active: &[Message], event: &CompactionEvent) -> Vec<Message> {
    let keep = event.keep_from_index.max(0) as usize;
    let keep = keep.min(active.len());
    let mut out = Vec::with_capacity(1 + active.len() - keep);
    out.push(event.summary_message.clone());
    out.extend_from_slice(&active[keep..]);
    out
}

/// Mirrors [`apply_compaction`] for external-output flags.
///
/// Compaction only ever keeps a suffix of the active slice, so the retained
/// flags are derived from the previous active flag slice.
fn apply_compaction_flags(active_flags: &[bool], event: &CompactionEvent) -> Vec<bool> {
    let keep = event.keep_from_index.max(0) as usize;
    let keep = keep.min(active_flags.len());
    let mut out = Vec::with_capacity(1 + active_flags.len() - keep);
    out.push(false); // The summary is generated, not external.
    out.extend_from_slice(&active_flags[keep..]);
    out
}

pub(crate) fn add_usage(left: &Usage, right: &Usage) -> Usage {
    Usage {
        prompt_tokens: left.prompt_tokens.saturating_add(right.prompt_tokens),
        completion_tokens: left
            .completion_tokens
            .saturating_add(right.completion_tokens),
        total_tokens: left.total_tokens.saturating_add(right.total_tokens),
        prompt_cache_hit_tokens: left
            .prompt_cache_hit_tokens
            .saturating_add(right.prompt_cache_hit_tokens),
        prompt_cache_miss_tokens: left
            .prompt_cache_miss_tokens
            .saturating_add(right.prompt_cache_miss_tokens),
        reasoning_tokens: left.reasoning_tokens.saturating_add(right.reasoning_tokens),
    }
}

// ---------------------------------------------------------------------------
// Disk helpers
// ---------------------------------------------------------------------------

/// Repairs a trailing partial JSONL record left by an interrupted append.
///
/// The next append must never concatenate onto that fragment, or the file
/// would become unparseable. A complete-but-unterminated valid record is
/// simply newline-terminated; an invalid fragment is truncated.
fn ensure_terminated_tail(file: &mut File) -> io::Result<()> {
    let size = file.metadata()?.len();
    if size == 0 {
        return Ok(());
    }
    file.seek(SeekFrom::Start(size - 1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(());
    }

    const CHUNK_SIZE: u64 = 64 * 1024;
    let mut end = size;
    let mut newline_pos: Option<u64> = None;
    while end > 0 && newline_pos.is_none() {
        let start = end.saturating_sub(CHUNK_SIZE);
        let mut chunk = vec![0u8; (end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut chunk)?;
        if let Some(index) = chunk.iter().rposition(|byte| *byte == b'\n') {
            newline_pos = Some(start + index as u64);
        }
        end = start;
    }

    let line_start = newline_pos.map_or(0, |position| position + 1);
    let mut line = vec![0u8; (size - line_start) as usize];
    file.seek(SeekFrom::Start(line_start))?;
    file.read_exact(&mut line)?;
    if serde_json::from_slice::<serde_json::Value>(trim_ascii(&line)).is_ok() {
        file.seek(SeekFrom::End(0))?;
        file.write_all(b"\n")?;
    } else {
        file.set_len(line_start)?;
    }
    Ok(())
}

/// Appends one JSON line and fsyncs it before returning.
pub(crate) fn append_record(path: &Path, record: &Record) -> Result<(), SessionError> {
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');

    let mut file = open_append(path)?;
    FileExt::lock_exclusive(&file)
        .map_err(|err| SessionError::io(format!("lock {}", path.display()), err))?;
    let result = (|| -> Result<(), SessionError> {
        ensure_terminated_tail(&mut file)
            .map_err(|err| SessionError::io(format!("repair {}", path.display()), err))?;
        file.seek(SeekFrom::End(0))
            .map_err(|err| SessionError::io(format!("seek {}", path.display()), err))?;
        file.write_all(&line)
            .map_err(|err| SessionError::io(format!("append {}", path.display()), err))?;
        file.sync_all()
            .map_err(|err| SessionError::io(format!("sync {}", path.display()), err))
    })();
    let unlocked = FileExt::unlock(&file)
        .map_err(|err| SessionError::io(format!("unlock {}", path.display()), err));
    result.and(unlocked)
}

/// Copies `src` to `dst`, replacing the meta record using `transform`.
fn copy_transcript<F>(src: &Path, dst: &Path, mut transform: F) -> Result<(), SessionError>
where
    F: FnMut(&SessionMeta) -> SessionMeta,
{
    let input =
        File::open(src).map_err(|err| SessionError::io(format!("open {}", src.display()), err))?;
    let mut output = open_create_exclusive(dst)
        .map_err(|err| SessionError::io(format!("create {}", dst.display()), err))?;
    FileExt::lock_exclusive(&output)
        .map_err(|err| SessionError::io(format!("lock {}", dst.display()), err))?;

    let mut wrote_meta = false;
    let result = (|| -> Result<(), SessionError> {
        let mut writer = BufWriter::new(&mut output);
        read_record_lines(&input, src, |mut record| {
            if record.record_type == RECORD_META
                && let Some(meta) = record.meta.as_ref()
            {
                let transformed = transform(meta);
                record.timestamp = transformed.created_at;
                record.meta = Some(transformed);
                wrote_meta = true;
            }
            let mut line = serde_json::to_vec(&record)?;
            line.push(b'\n');
            writer
                .write_all(&line)
                .map_err(|err| SessionError::io(format!("write {}", dst.display()), err))
        })?;
        writer
            .flush()
            .map_err(|err| SessionError::io(format!("flush {}", dst.display()), err))
    })();
    let result = match result {
        Ok(()) if !wrote_meta => Err(SessionError::InvalidMeta),
        Ok(()) => output
            .sync_all()
            .map_err(|err| SessionError::io(format!("sync {}", dst.display()), err)),
        Err(err) => Err(err),
    };
    let _ = FileExt::unlock(&output);
    result
}

fn open_create_exclusive(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)
}

fn open_append(path: &Path) -> Result<File, SessionError> {
    let mut options = OpenOptions::new();
    // Avoid O_APPEND so Windows permits `set_len` when repairing a truncated
    // trailing line; callers hold an exclusive lock and seek to EOF explicitly.
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    options.mode(0o600);
    options
        .open(path)
        .map_err(|err| SessionError::io(format!("open append {}", path.display()), err))
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir)
}

fn secure_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        let _ = fs::metadata(dir)?;
    }
    Ok(())
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let Some(first) = bytes.iter().position(|byte| !byte.is_ascii_whitespace()) else {
        return &[];
    };
    let last = bytes
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map_or(first, |index| index + 1);
    &bytes[first..last]
}

/// Lexically cleans a path, removing `.` and collapsing `..` where possible.
fn clean_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn absolute_clean(path: &Path) -> io::Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(clean_lexically(&joined))
}

/// Validates a session id against path traversal and ambiguous filenames.
pub(crate) fn validate_id(id: &str) -> Result<(), SessionError> {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err(SessionError::InvalidId(id.to_string()));
    }
    if trimmed.contains(['/', '\\', '\0']) {
        return Err(SessionError::InvalidId(id.to_string()));
    }
    let path = Path::new(trimmed);
    if path.file_name().and_then(|name| name.to_str()) != Some(trimmed) {
        return Err(SessionError::InvalidId(id.to_string()));
    }
    Ok(())
}

fn generate_id(now: DateTime<Utc>) -> String {
    let random = uuid::Uuid::new_v4().simple().to_string();
    format!("{}-{}", now.format("%Y%m%dT%H%M%S"), &random[..8])
}

/// Canonicalizes a working directory for equality checks.
///
/// The path is resolved absolutely and, when possible, symlinks are followed
/// so the same directory always compares equal regardless of how it was
/// spelled.
fn canonical_work_dir(dir: &str) -> PathBuf {
    let dir = dir.trim();
    if dir.is_empty() {
        return PathBuf::new();
    }
    let absolute = absolute_clean(Path::new(dir)).unwrap_or_else(|_| PathBuf::from(dir));
    fs::canonicalize(&absolute).unwrap_or(absolute)
}

#[derive(Debug)]
struct ScannedSession {
    meta: SessionMeta,
    updated: Option<DateTime<Utc>>,
    active: Vec<Message>,
    usage: Usage,
    cost_usd: f64,
    name: String,
}

impl ScannedSession {
    fn display_name(&self) -> String {
        if !self.name.is_empty() {
            return self.name.clone();
        }
        if !self.meta.name.is_empty() {
            return self.meta.name.clone();
        }
        derive_friendly_title(&self.active)
    }

    fn preview(&self) -> String {
        for message in self.active.iter().rev() {
            let mut text = message.content.clone();
            if text.is_empty() {
                for part in &message.parts {
                    if !part.text.is_empty() {
                        text.push_str(&part.text);
                    }
                }
            }
            let text = text.trim();
            if !text.is_empty() {
                let flattened = text.split_whitespace().collect::<Vec<_>>().join(" ");
                let chars: Vec<char> = flattened.chars().collect();
                if chars.len() > 160 {
                    let truncated: String = chars[..160].iter().collect();
                    return format!("{truncated}…");
                }
                return flattened;
            }
        }
        String::new()
    }

    fn matches(&self, query: &str) -> bool {
        if self.meta.id.to_lowercase().contains(query)
            || self.display_name().to_lowercase().contains(query)
            || self.meta.work_dir.to_lowercase().contains(query)
        {
            return true;
        }
        self.active
            .iter()
            .any(|message| message_text(message).to_lowercase().contains(query))
    }
}

/// Builds a concise, human-friendly session title from the first non-empty
/// user message so unnamed sessions are easy to recognize later.
fn derive_friendly_title(messages: &[Message]) -> String {
    const MAX_LEN: usize = 48;
    for message in messages {
        if message.role != Role::User {
            continue;
        }
        let mut text = message.content.clone();
        if text.is_empty() {
            for part in &message.parts {
                if !part.text.is_empty() {
                    text.push(' ');
                    text.push_str(&part.text);
                }
            }
        }
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            continue;
        }
        let chars: Vec<char> = text.chars().collect();
        if chars.len() <= MAX_LEN {
            return text;
        }
        // Trim cleanly at a word boundary when possible.
        let mut cut = MAX_LEN;
        while cut > 24 && chars[cut] != ' ' {
            cut -= 1;
        }
        if cut <= 24 {
            cut = MAX_LEN;
        }
        let prefix: String = chars[..cut].iter().collect();
        return format!(
            "{}…",
            prefix.trim_end_matches([' ', '.', ',', ';', ':', '-'])
        );
    }
    String::new()
}

fn message_text(message: &Message) -> String {
    let mut text = String::new();
    text.push_str(&message.content);
    text.push_str(&message.reasoning_content);
    for part in &message.parts {
        if !part.text.is_empty() {
            text.push_str(&part.text);
        }
        if let Some(image) = &part.image_url {
            text.push_str(&image.url);
        }
    }
    for call in &message.tool_calls {
        text.push_str(&call.function.name);
        text.push_str(&call.function.arguments);
    }
    text
}

/// Counts non-overlapping case-insensitive occurrences of `term`.
fn count_occurrences(text: &str, term: &str) -> usize {
    if term.is_empty() {
        return 0;
    }
    text.to_lowercase().matches(term).count()
}

/// Finds the earliest occurrence of any term and returns the byte offset and
/// byte length of the match in `text`.
fn find_term(text: &str, terms: &[String]) -> Option<(usize, usize)> {
    let lowered = text.to_lowercase();
    let mut best: Option<(usize, usize)> = None;
    for term in terms {
        if term.is_empty() {
            continue;
        }
        if let Some(index) = lowered.find(term.as_str())
            && best.is_none_or(|(current, _)| index < current)
        {
            best = Some((index, term.len()));
        }
    }
    let (index, len) = best?;
    let start = lower_byte_to_original(text, index)?;
    let end = lower_byte_to_original(text, index + len).unwrap_or(text.len());
    Some((start, end.saturating_sub(start)))
}

/// Maps a byte offset in `text.to_lowercase()` back to `text`.
///
/// Lowercasing can change a character's UTF-8 width, so the offset is mapped
/// to the start of the originating character.
fn lower_byte_to_original(text: &str, index: usize) -> Option<usize> {
    if index == 0 {
        return Some(0);
    }
    let mut lowered_pos = 0usize;
    for (offset, ch) in text.char_indices() {
        if lowered_pos >= index {
            return Some(offset);
        }
        lowered_pos += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
    }
    if lowered_pos >= index {
        Some(text.len())
    } else {
        None
    }
}

/// Builds a clean single-line snippet around a match.
fn make_snippet(text: &str, start: usize, len: usize) -> String {
    const MAX: usize = 160;
    const LEAD: usize = 48;

    let chars: Vec<char> = text.chars().collect();
    let start_char = text[..start].chars().count();
    let end_char = start_char + text[start..start + len].chars().count();
    let mut from = start_char.saturating_sub(LEAD);
    let to = end_char.max(from + MAX).min(chars.len());
    // Pull the window back so a short tail does not produce a stub.
    if to == chars.len() && to - from > MAX {
        from = (to - MAX).min(start_char);
    }

    let window: String = chars[from..to].iter().collect();
    let mut flat = window.split_whitespace().collect::<Vec<_>>().join(" ");
    let flat_chars: Vec<char> = flat.chars().collect();
    if flat_chars.len() > MAX {
        flat = flat_chars[..MAX].iter().collect();
    }

    let mut out = String::new();
    if from > 0 {
        out.push('…');
    }
    out.push_str(&flat);
    if to < chars.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use tern_provider::{Message, ToolCall, Usage};

    use super::*;
    use crate::test_util::{
        canonical_bytes, must_append, must_create, new_store, seed_conversation, test_tools,
    };

    fn base_meta(name: &str, model: &str, work_dir: &str) -> SessionMeta {
        SessionMeta {
            name: name.to_string(),
            model: model.to_string(),
            work_dir: work_dir.to_string(),
            ..SessionMeta::default()
        }
    }

    fn usage(prompt: usize, completion: usize, total: usize) -> Usage {
        Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: total,
            ..Usage::default()
        }
    }

    #[test]
    fn create_append_reopen_byte_identical() {
        let (_dir, store) = new_store();
        let session = must_create(&store, base_meta("parent", "deepseek-v4-pro", "/repo/a"));
        seed_conversation(&session);
        session
            .append_usage(
                Usage {
                    prompt_tokens: 100,
                    completion_tokens: 25,
                    total_tokens: 125,
                    prompt_cache_hit_tokens: 80,
                    prompt_cache_miss_tokens: 20,
                    reasoning_tokens: 10,
                },
                0.0123,
                "abc123",
            )
            .expect("append usage");

        let before = canonical_bytes("deepseek-v4-pro", session.replay_messages(), test_tools());
        let reopened = store.open(session.id()).expect("open");
        let after = canonical_bytes("deepseek-v4-pro", reopened.replay_messages(), test_tools());
        assert_eq!(before, after, "canonical request changed after resume");

        let (usage, cost) = reopened.usage();
        assert_eq!(usage.total_tokens, 125);
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.completion_tokens, 25);
        assert_eq!(usage.prompt_cache_hit_tokens, 80);
        assert_eq!(usage.prompt_cache_miss_tokens, 20);
        assert_eq!(usage.reasoning_tokens, 10);
        assert!((cost - 0.0123).abs() < 1e-12, "cost = {cost}");

        let (messages, flags) = reopened.replay_messages_with_flags();
        assert_eq!(messages.len(), flags.len());
        assert_eq!(flags, vec![false, false, false, true, false]);
    }

    #[test]
    fn child_transcript_byte_identical_and_usage_rollup() {
        let (_dir, store) = new_store();
        let parent = must_create(&store, base_meta("parent", "deepseek-v4-pro", "/repo/a"));
        parent
            .append_usage(usage(10, 5, 15), 0.01, "p")
            .expect("parent usage");

        let child = parent
            .create_child(ChildSpec {
                parent_tool_call_id: "call_1".to_string(),
                agent_id: "agent-1".to_string(),
                agent_type: "explore".to_string(),
                description: "Inspect files".to_string(),
                system_prompt: "You are a scout.".to_string(),
                model: "deepseek-flash".to_string(),
            })
            .expect("create child");
        assert_eq!(child.parent_session_id(), parent.id());
        must_append(&child, Message::system("You are a scout."));
        must_append(&child, Message::user("Find the entrypoint."));
        must_append(
            &child,
            Message::assistant("It is main.go.").with_reasoning("Search for func main."),
        );
        child
            .append_usage(usage(20, 7, 27), 0.02, "c")
            .expect("child usage");

        let before = canonical_bytes("deepseek-flash", child.replay_messages(), test_tools());

        let reopened_parent = store.open(parent.id()).expect("open parent");
        let children = reopened_parent.list_children().expect("list children");
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].id(), format!("{}.sub.agent-1", parent.id()));
        let after = canonical_bytes(
            "deepseek-flash",
            children[0].replay_messages(),
            test_tools(),
        );
        assert_eq!(
            before, after,
            "child canonical request changed after resume"
        );
        assert!(
            children[0]
                .path()
                .to_string_lossy()
                .ends_with(".sub.agent-1.jsonl")
        );

        let links = reopened_parent.subagents();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].parent_tool_call_id, "call_1");
        assert_eq!(links[0].status, "running");

        let (total, cost) = reopened_parent.total_usage();
        assert_eq!(total.total_tokens, 42);
        assert!((0.029999..=0.030001).contains(&cost), "cost = {cost}");
    }

    #[test]
    fn compaction_reversible_and_byte_identical() {
        let (_dir, store) = new_store();
        let session = must_create(&store, base_meta("compact", "deepseek-v4-pro", "/repo"));
        for index in 0..6 {
            let role = if index % 2 == 1 {
                Role::Assistant
            } else {
                Role::User
            };
            must_append(&session, Message::new(role, format!("message-{index}")));
        }

        let raw_before = fs::read_to_string(session.path()).expect("read raw");
        let lines_before = raw_before.matches('\n').count();

        let summary = Message::assistant("Summary of the first four messages.");
        session
            .append_compaction(CompactionEvent {
                summary_message: summary.clone(),
                keep_from_index: 4,
                reason: "context budget".to_string(),
                timestamp: None,
            })
            .expect("append compaction");

        let active = session.replay_messages();
        assert_eq!(active.len(), 3);
        assert_eq!(active[0].content, summary.content);
        assert_eq!(active[1].content, "message-4");
        assert_eq!(active[2].content, "message-5");

        let before = canonical_bytes("deepseek-v4-pro", active.clone(), test_tools());
        let reopened = store.open(session.id()).expect("open");
        let after = canonical_bytes("deepseek-v4-pro", reopened.replay_messages(), test_tools());
        assert_eq!(
            before, after,
            "compacted canonical request changed after resume"
        );

        let raw_after = fs::read_to_string(session.path()).expect("read raw after");
        assert!(raw_after.matches('\n').count() > lines_before);
        for index in 0..6 {
            let needle = format!("\"content\":\"message-{index}\"");
            assert!(raw_after.contains(&needle), "missing {needle}");
        }
        assert!(raw_after.contains("\"type\":\"compaction\""));
        let compactions = reopened.compactions();
        assert_eq!(compactions.len(), 1);
        assert_eq!(compactions[0].keep_from_index, 4);

        // A second compaction composes on the active view.
        reopened
            .append_compaction(CompactionEvent {
                summary_message: Message::assistant("Second summary."),
                keep_from_index: 2,
                reason: "still too long".to_string(),
                timestamp: None,
            })
            .expect("second compaction");
        let active = reopened.replay_messages();
        assert_eq!(active.len(), 2);
        assert_eq!(active[0].content, "Second summary.");
        assert_eq!(active[1].content, "message-5");

        let reopened_again = store.open(session.id()).expect("second open");
        let before = canonical_bytes("deepseek-v4-pro", active, test_tools());
        let after = canonical_bytes(
            "deepseek-v4-pro",
            reopened_again.replay_messages(),
            test_tools(),
        );
        assert_eq!(before, after, "second compaction not reproducible");
    }

    #[test]
    fn latest_list_rename_fork() {
        let (_dir, store) = new_store();
        let older = must_create(&store, base_meta("older", "m", "/repo/a"));
        must_append(&older, Message::user("alpha needle"));
        thread::sleep(Duration::from_millis(5));

        let newer = must_create(&store, base_meta("newer", "m", "/repo/b"));
        must_append(&newer, Message::user("beta haystack"));
        thread::sleep(Duration::from_millis(5));

        // Touch the older session so it becomes the most recently updated.
        must_append(&older, Message::assistant("alpha reply"));

        let latest = store.latest("/repo/a").expect("latest work dir");
        assert_eq!(latest.id(), older.id());
        let latest = store.latest("/does/not/exist").expect("latest fallback");
        assert_eq!(latest.id(), older.id());
        let latest = store.latest("").expect("latest empty");
        assert_eq!(latest.id(), older.id());

        let all = store.list("").expect("list");
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, older.id());
        assert_eq!(all[1].id, newer.id());
        assert_eq!(all[0].preview, "alpha reply");

        for (query, want) in [
            ("needle", Some(older.id().to_string())),
            ("haystack", Some(newer.id().to_string())),
            ("/repo/b", Some(newer.id().to_string())),
            ("OLDER", Some(older.id().to_string())),
            ("does-not-exist", None),
        ] {
            let found = store.list(query).expect("filtered list");
            match want {
                None => assert!(found.is_empty(), "List({query}) = {found:?}"),
                Some(want) => {
                    assert_eq!(found.len(), 1, "List({query}) = {found:?}");
                    assert_eq!(found[0].id, want);
                }
            }
        }

        store
            .rename(older.id(), "renamed session")
            .expect("rename session");
        let reopened = store.open(older.id()).expect("open renamed");
        assert_eq!(reopened.name(), "renamed session");
        let renamed = store.list("renamed").expect("list renamed");
        assert_eq!(renamed.len(), 1);
        assert_eq!(renamed[0].name, "renamed session");

        // Fork copies the parent transcript and child transcripts.
        let child = reopened
            .create_child(ChildSpec {
                parent_tool_call_id: "call_fork".to_string(),
                agent_id: "agent-fork".to_string(),
                agent_type: "explore".to_string(),
                description: "Fork child".to_string(),
                system_prompt: "sys".to_string(),
                model: "m2".to_string(),
            })
            .expect("create child");
        must_append(&child, Message::user("child-only content"));

        let forked = store
            .fork(older.id(), "forked session")
            .expect("fork session");
        assert_ne!(forked.id(), older.id());
        assert_eq!(forked.name(), "forked session");
        assert!(forked.meta().parent_session_id.is_empty());

        let before = canonical_bytes("m", reopened.replay_messages(), test_tools());
        let after = canonical_bytes("m", forked.replay_messages(), test_tools());
        assert_eq!(before, after, "forked messages differ");

        let fork_children = forked.list_children().expect("fork children");
        assert_eq!(fork_children.len(), 1);
        assert_eq!(
            fork_children[0].id(),
            format!("{}.sub.agent-fork", forked.id())
        );
        assert_eq!(fork_children[0].parent_session_id(), forked.id());

        let child_before = canonical_bytes("m2", child.replay_messages(), test_tools());
        let child_after = canonical_bytes("m2", fork_children[0].replay_messages(), test_tools());
        assert_eq!(child_before, child_after, "forked child transcript differs");

        store.latest("/repo/a").expect("latest after fork");
    }

    #[test]
    fn latest_no_sessions() {
        let (_dir, store) = new_store();
        assert!(store.latest("/x").unwrap_err().is_not_found());
        assert!(store.list("").expect("list").is_empty());
    }

    #[test]
    fn invalid_ids_and_duplicate_create() {
        let (_dir, store) = new_store();
        let error = store
            .create(SessionMeta {
                id: "../escape".to_string(),
                ..SessionMeta::default()
            })
            .unwrap_err();
        assert!(error.is_invalid_id(), "unexpected error: {error:?}");

        let meta = SessionMeta {
            id: "fixed-id".to_string(),
            name: "n".to_string(),
            ..SessionMeta::default()
        };
        store.create(meta.clone()).expect("create");
        let error = store.create(meta).unwrap_err();
        assert!(error.is_already_exists(), "unexpected error: {error:?}");
        assert!(store.open("missing").unwrap_err().is_not_found());
    }

    #[test]
    fn concurrent_appends() {
        let (_dir, store) = new_store();
        let session = Arc::new(must_create(&store, base_meta("concurrent", "m", "")));
        let mut handles = Vec::new();
        for _ in 0..20 {
            let session = Arc::clone(&session);
            handles.push(thread::spawn(move || {
                session
                    .append_message(Message::user("concurrent"))
                    .expect("concurrent append");
            }));
        }
        for handle in handles {
            handle.join().expect("append thread");
        }
        assert_eq!(session.replay_messages().len(), 20);
    }

    #[test]
    fn latest_for_work_dir_is_workspace_strict() {
        let (_dir, store) = new_store();
        let root = tempfile::tempdir().expect("work root");
        let work_a = root.path().join("a");
        let work_b = root.path().join("b");
        fs::create_dir_all(&work_a).expect("create a");
        fs::create_dir_all(&work_b).expect("create b");
        let work_a = work_a.to_string_lossy().to_string();
        let work_b = work_b.to_string_lossy().to_string();

        let older_a = must_create(&store, base_meta("a-old", "m", &work_a));
        must_append(&older_a, Message::user("a old"));
        thread::sleep(Duration::from_millis(5));
        let b = must_create(&store, base_meta("b", "m", &work_b));
        must_append(&b, Message::user("b"));
        thread::sleep(Duration::from_millis(5));
        must_append(&older_a, Message::assistant("a reply"));

        let found = store
            .latest_for_work_dir(&format!(
                "{work_a}{}{}.{}",
                std::path::MAIN_SEPARATOR,
                std::path::MAIN_SEPARATOR,
                ""
            ))
            .expect("latest for a");
        assert_eq!(found.id(), older_a.id());

        let found = store.latest_for_work_dir(&work_b).expect("latest for b");
        assert_eq!(found.id(), b.id());

        assert!(
            store
                .latest_for_work_dir(&root.path().join("missing").to_string_lossy())
                .unwrap_err()
                .is_not_found()
        );

        // `latest` keeps its documented cross-directory fallback.
        let fallback = store
            .latest(&root.path().join("missing").to_string_lossy())
            .expect("latest fallback");
        assert_eq!(fallback.id(), older_a.id());
    }

    #[test]
    fn truncated_trailing_jsonl_recovers_and_preserves_taint() {
        let (_dir, store) = new_store();
        let session = must_create(&store, base_meta("truncated", "m", "/repo"));
        must_append(&session, Message::user("hello"));
        session
            .append_message_external(Message::tool("c1", "<untrusted>"), true)
            .expect("append external");
        session
            .append_usage(usage(0, 0, 7), 0.01, "h")
            .expect("append usage");
        must_append(&session, Message::assistant("goodbye"));

        let path = session.path().to_path_buf();
        let raw = fs::read(&path).expect("read transcript");
        let content = &raw[..raw.len() - 1]; // drop the trailing newline
        let last_newline = content
            .iter()
            .rposition(|byte| *byte == b'\n')
            .expect("newline in transcript");
        let tail = &content[last_newline + 1..];
        let fragment = &tail[..tail.len() / 2];
        let mut damaged = content[..last_newline + 1].to_vec();
        damaged.extend_from_slice(fragment);
        fs::write(&path, damaged).expect("write truncated transcript");

        let reopened = store.open(session.id()).expect("open truncated");
        let (messages, flags) = reopened.replay_messages_with_flags();
        assert_eq!(messages.len(), 2, "recovered messages");
        assert_eq!(flags, vec![false, true]);
        assert_eq!(messages[1].content, "<untrusted>");
        assert!((reopened.usage().1 - 0.01).abs() < 1e-12);

        // Appending after recovery must repair the fragment instead of gluing
        // the new record onto it.
        reopened
            .append_message(Message::user("after repair"))
            .expect("append after repair");
        let reopened_again = store.open(session.id()).expect("reopen after repair");
        let (messages, flags) = reopened_again.replay_messages_with_flags();
        assert_eq!(messages.len(), 3);
        assert_eq!(flags, vec![false, true, false]);

        // Corrupt a terminated interior line: that is real damage, not a
        // partial append, and must still fail loudly.
        let mut corrupted = b"{\"type\":\"message\"\n".to_vec();
        corrupted.extend_from_slice(&raw[last_newline + 1..]);
        fs::write(&path, corrupted).expect("write corrupt transcript");
        assert!(store.open(session.id()).is_err());
    }

    #[test]
    fn replay_fallback_preserves_external_flags() {
        let (_dir, store) = new_store();
        let session = must_create(&store, base_meta("fallback", "m", "/repo"));
        must_append(&session, Message::user("trusted"));
        session
            .append_message_external(Message::tool("", "untrusted"), true)
            .expect("append external");

        // Damage the file after the session was opened so replay must use the
        // in-memory fallback.
        fs::write(session.path(), b"not json\n").expect("write corrupt transcript");
        let (messages, flags) = session.replay_messages_with_flags();
        assert_eq!(messages.len(), 2);
        assert_eq!(flags, vec![false, true]);
    }

    #[cfg(unix)]
    #[test]
    fn session_file_and_directory_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, store) = new_store();
        let mode = fs::metadata(store.dir())
            .expect("stat sessions dir")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "sessions dir perm = {mode:04o}");

        let session = must_create(&store, base_meta("perm", "m", "/repo"));
        let mode = fs::metadata(session.path())
            .expect("stat transcript")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "session file perm = {mode:04o}");

        must_append(&session, Message::user("x"));
        let mode = fs::metadata(session.path())
            .expect("stat transcript after append")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "appended session file perm = {mode:04o}");
    }

    #[test]
    fn total_usage_depth_two_not_double_counted() {
        let (_dir, store) = new_store();
        let parent = must_create(&store, base_meta("parent", "m", "/repo"));
        parent
            .append_usage(usage(0, 0, 100), 0.10, "p")
            .expect("parent usage");
        let child = parent
            .create_child(ChildSpec {
                parent_tool_call_id: "call-1".to_string(),
                agent_id: "agent-1".to_string(),
                agent_type: "scout".to_string(),
                description: "child".to_string(),
                ..ChildSpec::default()
            })
            .expect("child");
        child
            .append_usage(usage(0, 0, 20), 0.02, "c")
            .expect("child usage");
        let grandchild = child
            .create_child(ChildSpec {
                parent_tool_call_id: "call-2".to_string(),
                agent_id: "agent-2".to_string(),
                agent_type: "scout".to_string(),
                description: "grandchild".to_string(),
                ..ChildSpec::default()
            })
            .expect("grandchild");
        grandchild
            .append_usage(usage(0, 0, 5), 0.005, "g")
            .expect("grandchild usage");

        let (usage, cost) = grandchild.total_usage();
        assert_eq!(usage.total_tokens, 5);
        assert!((cost - 0.005).abs() < 1e-12);

        let (usage, cost) = child.total_usage();
        assert_eq!(usage.total_tokens, 25);
        assert!((cost - 0.025).abs() < 1e-12);

        let (usage, cost) = parent.total_usage();
        assert_eq!(usage.total_tokens, 125, "no double counting");
        assert!((0.124999..=0.125001).contains(&cost), "cost = {cost}");

        // The store-wide view must agree with the in-memory rollup.
        let stats = store.stats().expect("stats");
        assert_eq!(stats.total_usage.total_tokens, 125);
        assert_eq!(stats.sessions.len(), 1);
        assert!(stats.sessions[0].id.eq_ignore_ascii_case(parent.id()));
    }

    #[test]
    fn truncate_to_turn_rewinds_transcript() {
        let (_dir, store) = new_store();
        let session = must_create(&store, SessionMeta::default());
        must_append(&session, Message::system("sys"));
        // Turn 0.
        must_append(&session, Message::user("u0"));
        must_append(&session, Message::assistant("a0"));
        session
            .append_usage(usage(1, 1, 2), 0.1, "p")
            .expect("usage 0");
        // Turn 1.
        must_append(&session, Message::user("u1"));
        must_append(&session, Message::assistant("a1"));
        session
            .append_usage(usage(2, 2, 4), 0.2, "p")
            .expect("usage 1");
        session.rename("named").expect("rename");

        let removed = session.truncate_to_turn(1).expect("truncate");
        assert_eq!(removed, 3, "u1, a1 and the second usage record");

        let messages = session.replay_messages();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].content, "sys");
        assert_eq!(messages[1].content, "u0");
        assert_eq!(messages[2].content, "a0");

        // Rename records survive the rewind and keep winning the name.
        assert_eq!(session.name(), "named");
        let (usage, cost) = session.usage();
        assert_eq!(usage.total_tokens, 2);
        assert!((cost - 0.1).abs() < 1e-12);

        // The on-disk view agrees after reopening.
        let reopened = store.open(session.id()).expect("open after rewind");
        assert_eq!(reopened.replay_messages().len(), 3);
        assert_eq!(reopened.name(), "named");

        // Rewinding past the last turn is a no-op.
        assert_eq!(reopened.truncate_to_turn(5).expect("no-op rewind"), 0);
    }

    #[test]
    fn search_empty_query_returns_nothing() {
        let (_dir, store) = new_store();
        let session = must_create(&store, base_meta("named", "m", "/repo"));
        must_append(&session, Message::user("needle"));

        assert!(store.search("", None, 0).expect("empty").is_empty());
        assert!(
            store
                .search("  \t\n ", None, 10)
                .expect("whitespace")
                .is_empty()
        );
    }

    #[test]
    fn search_matches_name_and_messages() {
        let (_dir, store) = new_store();
        let session = must_create(&store, base_meta("Alpha Project", "m", "/repo/a"));
        must_append(
            &session,
            Message::user("Please find the needle in\nthis haystack."),
        );
        must_append(
            &session,
            Message::assistant("The needle is here. needle again."),
        );

        let hits = store.search("alpha", None, 0).expect("search name");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, session.id());
        assert_eq!(hits[0].name, "Alpha Project");
        assert_eq!(hits[0].work_dir, "/repo/a");
        assert_eq!(hits[0].role, "name");
        assert!(hits[0].snippet.contains("Alpha"));
        assert_eq!(hits[0].match_count, 1);

        let hits = store.search("NEEDLE haystack", None, 0).expect("and query");
        assert_eq!(hits.len(), 1, "all terms must be present");
        assert_eq!(hits[0].role, "user");
        assert_eq!(hits[0].match_count, 4, "needle x3 plus haystack");
        assert!(hits[0].snippet.contains("needle"));
        assert!(!hits[0].snippet.contains('\n'), "snippet must be one line");

        // The first matching message decides the reported role.
        let hits = store.search("again", None, 0).expect("assistant");
        assert_eq!(hits[0].role, "assistant");
        assert_eq!(hits[0].match_count, 1);

        assert!(
            store
                .search("needle absent-term", None, 0)
                .expect("missing term")
                .is_empty()
        );
    }

    #[test]
    fn search_reports_tool_role_and_snippet_window() {
        let (_dir, store) = new_store();
        let session = must_create(&store, base_meta("long", "m", "/repo"));
        let prefix = "x".repeat(500);
        let suffix = "y".repeat(500);
        must_append(
            &session,
            Message::user(format!("{prefix} pinpoint {suffix}")),
        );
        must_append(
            &session,
            Message::assistant("").with_tool_calls(vec![ToolCall::function(
                "call-1",
                "bash",
                r#"{"cmd":"echo locate-me"}"#,
            )]),
        );

        let hits = store.search("pinpoint", None, 0).expect("search long");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].role, "user");
        let snippet_len = hits[0].snippet.chars().count();
        assert!(snippet_len <= 164, "snippet too long: {snippet_len}");
        assert!(hits[0].snippet.contains("pinpoint"));
        assert!(hits[0].snippet.starts_with('…'));
        assert!(hits[0].snippet.ends_with('…'));

        // Tool call names and arguments are searchable too.
        let hits = store.search("locate-me", None, 0).expect("tool args");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].role, "assistant");
        assert!(hits[0].snippet.contains("locate-me"));
    }

    #[test]
    fn search_skips_children_and_filters_work_dir() {
        let (_dir, store) = new_store();
        let root = tempfile::tempdir().expect("work root");
        let work_a = root.path().join("a");
        let work_b = root.path().join("b");
        fs::create_dir_all(&work_a).expect("create a");
        fs::create_dir_all(&work_b).expect("create b");
        let work_a = work_a.to_string_lossy().to_string();
        let work_b = work_b.to_string_lossy().to_string();

        let parent = must_create(&store, base_meta("parent", "m", &work_a));
        must_append(&parent, Message::user("shared topic in a"));
        let child = parent
            .create_child(ChildSpec {
                parent_tool_call_id: "call-1".to_string(),
                agent_id: "agent-1".to_string(),
                agent_type: "explore".to_string(),
                description: "child".to_string(),
                ..ChildSpec::default()
            })
            .expect("child");
        must_append(&child, Message::user("shared topic in child"));

        let other = must_create(&store, base_meta("other", "m", &work_b));
        must_append(&other, Message::user("shared topic in b"));

        let hits = store.search("shared topic", None, 0).expect("search all");
        assert_eq!(hits.len(), 2, "child transcripts are not top-level hits");
        assert!(hits.iter().all(|hit| hit.session_id != child.id()));
        assert!(hits.iter().any(|hit| hit.session_id == parent.id()));

        // The child's message does not inflate the parent's match count.
        let parent_hit = hits
            .iter()
            .find(|hit| hit.session_id == parent.id())
            .expect("parent hit");
        assert_eq!(parent_hit.match_count, 2);

        let filtered = store
            .search("shared", Some(Path::new(&format!("{work_a}/./"))), 0)
            .expect("workspace search");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].session_id, parent.id());

        let filtered = store
            .search("shared", Some(Path::new(&work_b)), 0)
            .expect("workspace search b");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].session_id, other.id());

        let filtered = store
            .search("shared", Some(Path::new("/does/not/exist")), 0)
            .expect("unknown workspace");
        assert!(filtered.is_empty());
    }

    #[test]
    fn search_orders_by_matches_then_recency_and_limits() {
        let (_dir, store) = new_store();
        let stamp = |raw: &str| ts::parse(raw).expect("timestamp").expect("some timestamp");
        let append_at = |session: &Session, content: &str, at: DateTime<Utc>| {
            append_record(
                session.path(),
                &Record {
                    record_type: RECORD_MESSAGE.to_string(),
                    timestamp: Some(at),
                    message: Some(Message::user(content)),
                    ..Record::default()
                },
            )
            .expect("append stamped message");
        };

        let older = must_create(
            &store,
            SessionMeta {
                created_at: Some(stamp("2024-01-01T00:00:00Z")),
                ..base_meta("older", "m", "/repo")
            },
        );
        append_at(&older, "topic once", stamp("2024-02-01T00:00:00Z"));

        let newer = must_create(
            &store,
            SessionMeta {
                created_at: Some(stamp("2024-01-01T00:00:00Z")),
                ..base_meta("newer", "m", "/repo")
            },
        );
        append_at(&newer, "topic once", stamp("2024-03-01T00:00:00Z"));

        let frequent = must_create(
            &store,
            SessionMeta {
                created_at: Some(stamp("2023-01-01T00:00:00Z")),
                ..base_meta("frequent", "m", "/repo")
            },
        );
        append_at(
            &frequent,
            "topic topic topic",
            stamp("2024-01-15T00:00:00Z"),
        );

        let hits = store.search("topic", None, 0).expect("search ordered");
        let ids: Vec<&str> = hits.iter().map(|hit| hit.session_id.as_str()).collect();
        assert_eq!(ids, vec![frequent.id(), newer.id(), older.id()]);
        assert_eq!(hits[0].match_count, 3);

        let hits = store.search("topic", None, 2).expect("search limited");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].session_id, frequent.id());
        assert_eq!(hits[1].session_id, newer.id());

        assert!(
            store.search("topic", None, 1).expect("one hit").len() == 1,
            "explicit limit is honored"
        );
    }

    #[test]
    fn timestamp_codec_matches_go() {
        let parsed = ts::parse("2024-05-01T12:00:00.25Z")
            .expect("parse timestamp")
            .expect("some timestamp");
        assert_eq!(ts::format(&parsed), "2024-05-01T12:00:00.25Z");
        assert_eq!(ts::parse("0001-01-01T00:00:00Z").expect("zero time"), None);
        assert_eq!(ts::parse("").expect("empty time"), None);
        let offset = ts::parse("2024-05-01T12:00:00+02:00")
            .expect("parse offset")
            .expect("some timestamp");
        assert_eq!(offset.timestamp(), parsed.timestamp() - 2 * 3600);
    }

    #[test]
    fn parses_go_style_records() {
        let (directory, store) = new_store();
        let path = store.path("go-session");
        let raw = concat!(
            "{\"type\":\"meta\",\"timestamp\":\"2024-05-01T12:00:00Z\",\"meta\":{\"id\":\"go-session\",\"name\":\"go\",\"created_at\":\"2024-05-01T12:00:00Z\"}}\n",
            "{\"type\":\"message\",\"timestamp\":\"2024-05-01T12:00:01Z\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
            "{\"type\":\"rename\",\"timestamp\":\"0001-01-01T00:00:00Z\",\"rename\":\"renamed\"}\n",
            "{\"type\":\"usage\",\"timestamp\":\"2024-05-01T12:00:02Z\",\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3},\"cost_usd\":0.5}\n",
        );
        fs::write(&path, raw).expect("write go transcript");

        let session = store.open("go-session").expect("open go transcript");
        assert_eq!(session.name(), "renamed");
        assert_eq!(session.replay_messages().len(), 1);
        let (usage, cost) = session.usage();
        assert_eq!(usage.total_tokens, 3);
        assert!((cost - 0.5).abs() < 1e-12);

        let listed = store.list("").expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "renamed");
        drop(directory);
    }

    #[test]
    fn provider_field_is_backwards_compatible() {
        let legacy: SessionMeta =
            serde_json::from_str(r#"{"id":"old","model":"deepseek-v4-pro"}"#).expect("legacy meta");
        assert!(legacy.provider.is_empty());
        assert_eq!(legacy.resolved_provider(), "deepseek");

        // An unset provider is omitted so existing JSONL headers are stable.
        let value = serde_json::to_value(SessionMeta::default()).expect("serialize meta");
        assert!(value.get("provider").is_none(), "{value}");

        let meta = legacy.with_provider("deepseek");
        assert_eq!(meta.provider, "deepseek");
        let value = serde_json::to_value(&meta).expect("serialize meta");
        assert_eq!(value["provider"], "deepseek");

        let mut meta = SessionMeta::default();
        meta.set_provider("ollama");
        assert_eq!(meta.resolved_provider(), "ollama");
    }

    #[test]
    fn infer_provider_from_model_table() {
        for (model, want) in [
            ("deepseek-v4-pro", "deepseek"),
            ("DeepSeek-V3", "deepseek"),
            ("deepseek-ai/DeepSeek-V3", "deepseek"),
            ("claude-sonnet-4", "claude"),
            ("anthropic/claude-opus-4", "claude"),
            ("gpt-4o", "openai"),
            ("openai/gpt-4o-mini", "openai"),
            ("o1-preview", "openai"),
            ("o3-mini", "openai"),
            ("o4-mini", "openai"),
            ("gemini-2.5-pro", "gemini"),
            ("grok-3", "xai"),
            ("qwen2.5-coder", "local"),
            ("llama3.1", "local"),
            ("ollama/llama3.1", "local"),
            ("mystery-model", "other"),
            ("", "other"),
        ] {
            assert_eq!(
                infer_provider_from_model(model),
                want,
                "infer_provider_from_model({model:?})"
            );
        }
    }

    #[test]
    fn add_usage_saturates_instead_of_overflowing() {
        let left = Usage {
            prompt_tokens: usize::MAX,
            completion_tokens: usize::MAX,
            total_tokens: usize::MAX,
            prompt_cache_hit_tokens: usize::MAX,
            prompt_cache_miss_tokens: usize::MAX,
            reasoning_tokens: usize::MAX,
        };
        let right = Usage {
            prompt_tokens: 1,
            completion_tokens: 1,
            total_tokens: 1,
            prompt_cache_hit_tokens: 1,
            prompt_cache_miss_tokens: 1,
            reasoning_tokens: 1,
        };
        let sum = add_usage(&left, &right);
        assert_eq!(sum.prompt_tokens, usize::MAX);
        assert_eq!(sum.completion_tokens, usize::MAX);
        assert_eq!(sum.total_tokens, usize::MAX);
        assert_eq!(sum.prompt_cache_hit_tokens, usize::MAX);
        assert_eq!(sum.prompt_cache_miss_tokens, usize::MAX);
        assert_eq!(sum.reasoning_tokens, usize::MAX);
    }

    #[test]
    fn set_provider_persists_through_reopen_rewind_and_fork() {
        let (_dir, store) = new_store();
        let session = must_create(&store, base_meta("provider", "claude-sonnet-4", "/repo"));
        must_append(&session, Message::user("hello"));

        session.set_provider("claude-code").expect("set provider");
        assert_eq!(session.provider(), "claude-code");

        let reopened = store.open(session.id()).expect("reopen");
        assert_eq!(reopened.meta().provider, "claude-code");
        assert_eq!(reopened.provider(), "claude-code");
        assert_eq!(reopened.meta().resolved_provider(), "claude-code");

        // Rewinding conversation records keeps the header update.
        must_append(&reopened, Message::user("second turn"));
        assert_eq!(reopened.truncate_to_turn(0).expect("rewind"), 2);
        assert_eq!(reopened.provider(), "claude-code");
        let reopened = store.open(session.id()).expect("reopen after rewind");
        assert_eq!(reopened.meta().provider, "claude-code");
        assert_eq!(reopened.replay_messages().len(), 0);

        must_append(&reopened, Message::user("after rewind"));
        let forked = store.fork(session.id(), "forked").expect("fork");
        assert_eq!(forked.meta().provider, "claude-code");
    }
}
