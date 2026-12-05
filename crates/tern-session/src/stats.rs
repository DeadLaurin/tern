//! Historical usage, cost and activity aggregation.
//!
//! Ported from Go's `internal/session/stats.go`. [`Store::stats`] scans every
//! parent transcript, rolls linked child sub-agent transcripts into their
//! parent row, and derives cache-hit rates and completion throughput from the
//! recorded usage and duration.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tern_provider::{Role, Usage};

use crate::session::{
    RECORD_MESSAGE, RECORD_META, RECORD_RENAME, RECORD_USAGE, SESSIONS_EXT, SUB_MARKER, Session,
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

/// Per-tool call and error counts in one session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolStatRow {
    /// Tool (function) name.
    pub name: String,
    /// Number of assistant tool calls for this tool.
    pub calls: usize,
    /// Number of tool results that reported an error.
    pub errors: usize,
}

/// One sub-agent's metadata and usage inside a session breakdown.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SubagentStatRow {
    /// Sub-agent id (the transcript suffix after `.sub.`).
    pub agent_id: String,
    /// Sub-agent type, for example `explore`.
    pub agent_type: String,
    /// Human-readable description.
    pub description: String,
    /// Lifecycle status.
    pub status: String,
    /// Token usage recorded by the sub-agent transcript itself.
    pub tokens: usize,
    /// Estimated cost recorded by the sub-agent transcript itself.
    pub cost_usd: f64,
}

/// Per-session activity breakdown: turns, tools and sub-agents.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionBreakdown {
    /// Session id.
    pub session_id: String,
    /// Display name.
    pub name: String,
    /// Token usage across the session and its descendants.
    pub total_tokens: usize,
    /// Estimated cost across the session and its descendants.
    pub total_cost_usd: f64,
    /// Number of user messages (turns) in the replayed transcript.
    pub turns: usize,
    /// Tool usage, busiest first.
    pub tools: Vec<ToolStatRow>,
    /// Sub-agent usage, most expensive first.
    pub subagents: Vec<SubagentStatRow>,
}

/// Builds the activity breakdown for one session.
///
/// Tool calls come from the replayed assistant messages; a matching tool
/// result counts as an error when its content starts with a failure marker.
/// Token and cost totals include every descendant transcript, while each
/// sub-agent row reports only its own recorded usage.
pub fn session_breakdown(session: &Session) -> SessionBreakdown {
    let messages = session.replay_messages();
    let (usage, cost) = session.total_usage();

    let mut turns = 0usize;
    let mut tools: Vec<ToolStatRow> = Vec::new();
    let mut call_names: HashMap<String, String> = HashMap::new();
    for message in &messages {
        match message.role {
            Role::User => turns += 1,
            Role::Assistant => {
                for call in &message.tool_calls {
                    let name = call.function.name.trim();
                    let name = if name.is_empty() { "unknown" } else { name };
                    match tools.iter_mut().find(|row| row.name == name) {
                        Some(row) => row.calls += 1,
                        None => tools.push(ToolStatRow {
                            name: name.to_string(),
                            calls: 1,
                            errors: 0,
                        }),
                    }
                    if !call.id.is_empty() {
                        call_names.insert(call.id.clone(), name.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    for message in &messages {
        if message.role != Role::Tool || !tool_result_is_error(&message.content) {
            continue;
        }
        let Some(name) = call_names.get(&message.tool_call_id) else {
            continue;
        };
        if let Some(row) = tools.iter_mut().find(|row| row.name == *name) {
            row.errors += 1;
        }
    }

    tools.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.name.cmp(&b.name)));

    let prefix = format!("{}{}", session.id(), SUB_MARKER);
    let mut children: Vec<(String, Session)> = session
        .list_children()
        .unwrap_or_default()
        .into_iter()
        .map(|child| {
            let agent_id = child
                .id()
                .strip_prefix(&prefix)
                .unwrap_or(child.id())
                .to_string();
            (agent_id, child)
        })
        .collect();
    children.sort_by(|a, b| a.0.cmp(&b.0));

    let links = session.subagents();
    let mut subagents: Vec<SubagentStatRow> = Vec::with_capacity(links.len() + children.len());
    let mut linked: Vec<String> = Vec::with_capacity(links.len());
    for link in &links {
        let child = children
            .iter()
            .find(|(agent_id, _)| *agent_id == link.agent_id);
        let (tokens, cost_usd) = match child {
            Some((_, child)) => {
                let (usage, cost) = child.usage();
                (usage.total_tokens, cost)
            }
            None => (0, 0.0),
        };
        let description = if link.description.is_empty() {
            child.map(|(_, child)| child.name()).unwrap_or_default()
        } else {
            link.description.clone()
        };
        subagents.push(SubagentStatRow {
            agent_id: link.agent_id.clone(),
            agent_type: link.agent_type.clone(),
            description,
            status: link.status.clone(),
            tokens,
            cost_usd,
        });
        linked.push(link.agent_id.clone());
    }

    // A child transcript without a link record still reports its usage.
    for (agent_id, child) in &children {
        if linked.contains(agent_id) {
            continue;
        }
        let (usage, cost) = child.usage();
        subagents.push(SubagentStatRow {
            agent_id: agent_id.clone(),
            agent_type: child.meta().agent_type.clone(),
            description: child.name(),
            status: "unknown".to_string(),
            tokens: usage.total_tokens,
            cost_usd: cost,
        });
    }

    subagents.sort_by(|a, b| {
        b.cost_usd
            .total_cmp(&a.cost_usd)
            .then_with(|| b.tokens.cmp(&a.tokens))
            .then_with(|| a.agent_id.cmp(&b.agent_id))
    });

    SessionBreakdown {
        session_id: session.id().to_string(),
        name: session.name(),
        total_tokens: usage.total_tokens,
        total_cost_usd: cost,
        turns,
        tools,
        subagents,
    }
}

impl Session {
    /// Builds this session's activity [`SessionBreakdown`].
    pub fn breakdown(&self) -> SessionBreakdown {
        session_breakdown(self)
    }
}

/// Whether a tool result reports a failure.
fn tool_result_is_error(content: &str) -> bool {
    let lowered = content.trim_start().to_lowercase();
    ["error", "failed", "failure", "exception", "panic"]
        .iter()
        .any(|marker| lowered.starts_with(marker))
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
    use tern_provider::{Message, ToolCall, Usage};

    use super::*;
    use crate::session::{
        ChildSpec, RECORD_USAGE, Record, SessionMeta, SubagentLink, append_record,
    };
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
    fn breakdown_counts_turns_tools_and_errors() {
        let (_dir, store) = new_store();
        let session = must_create(&store, meta("breakdown", "Breakdown", "m", "/w"));
        must_append(&session, Message::user("first turn"));
        must_append(&session, Message::user("second turn"));
        must_append(
            &session,
            Message::assistant("").with_tool_calls(vec![
                ToolCall::function("c1", "bash", r#"{"cmd":"ls"}"#),
                ToolCall::function("c2", "read_file", r#"{"path":"a"}"#),
            ]),
        );
        must_append(&session, Message::tool("c1", "Error: command failed"));
        must_append(&session, Message::tool("c2", "file contents fine"));
        must_append(
            &session,
            Message::assistant("").with_tool_calls(vec![
                ToolCall::function("c3", "bash", r#"{"cmd":"cat b"}"#),
                ToolCall::function("c4", "grep", r#"{"pattern":"x"}"#),
            ]),
        );
        must_append(&session, Message::tool("c3", "error: not found"));
        must_append(&session, Message::tool("c4", "Failed to read"));
        session
            .append_usage(usage(100, 20, 120), 0.5, "h")
            .expect("usage");

        let breakdown = session.breakdown();
        assert_eq!(breakdown, session_breakdown(&session));
        assert_eq!(breakdown.session_id, session.id());
        assert_eq!(breakdown.name, "Breakdown");
        assert_eq!(breakdown.turns, 2);
        assert_eq!(breakdown.total_tokens, 120);
        assert_approx("total cost", breakdown.total_cost_usd, 0.5);
        assert_eq!(
            breakdown.tools,
            vec![
                ToolStatRow {
                    name: "bash".to_string(),
                    calls: 2,
                    errors: 2,
                },
                ToolStatRow {
                    name: "grep".to_string(),
                    calls: 1,
                    errors: 1,
                },
                ToolStatRow {
                    name: "read_file".to_string(),
                    calls: 1,
                    errors: 0,
                },
            ]
        );
        assert!(breakdown.subagents.is_empty());
    }

    #[test]
    fn breakdown_empty_session() {
        let (_dir, store) = new_store();
        let session = must_create(&store, meta("empty", "", "m", ""));
        let breakdown = session.breakdown();
        assert_eq!(breakdown.session_id, session.id());
        assert_eq!(breakdown.turns, 0);
        assert_eq!(breakdown.total_tokens, 0);
        assert_eq!(breakdown.total_cost_usd, 0.0);
        assert!(breakdown.tools.is_empty());
        assert!(breakdown.subagents.is_empty());
    }

    #[test]
    fn breakdown_includes_subagents_and_rollup() {
        let (_dir, store) = new_store();
        let parent = must_create(&store, meta("parent", "Parent", "m", "/w"));
        must_append(&parent, Message::user("delegate work"));
        parent
            .append_usage(usage(100, 20, 120), 0.5, "p")
            .expect("parent usage");

        let cheap = parent
            .create_child(ChildSpec {
                parent_tool_call_id: "call-1".to_string(),
                agent_id: "agent-1".to_string(),
                agent_type: "explore".to_string(),
                description: "Cheap scout".to_string(),
                ..ChildSpec::default()
            })
            .expect("child one");
        must_append(&cheap, Message::user("look around"));
        cheap
            .append_usage(usage(20, 10, 30), 0.2, "c")
            .expect("child one usage");
        parent
            .append_subagent_link(SubagentLink {
                parent_tool_call_id: "call-1".to_string(),
                agent_id: "agent-1".to_string(),
                agent_type: "explore".to_string(),
                description: "Cheap scout".to_string(),
                status: "done".to_string(),
                ..SubagentLink::default()
            })
            .expect("update link");

        let expensive = parent
            .create_child(ChildSpec {
                parent_tool_call_id: "call-2".to_string(),
                agent_id: "agent-2".to_string(),
                agent_type: "plan".to_string(),
                description: "Expensive planner".to_string(),
                ..ChildSpec::default()
            })
            .expect("child two");
        must_append(&expensive, Message::user("plan it"));
        expensive
            .append_usage(usage(50, 10, 60), 0.4, "c")
            .expect("child two usage");

        // A child transcript with no link record is still reported.
        let orphan = must_create(
            &store,
            SessionMeta {
                id: format!("{}{}agent-3", parent.id(), SUB_MARKER),
                name: "Orphan scout".to_string(),
                parent_session_id: parent.id().to_string(),
                agent_type: "scout".to_string(),
                ..SessionMeta::default()
            },
        );
        must_append(&orphan, Message::user("orphan turn"));
        orphan
            .append_usage(usage(5, 5, 10), 0.05, "o")
            .expect("orphan usage");

        let breakdown = parent.breakdown();
        assert_eq!(breakdown.turns, 1, "only parent user messages count");
        assert_eq!(breakdown.total_tokens, 220, "parent plus every child");
        assert_approx("rollup cost", breakdown.total_cost_usd, 1.15);

        assert_eq!(breakdown.subagents.len(), 3);
        let ids: Vec<&str> = breakdown
            .subagents
            .iter()
            .map(|row| row.agent_id.as_str())
            .collect();
        assert_eq!(ids, vec!["agent-2", "agent-1", "agent-3"]);

        let planner = &breakdown.subagents[0];
        assert_eq!(planner.agent_type, "plan");
        assert_eq!(planner.description, "Expensive planner");
        assert_eq!(planner.status, "running");
        assert_eq!(planner.tokens, 60);
        assert_approx("planner cost", planner.cost_usd, 0.4);

        let scout = &breakdown.subagents[1];
        assert_eq!(scout.description, "Cheap scout");
        assert_eq!(scout.status, "done");
        assert_eq!(scout.tokens, 30);
        assert_approx("scout cost", scout.cost_usd, 0.2);

        let orphan_row = &breakdown.subagents[2];
        assert_eq!(orphan_row.agent_type, "scout");
        assert_eq!(orphan_row.description, "Orphan scout");
        assert_eq!(orphan_row.status, "unknown");
        assert_eq!(orphan_row.tokens, 10);
        assert_approx("orphan cost", orphan_row.cost_usd, 0.05);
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
