//! `tern-session` — append-only JSONL session storage for tern.
//!
//! Ported from Go's `internal/session`. Every conversation is a JSONL file
//! below `<base_dir>/sessions/`. The first record is always a `meta` header;
//! subsequent records append messages, usage accounting, compaction markers,
//! sub-agent links and renames. Nothing is rewritten in place, so a compaction
//! only hides older messages from the active replay while every original
//! record remains readable on disk.
//!
//! Sub-agent transcripts live next to their parent:
//!
//! ```text
//! <session_id>.jsonl                    parent transcript
//! <session_id>.sub.<agent_id>.jsonl     child transcript
//! ```
//!
//! Child headers carry `parent_session_id` and `parent_tool_call_id` so the
//! transcript graph can be reconstructed from disk alone.
//!
//! # Modules
//!
//! - [`session`]: the [`Store`](session::Store) / [`Session`](session::Session)
//!   persistence layer, advisory locking and history replay.
//! - [`stats`]: token/cost/turn/tool usage aggregation across a store.
//! - [`export`]: Markdown and self-contained HTML transcript exporters.

pub mod export;
pub mod session;
pub mod stats;

#[cfg(test)]
mod test_util;

pub use session::{
    ChildSpec, CompactionEvent, Record, SESSIONS_DIR_NAME, SESSIONS_EXT, SUB_MARKER, Session,
    SessionError, SessionMeta, SessionSearchHit, SessionSummary, Store, SubagentLink,
    infer_provider_from_model,
};
pub use stats::{
    AggregateStats, DAILY_WINDOW_DAYS, DailyStatRow, MAX_GAP_ESTIMATE, ModelStats, ProviderStatRow,
    SessionBreakdown, SessionStatRow, SubagentStatRow, TOP_TOOLS_LIMIT, ToolStatRow,
    session_breakdown,
};
