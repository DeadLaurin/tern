//! Historical usage, cost and activity aggregation.
//!
//! Ported from Go's `internal/session/stats.go`. [`Store::stats`] scans every
//! parent transcript, rolls linked child sub-agent transcripts into their
//! parent row, and derives cache-hit rates and completion throughput from the
//! recorded usage and duration.

use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tern_provider::Usage;

use crate::session::{
    RECORD_MESSAGE, RECORD_META, RECORD_RENAME, RECORD_USAGE, SESSIONS_EXT, SUB_MARKER,
    SessionError, SessionMeta, Store, add_usage, read_record_lines, validate_id,
};

/// Bounds the active-time contribution of one gap between records when a
/// transcript predates `duration_ms`.
///
/// Idle time (a session left open overnight) must not inflate the reported
/// duration.
pub const MAX_GAP_ESTIMATE: Duration = Duration::from_secs(5 * 60);

/// Usage aggregated for one model across all transcripts.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelStats {
    /// Model name.
    pub model: String,
    /// Number of parent sessions that used the model.
    pub sessions: usize,
    /// Number of usage records (turns).
    pub turns: usize,
    /// Aggregated token usage.
    pub usage: Usage,
    /// Aggregated estimated cost in US dollars.
    pub cost_usd: f64,
    /// Aggregated active duration.
    pub duration: Duration,
    /// Completion tokens per second of active time.
    pub avg_tokens_per_sec: f64,
}

/// Per-session row of the usage/activity report.
///
/// Usage, cost and duration include the session's linked child sub-agent
/// transcripts.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionStatRow {
    /// Session id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Model name.
    pub model: String,
    /// Working directory.
    pub work_dir: String,
    /// Earliest timestamp across the session and its children.
    pub created_at: Option<DateTime<Utc>>,
    /// Newest timestamp across the session and its children.
    pub updated_at: Option<DateTime<Utc>>,
    /// Usage records across the session and its children.
    pub turns: usize,
    /// Message records across the session and its children.
    pub messages: usize,
    /// Number of linked child transcripts.
    pub subagents: usize,
    /// Aggregated token usage.
    pub usage: Usage,
    /// Prompt cache hit ratio in `[0, 1]`.
    pub cache_hit_rate: f64,
    /// Aggregated estimated cost in US dollars.
    pub cost_usd: f64,
    /// Aggregated active duration.
    pub duration: Duration,
    /// Completion tokens per second of active time.
    pub avg_tokens_per_sec: f64,
}

/// Historical usage/activity rollup for a store.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AggregateStats {
    /// Number of parent sessions.
    pub session_count: usize,
    /// Number of linked child transcripts.
    pub subagent_count: usize,
    /// Usage records across every transcript.
    pub turn_count: usize,
    /// Message records across every transcript.
    pub message_count: usize,
    /// Aggregated token usage.
    pub total_usage: Usage,
    /// Prompt cache hit ratio in `[0, 1]`.
    pub cache_hit_rate: f64,
    /// Aggregated estimated cost in US dollars.
    pub total_cost_usd: f64,
    /// Aggregated active duration.
    pub total_duration: Duration,
    /// Completion tokens per second of active time.
    pub avg_tokens_per_sec: f64,
    /// Timestamp of the earliest session, if any.
    pub first_session_at: Option<DateTime<Utc>>,
    /// Timestamp of the newest activity, if any.
    pub last_session_at: Option<DateTime<Utc>>,
    /// Per-model rollup, sorted by model name.
    pub models: Vec<ModelStats>,
    /// Per-session rows, newest activity first.
    pub sessions: Vec<SessionStatRow>,
}

/// One parsed transcript's contribution.
#[derive(Debug, Default)]
struct TranscriptStats {
    meta: SessionMeta,
    has_meta: bool,
    name: String,
    usage: Usage,
    cost_usd: f64,
    explicit: Duration,
    estimated: Duration,
    turns: usize,
    messages: usize,
    created: Option<DateTime<Utc>>,
    updated: Option<DateTime<Utc>>,
}

impl TranscriptStats {
    fn duration(&self) -> Duration {
        if !self.explicit.is_zero() {
            self.explicit
        } else {
            self.estimated
        }
    }

    fn display_name(&self) -> String {
        if !self.name.is_empty() {
            return self.name.clone();
        }
        self.meta.name.clone()
    }
}

impl Store {
    /// Scans every parent session in the store and rolls up linked child
    /// sub-agent transcripts into their parent row.
    pub fn stats(&self) -> Result<AggregateStats, SessionError> {
        let mut out = AggregateStats::default();
        let entries = match std::fs::read_dir(self.sessions_dir()) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(err) => return Err(SessionError::io("read dir", err)),
        };

        let mut models: Vec<(String, ModelAgg)> = Vec::new();
        macro_rules! add_model {
            ($model:expr, $count_session:expr, $turns:expr, $usage:expr, $cost:expr, $duration:expr) => {{
                let model = $model.trim();
                if !model.is_empty() {
                    let index = match models.iter().position(|(name, _)| name == model) {
                        Some(index) => index,
                        None => {
                            models.push((model.to_string(), ModelAgg::default()));
                            models.len() - 1
                        }
                    };
                    let aggregate = &mut models[index].1;
                    if $count_session {
                        aggregate.sessions += 1;
                    }
                    aggregate.turns += $turns;
                    aggregate.usage = add_usage(&aggregate.usage, &$usage);
                    aggregate.cost += $cost;
                    aggregate.duration += $duration;
                }
            }};
        }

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
            let Ok(parent) = parse_transcript_stats(&self.path(&id)) else {
                continue;
            };
            if !parent.has_meta || parent.meta.is_child() {
                continue;
            }

            let children = self.child_ids(&id)?;
            let mut row = SessionStatRow {
                id: parent.meta.id.clone(),
                name: parent.display_name(),
                model: parent.meta.model.clone(),
                work_dir: parent.meta.work_dir.clone(),
                created_at: parent.meta.created_at,
                updated_at: parent.updated,
                usage: parent.usage.clone(),
                cost_usd: parent.cost_usd,
                duration: parent.duration(),
                turns: parent.turns,
                messages: parent.messages,
                subagents: children.len(),
                ..SessionStatRow::default()
            };
            add_model!(
                &parent.meta.model,
                true,
                parent.turns,
                parent.usage.clone(),
                parent.cost_usd,
                parent.duration()
            );

            for child_id in &children {
                let Ok(child) = parse_transcript_stats(&self.path(child_id)) else {
                    continue;
                };
                if !child.has_meta {
                    continue;
                }
                row.usage = add_usage(&row.usage, &child.usage);
                row.cost_usd += child.cost_usd;
                row.duration += child.duration();
                row.turns += child.turns;
                row.messages += child.messages;
                if child.updated > row.updated_at {
                    row.updated_at = child.updated;
                }
                if row.created_at.is_none() || child.created < row.created_at {
                    row.created_at = child.created;
                }
                add_model!(
                    &child.meta.model,
                    false,
                    child.turns,
                    child.usage.clone(),
                    child.cost_usd,
                    child.duration()
                );
            }

            row.cache_hit_rate = cache_hit_rate(&row.usage);
            row.avg_tokens_per_sec = tokens_per_second(&row.usage, row.duration);
            out.session_count += 1;
            out.subagent_count += children.len();
            out.turn_count += row.turns;
            out.message_count += row.messages;
            out.total_usage = add_usage(&out.total_usage, &row.usage);
            out.total_cost_usd += row.cost_usd;
            out.total_duration += row.duration;
            if row.created_at.is_some()
                && (out.first_session_at.is_none() || row.created_at < out.first_session_at)
            {
                out.first_session_at = row.created_at;
            }
            if row.updated_at > out.last_session_at {
                out.last_session_at = row.updated_at;
            }
            out.sessions.push(row);
        }

        out.cache_hit_rate = cache_hit_rate(&out.total_usage);
        out.avg_tokens_per_sec = tokens_per_second(&out.total_usage, out.total_duration);

        out.models = models
            .into_iter()
            .map(|(name, aggregate)| ModelStats {
                model: name,
                sessions: aggregate.sessions,
                turns: aggregate.turns,
                usage: aggregate.usage.clone(),
                cost_usd: aggregate.cost,
                duration: aggregate.duration,
                avg_tokens_per_sec: tokens_per_second(&aggregate.usage, aggregate.duration),
            })
            .collect();
        out.models.sort_by(|a, b| a.model.cmp(&b.model));

        out.sessions.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.id.cmp(&a.id))
        });

        Ok(out)
    }
}

#[derive(Debug, Default)]
struct ModelAgg {
    sessions: usize,
    turns: usize,
    usage: Usage,
    cost: f64,
    duration: Duration,
}

/// Reads one JSONL transcript for the stats rollup.
///
/// Read and decode errors are reported so callers can skip corrupt files.
fn parse_transcript_stats(path: &Path) -> Result<TranscriptStats, SessionError> {
    let file = std::fs::File::open(path)
        .map_err(|err| SessionError::io(format!("open {}", path.display()), err))?;
    let modified = file
        .metadata()
        .ok()
        .and_then(|meta| meta.modified().ok())
        .map(DateTime::<Utc>::from);

    let mut stats = TranscriptStats::default();
    read_record_lines(&file, path, |record| {
        if record.record_type == RECORD_META
            && let Some(meta) = record.meta
        {
            if meta.created_at.is_some()
                && (stats.created.is_none() || meta.created_at < stats.created)
            {
                stats.created = meta.created_at;
            }
            stats.name = meta.name.clone();
            stats.meta = meta;
            stats.has_meta = true;
        }
        if record.record_type == RECORD_RENAME {
            stats.name = record.rename;
        }
        if record.record_type == RECORD_USAGE
            && let Some(usage) = record.usage
        {
            stats.turns += 1;
            stats.usage = add_usage(&stats.usage, &usage);
            stats.cost_usd += record.cost_usd;
            if record.duration_ms > 0 {
                stats.explicit += Duration::from_millis(record.duration_ms as u64);
            }
        }
        if record.record_type == RECORD_MESSAGE {
            stats.messages += 1;
        }
        if let Some(timestamp) = record.timestamp {
            if stats.created.is_none() || Some(timestamp) < stats.created {
                stats.created = Some(timestamp);
            }
            if Some(timestamp) > stats.updated {
                stats.updated = Some(timestamp);
            }
        }
        Ok(())
    })?;

    if stats.created.is_none() && stats.has_meta {
        stats.created = stats.meta.created_at;
    }
    if stats.updated.is_none() {
        stats.updated = modified;
    }
    if stats.created.is_none() {
        stats.created = stats.updated;
    }
    if stats.explicit.is_zero() {
        stats.estimated = estimate_active_span(path);
    }
    Ok(stats)
}

/// Re-reads timestamps and sums capped gaps between consecutive records.
///
/// Only used when no record carried `duration_ms`.
fn estimate_active_span(path: &Path) -> Duration {
    let Ok(file) = std::fs::File::open(path) else {
        return Duration::ZERO;
    };
    let mut total = Duration::ZERO;
    let mut previous: Option<DateTime<Utc>> = None;
    let _ = read_record_lines(&file, path, |record| {
        let Some(timestamp) = record.timestamp else {
            return Ok(());
        };
        if let Some(previous) = previous
            && let Ok(gap) = timestamp.signed_duration_since(previous).to_std()
        {
            total += gap.min(MAX_GAP_ESTIMATE);
        }
        previous = Some(timestamp);
        Ok(())
    });
    total
}

/// Prompt cache hit ratio in `[0, 1]`, preferring the explicit hit/miss split
/// and falling back to hit/prompt tokens.
fn cache_hit_rate(usage: &Usage) -> f64 {
    let denominator = usage.prompt_cache_hit_tokens + usage.prompt_cache_miss_tokens;
    if denominator > 0 {
        return usage.prompt_cache_hit_tokens as f64 / denominator as f64;
    }
    if usage.prompt_tokens > 0 {
        return usage.prompt_cache_hit_tokens as f64 / usage.prompt_tokens as f64;
    }
    0.0
}

/// Completion throughput over the aggregated active time.
fn tokens_per_second(usage: &Usage, duration: Duration) -> f64 {
    if duration.is_zero() {
        return 0.0;
    }
    usage.completion_tokens as f64 / duration.as_secs_f64()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use chrono::DateTime;
    use chrono::Utc;
    use tern_provider::{Message, Usage};

    use super::*;
    use crate::session::{ChildSpec, RECORD_USAGE, Record, SessionMeta, append_record};
    use crate::test_util::{must_append, must_append_usage_with_duration, must_create, new_store};

    fn timestamp(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .expect("rfc3339 timestamp")
            .with_timezone(&Utc)
    }

    fn assert_approx(name: &str, got: f64, want: f64) {
        assert!((got - want).abs() <= 1e-9, "{name} = {got}, want {want}");
    }

    fn meta(id: &str, name: &str, model: &str, work_dir: &str) -> SessionMeta {
        SessionMeta {
            id: id.to_string(),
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
    fn stats_empty_store() {
        let (_dir, store) = new_store();
        let stats = store.stats().expect("stats");
        assert_eq!(stats.session_count, 0);
        assert_eq!(stats.subagent_count, 0);
        assert_eq!(stats.turn_count, 0);
        assert_eq!(stats.message_count, 0);
        assert!(stats.models.is_empty());
        assert!(stats.sessions.is_empty());
        assert_eq!(stats.total_usage, Usage::default());
        assert_eq!(stats.total_cost_usd, 0.0);
        assert_eq!(stats.total_duration, Duration::ZERO);
        assert!(stats.first_session_at.is_none());
        assert!(stats.last_session_at.is_none());
    }

    #[test]
    fn stats_aggregates_sessions_and_children() {
        let (_dir, store) = new_store();
        let base = timestamp("2024-05-01T12:00:00Z");

        let older = must_create(
            &store,
            SessionMeta {
                created_at: Some(base),
                ..meta("session-older", "Older", "model-a", "/w")
            },
        );
        must_append(&older, Message::user("hello"));
        must_append(&older, Message::assistant("hi"));
        must_append_usage_with_duration(
            &older,
            Usage {
                prompt_tokens: 100,
                completion_tokens: 50,
                total_tokens: 150,
                prompt_cache_hit_tokens: 60,
                prompt_cache_miss_tokens: 40,
                reasoning_tokens: 0,
            },
            0.5,
            Duration::from_secs(10),
        );
        // A legacy record without duration inherits the file's explicit
        // duration.
        older
            .append_usage(
                Usage {
                    prompt_tokens: 50,
                    completion_tokens: 10,
                    total_tokens: 60,
                    prompt_cache_hit_tokens: 20,
                    prompt_cache_miss_tokens: 30,
                    reasoning_tokens: 0,
                },
                0.25,
                "legacy",
            )
            .expect("legacy usage");

        let child = older
            .create_child(ChildSpec {
                parent_tool_call_id: "call-1".to_string(),
                agent_id: "agent-1".to_string(),
                agent_type: "explore".to_string(),
                description: "Child".to_string(),
                system_prompt: "prompt".to_string(),
                model: "model-b".to_string(),
            })
            .expect("child");
        must_append(&child, Message::user("child"));
        must_append_usage_with_duration(
            &child,
            Usage {
                prompt_tokens: 40,
                completion_tokens: 20,
                total_tokens: 60,
                prompt_cache_hit_tokens: 10,
                prompt_cache_miss_tokens: 30,
                reasoning_tokens: 0,
            },
            0.2,
            Duration::from_secs(5),
        );

        // Ensure the newer session really is newer on disk despite coarse
        // clocks.
        std::thread::sleep(Duration::from_millis(2));
        let newer = must_create(
            &store,
            SessionMeta {
                created_at: Some(base + chrono::Duration::hours(1)),
                ..meta("session-newer", "Newer", "model-a", "/w")
            },
        );
        must_append(&newer, Message::user("second"));
        must_append_usage_with_duration(
            &newer,
            Usage {
                prompt_tokens: 10,
                completion_tokens: 2,
                total_tokens: 12,
                prompt_cache_hit_tokens: 2,
                prompt_cache_miss_tokens: 8,
                reasoning_tokens: 0,
            },
            0.05,
            Duration::from_secs(4),
        );

        let stats = store.stats().expect("stats");
        assert_eq!(stats.session_count, 2);
        assert_eq!(stats.subagent_count, 1);
        assert_eq!(stats.turn_count, 4);
        assert_eq!(stats.message_count, 4);
        assert_eq!(
            stats.total_usage,
            Usage {
                prompt_tokens: 200,
                completion_tokens: 82,
                total_tokens: 282,
                prompt_cache_hit_tokens: 92,
                prompt_cache_miss_tokens: 108,
                reasoning_tokens: 0,
            }
        );
        assert_approx("total cost", stats.total_cost_usd, 1.0);
        assert_eq!(stats.total_duration, Duration::from_secs(19));
        assert_approx("cache hit rate", stats.cache_hit_rate, 92.0 / 200.0);
        assert_approx("avg tokens/sec", stats.avg_tokens_per_sec, 82.0 / 19.0);
        assert_eq!(stats.first_session_at, Some(base));
        assert!(stats.last_session_at > Some(base));

        assert_eq!(stats.models.len(), 2);
        assert_eq!(stats.models[0].model, "model-a");
        assert_eq!(stats.models[1].model, "model-b");
        let model_a = &stats.models[0];
        assert_eq!(model_a.sessions, 2);
        assert_eq!(model_a.turns, 3);
        assert_eq!(
            model_a.usage,
            Usage {
                prompt_tokens: 160,
                completion_tokens: 62,
                total_tokens: 222,
                prompt_cache_hit_tokens: 82,
                prompt_cache_miss_tokens: 78,
                reasoning_tokens: 0,
            }
        );
        assert_approx("model-a cost", model_a.cost_usd, 0.8);
        assert_eq!(model_a.duration, Duration::from_secs(14));
        assert_approx(
            "model-a tokens/sec",
            model_a.avg_tokens_per_sec,
            62.0 / 14.0,
        );
        let model_b = &stats.models[1];
        assert_eq!(model_b.sessions, 0);
        assert_eq!(model_b.turns, 1);
        assert_eq!(model_b.duration, Duration::from_secs(5));

        assert_eq!(stats.sessions.len(), 2);
        assert_eq!(stats.sessions[0].id, newer.id());
        assert_eq!(stats.sessions[1].id, older.id());
        let row = &stats.sessions[1];
        assert_eq!(row.name, "Older");
        assert_eq!(row.model, "model-a");
        assert_eq!(row.work_dir, "/w");
        assert_eq!(row.turns, 3);
        assert_eq!(row.messages, 3);
        assert_eq!(row.subagents, 1);
        assert_approx("row cache hit", row.cache_hit_rate, 90.0 / 190.0);
        assert_approx("row cost", row.cost_usd, 0.95);
        assert_eq!(row.duration, Duration::from_secs(15));
        assert_approx("row tokens/sec", row.avg_tokens_per_sec, 80.0 / 15.0);
    }

    #[test]
    fn append_usage_with_duration_persists() {
        let (_dir, store) = new_store();
        let session = must_create(&store, meta("dur-session", "", "model-x", ""));
        session
            .append_usage_with_duration(usage(10, 5, 15), 0.1, "p", Duration::from_millis(2500))
            .expect("usage with duration");
        // A zero duration must not be serialized as a field.
        session
            .append_usage(usage(1, 0, 1), 0.0, "p")
            .expect("usage without duration");

        let raw = fs::read_to_string(session.path()).expect("read transcript");
        let lines: Vec<&str> = raw.trim_end().split('\n').collect();
        assert_eq!(lines.len(), 3);
        assert!(
            lines[1].contains("\"duration_ms\":2500"),
            "usage record missing duration_ms: {}",
            lines[1]
        );
        assert!(
            !lines[2].contains("duration_ms"),
            "zero-duration record should omit duration_ms: {}",
            lines[2]
        );

        store.open(session.id()).expect("open");
        let stats = store.stats().expect("stats");
        assert_eq!(stats.sessions.len(), 1);
        assert_eq!(stats.sessions[0].duration, Duration::from_millis(2500));
        assert_eq!(stats.sessions[0].turns, 2);
    }

    #[test]
    fn stats_estimates_duration_from_timestamps() {
        let (_dir, store) = new_store();
        let base = timestamp("2024-01-01T00:00:00Z");
        let session = must_create(
            &store,
            SessionMeta {
                created_at: Some(base),
                ..meta("legacy", "", "m", "")
            },
        );
        // Simulate a legacy transcript: monotonic records with no
        // duration_ms, including an idle gap that must be capped.
        let timestamps = [
            base,
            base + chrono::Duration::minutes(1),
            base + chrono::Duration::minutes(31),
        ];
        for timestamp in timestamps {
            let record = Record {
                record_type: RECORD_USAGE.to_string(),
                timestamp: Some(timestamp),
                usage: Some(usage(1, 0, 1)),
                ..Record::default()
            };
            append_record(session.path(), &record).expect("append legacy usage");
        }

        let stats = store.stats().expect("stats");
        let want = Duration::from_secs(60) + MAX_GAP_ESTIMATE;
        assert_eq!(stats.sessions[0].duration, want);
    }

    #[test]
    fn delete_removes_parent_and_children() {
        let (_dir, store) = new_store();
        let parent = must_create(&store, meta("to-delete", "", "m", ""));
        parent
            .create_child(ChildSpec {
                parent_tool_call_id: "call-1".to_string(),
                agent_id: "agent-1".to_string(),
                agent_type: "explore".to_string(),
                description: "one".to_string(),
                model: "m".to_string(),
                ..ChildSpec::default()
            })
            .expect("child 1");
        parent
            .create_child(ChildSpec {
                parent_tool_call_id: "call-2".to_string(),
                agent_id: "agent-2".to_string(),
                agent_type: "plan".to_string(),
                description: "two".to_string(),
                model: "m".to_string(),
                ..ChildSpec::default()
            })
            .expect("child 2");
        let other = must_create(&store, meta("keep-me", "", "m", ""));

        let children = store.child_ids(parent.id()).expect("child ids");
        assert_eq!(children.len(), 2);

        store.delete(parent.id()).expect("delete");
        for id in children
            .iter()
            .chain(std::iter::once(&parent.id().to_string()))
        {
            match fs::metadata(store.path(id)) {
                Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::NotFound),
                Ok(_) => panic!("{id} still exists"),
            }
        }
        fs::metadata(store.path(other.id())).expect("unrelated session survives");
        assert!(store.delete(parent.id()).unwrap_err().is_not_found());
    }

    #[test]
    fn delete_rejects_path_traversal() {
        let (_dir, store) = new_store();
        for id in ["../escape", "a/b", "", ".."] {
            let error = store.delete(id).unwrap_err();
            assert!(
                error.is_invalid_id(),
                "delete({id:?}) = {error:?}, want invalid id"
            );
        }
    }
}
