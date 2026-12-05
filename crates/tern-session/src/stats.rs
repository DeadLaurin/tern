//! Historical usage, cost and activity aggregation.
//!
//! Ported from Go's `internal/session/stats.go`. [`Store::stats`] scans every
//! parent transcript, rolls linked child sub-agent transcripts into their
//! parent row, and derives cache-hit rates and completion throughput from the
//! recorded usage and duration.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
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

/// Number of days in the trailing activity timeline reported by
/// [`AggregateStats::daily`].
pub const DAILY_WINDOW_DAYS: usize = 14;

/// Number of tools in [`AggregateStats::top_tools`].
pub const TOP_TOOLS_LIMIT: usize = 12;

/// Share of a cached prompt token that prompt caching saves relative to a
/// cache miss.
///
/// DeepSeek bills cache hits at roughly a tenth of the miss price, so the
/// reported [`AggregateStats::estimated_cache_savings_usd`] assumes 90%.
const CACHE_HIT_DISCOUNT: f64 = 0.9;

/// Fallback prompt price used to value cache hits when a transcript recorded
/// no cost (subscription CLIs and local providers).
const DEFAULT_CACHE_MISS_PRICE_USD_PER_MILLION_TOKENS: f64 = 0.27;

/// Serde adapter that renders [`Duration`] as whole milliseconds.
mod duration_millis {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        value: &Duration,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(u64::try_from(value.as_millis()).unwrap_or(u64::MAX))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Duration, D::Error> {
        Ok(Duration::from_millis(u64::deserialize(deserializer)?))
    }
}

/// Usage aggregated for one model across all transcripts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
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
    /// Aggregated active duration, serialized as milliseconds.
    #[serde(with = "duration_millis")]
    pub duration: Duration,
    /// Completion tokens per second of active time.
    pub avg_tokens_per_sec: f64,
}

/// Per-session row of the usage/activity report.
///
/// Usage, cost and duration include the session's linked child sub-agent
/// transcripts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionStatRow {
    /// Session id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Model name.
    pub model: String,
    /// Provider that powered the session, explicit or inferred from `model`.
    pub provider: String,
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
    /// Aggregated active duration, serialized as milliseconds.
    #[serde(with = "duration_millis")]
    pub duration: Duration,
    /// Completion tokens per second of active time.
    pub avg_tokens_per_sec: f64,
}

/// One day of store-wide activity.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DailyStatRow {
    /// Calendar day in UTC, formatted `YYYY-MM-DD`.
    pub date: String,
    /// Parent sessions active that day.
    pub sessions: usize,
    /// Usage records (turns) that day.
    pub turns: usize,
    /// Prompt tokens consumed that day.
    pub prompt_tokens: usize,
    /// Prompt tokens served from cache that day.
    pub cached_tokens: usize,
    /// Completion tokens produced that day.
    pub completion_tokens: usize,
    /// Total tokens that day.
    pub total_tokens: usize,
    /// Estimated cost that day in US dollars.
    pub cost_usd: f64,
}

/// Store-wide usage attributed to one provider family.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderStatRow {
    /// Provider name, explicit or inferred from the model.
    pub provider: String,
    /// Parent sessions that ran at least one turn on this provider.
    pub sessions: usize,
    /// Usage records (turns) on this provider.
    pub turns: usize,
    /// Total tokens on this provider.
    pub tokens: usize,
    /// Prompt tokens served from cache on this provider.
    pub cached_tokens: usize,
    /// Estimated cost on this provider in US dollars.
    pub cost_usd: f64,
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
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AggregateStats {
    /// Number of parent sessions.
    pub session_count: usize,
    /// Number of linked child transcripts.
    pub subagent_count: usize,
    /// Number of sub-agent transcripts, mirroring `subagent_count` for
    /// analytics consumers.
    pub total_subagents: usize,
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
    /// Approximate US dollars saved by prompt caching across the store.
    pub estimated_cache_savings_usd: f64,
    /// Aggregated active duration, serialized as milliseconds.
    #[serde(with = "duration_millis")]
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
    /// Trailing [`DAILY_WINDOW_DAYS`]-day activity timeline, oldest day first
    /// and zero-filled for quiet days.
    pub daily: Vec<DailyStatRow>,
    /// Per-provider breakdown, highest token volume first.
    pub providers: Vec<ProviderStatRow>,
    /// Busiest tools across every transcript, at most [`TOP_TOOLS_LIMIT`].
    pub top_tools: Vec<ToolStatRow>,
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
    daily: HashMap<NaiveDate, DailyTotals>,
    tools: Vec<ToolStatRow>,
    call_names: HashMap<String, String>,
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

    fn provider(&self) -> &str {
        self.meta.resolved_provider()
    }
}

/// Token totals for one calendar day.
#[derive(Debug, Clone, Default)]
struct DailyTotals {
    turns: usize,
    prompt_tokens: usize,
    cached_tokens: usize,
    completion_tokens: usize,
    total_tokens: usize,
    cost_usd: f64,
}

impl DailyTotals {
    fn add(&mut self, other: &DailyTotals) {
        self.turns += other.turns;
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(other.cached_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(other.completion_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.cost_usd += other.cost_usd;
    }
}

/// Store-level day bucket that also tracks which parent sessions were active.
#[derive(Debug, Default)]
struct DailyAgg {
    sessions: HashSet<String>,
    totals: DailyTotals,
}

/// Store-level provider bucket.
#[derive(Debug, Default)]
struct ProviderAgg {
    sessions: HashSet<String>,
    turns: usize,
    usage: Usage,
    cost_usd: f64,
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
        let mut providers: Vec<(String, ProviderAgg)> = Vec::new();
        let mut daily: HashMap<NaiveDate, DailyAgg> = HashMap::new();
        let mut tools: Vec<ToolStatRow> = Vec::new();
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
                provider: parent.provider().to_string(),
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
            add_provider(
                &mut providers,
                &id,
                parent.provider(),
                parent.turns,
                &parent.usage,
                parent.cost_usd,
            );
            merge_daily(&mut daily, &id, &parent.daily);
            merge_tools(&mut tools, &parent.tools);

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
                add_provider(
                    &mut providers,
                    &id,
                    child.provider(),
                    child.turns,
                    &child.usage,
                    child.cost_usd,
                );
                merge_daily(&mut daily, &id, &child.daily);
                merge_tools(&mut tools, &child.tools);
            }

            row.cache_hit_rate = cache_hit_rate(&row.usage);
            row.avg_tokens_per_sec = tokens_per_second(&row.usage, row.duration);
            out.session_count += 1;
            out.subagent_count += children.len();
            out.turn_count += row.turns;
            out.message_count += row.messages;
            out.total_usage = add_usage(&out.total_usage, &row.usage);
            out.total_cost_usd += row.cost_usd;
            out.estimated_cache_savings_usd += cache_savings_usd(&row.usage, row.cost_usd);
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

        out.providers = providers
            .into_iter()
            .map(|(provider, aggregate)| ProviderStatRow {
                provider,
                sessions: aggregate.sessions.len(),
                turns: aggregate.turns,
                tokens: aggregate.usage.total_tokens,
                cached_tokens: aggregate.usage.prompt_cache_hit_tokens,
                cost_usd: aggregate.cost_usd,
            })
            .collect();
        out.providers.sort_by(|a, b| {
            b.tokens
                .cmp(&a.tokens)
                .then_with(|| b.cost_usd.total_cmp(&a.cost_usd))
                .then_with(|| a.provider.cmp(&b.provider))
        });

        out.daily = daily_timeline(&daily, Utc::now().date_naive());

        tools.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.name.cmp(&b.name)));
        tools.truncate(TOP_TOOLS_LIMIT);
        out.top_tools = tools;

        out.total_subagents = out.subagent_count;

        out.sessions.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.id.cmp(&a.id))
        });

        Ok(out)
    }
}

/// Adds one transcript's usage to the provider bucket for `provider`.
fn add_provider(
    providers: &mut Vec<(String, ProviderAgg)>,
    session_id: &str,
    provider: &str,
    turns: usize,
    usage: &Usage,
    cost_usd: f64,
) {
    let provider = provider.trim();
    let provider = if provider.is_empty() {
        "other"
    } else {
        provider
    };
    let index = match providers.iter().position(|(name, _)| name == provider) {
        Some(index) => index,
        None => {
            providers.push((provider.to_string(), ProviderAgg::default()));
            providers.len() - 1
        }
    };
    let aggregate = &mut providers[index].1;
    aggregate.sessions.insert(session_id.to_string());
    aggregate.turns += turns;
    aggregate.usage = add_usage(&aggregate.usage, usage);
    aggregate.cost_usd += cost_usd;
}

/// Merges one transcript's per-day totals into the store-level buckets.
fn merge_daily(
    daily: &mut HashMap<NaiveDate, DailyAgg>,
    session_id: &str,
    source: &HashMap<NaiveDate, DailyTotals>,
) {
    for (date, totals) in source {
        let bucket = daily.entry(*date).or_default();
        bucket.sessions.insert(session_id.to_string());
        bucket.totals.add(totals);
    }
}

/// Merges one transcript's tool counts into the store-wide rows.
fn merge_tools(tools: &mut Vec<ToolStatRow>, source: &[ToolStatRow]) {
    for row in source {
        match tools.iter_mut().find(|existing| existing.name == row.name) {
            Some(existing) => {
                existing.calls += row.calls;
                existing.errors += row.errors;
            }
            None => tools.push(row.clone()),
        }
    }
}

/// Builds the chronological, zero-filled trailing timeline ending `today`.
fn daily_timeline(daily: &HashMap<NaiveDate, DailyAgg>, today: NaiveDate) -> Vec<DailyStatRow> {
    let mut rows = Vec::with_capacity(DAILY_WINDOW_DAYS);
    for back in (0..DAILY_WINDOW_DAYS).rev() {
        let date = today - chrono::Duration::days(back as i64);
        let bucket = daily.get(&date);
        let totals = bucket.map(|bucket| &bucket.totals);
        rows.push(DailyStatRow {
            date: date.format("%Y-%m-%d").to_string(),
            sessions: bucket.map_or(0, |bucket| bucket.sessions.len()),
            turns: totals.map_or(0, |totals| totals.turns),
            prompt_tokens: totals.map_or(0, |totals| totals.prompt_tokens),
            cached_tokens: totals.map_or(0, |totals| totals.cached_tokens),
            completion_tokens: totals.map_or(0, |totals| totals.completion_tokens),
            total_tokens: totals.map_or(0, |totals| totals.total_tokens),
            cost_usd: totals.map_or(0.0, |totals| totals.cost_usd),
        });
    }
    rows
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
        let timestamp = record.timestamp;
        if let Some(timestamp) = timestamp {
            // Any timestamped record marks the day as active, so a day with
            // messages but no usage still shows up on the timeline.
            stats.daily.entry(timestamp.date_naive()).or_default();
        }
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
            if let Some(timestamp) = timestamp {
                let day = stats.daily.entry(timestamp.date_naive()).or_default();
                day.turns += 1;
                day.prompt_tokens = day.prompt_tokens.saturating_add(usage.prompt_tokens);
                day.cached_tokens = day
                    .cached_tokens
                    .saturating_add(usage.prompt_cache_hit_tokens);
                day.completion_tokens = day
                    .completion_tokens
                    .saturating_add(usage.completion_tokens);
                day.total_tokens = day.total_tokens.saturating_add(usage.total_tokens);
                day.cost_usd += record.cost_usd;
            }
        }
        if record.record_type == RECORD_MESSAGE
            && let Some(message) = record.message
        {
            stats.messages += 1;
            match message.role {
                Role::Assistant => {
                    for call in &message.tool_calls {
                        let name = call.function.name.trim();
                        let name = if name.is_empty() { "unknown" } else { name };
                        match stats.tools.iter_mut().find(|row| row.name == name) {
                            Some(row) => row.calls += 1,
                            None => stats.tools.push(ToolStatRow {
                                name: name.to_string(),
                                calls: 1,
                                errors: 0,
                            }),
                        }
                        if !call.id.is_empty() {
                            stats.call_names.insert(call.id.clone(), name.to_string());
                        }
                    }
                }
                Role::Tool => {
                    if tool_result_is_error(&message.content)
                        && let Some(name) = stats.call_names.get(&message.tool_call_id)
                        && let Some(row) = stats.tools.iter_mut().find(|row| row.name == *name)
                    {
                        row.errors += 1;
                    }
                }
                _ => {}
            }
        }
        if let Some(timestamp) = timestamp {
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

/// Prompt-caching savings implied by one session's usage and recorded cost.
///
/// The estimate prices each cache hit from the session's own cost per billable
/// token when a cost was recorded, and from a conservative fallback prompt
/// price for subscription and local providers that report no cost.
fn cache_savings_usd(usage: &Usage, cost_usd: f64) -> f64 {
    let cached = usage.prompt_cache_hit_tokens;
    if cached == 0 {
        return 0.0;
    }
    let mut billable = usage.prompt_cache_miss_tokens + usage.completion_tokens;
    if billable == 0 {
        billable = usage.prompt_tokens + usage.completion_tokens;
    }
    let per_token = if cost_usd > 0.0 && billable > 0 {
        cost_usd / billable as f64
    } else {
        DEFAULT_CACHE_MISS_PRICE_USD_PER_MILLION_TOKENS / 1_000_000.0
    };
    cached as f64 * per_token * CACHE_HIT_DISCOUNT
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
    let denominator = usage
        .prompt_cache_hit_tokens
        .saturating_add(usage.prompt_cache_miss_tokens);
    let rate = if denominator > 0 {
        usage.prompt_cache_hit_tokens as f64 / denominator as f64
    } else if usage.prompt_tokens > 0 {
        usage.prompt_cache_hit_tokens as f64 / usage.prompt_tokens as f64
    } else {
        0.0
    };
    rate.clamp(0.0, 1.0)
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
        ChildSpec, RECORD_MESSAGE, RECORD_USAGE, Record, SessionMeta, SubagentLink, append_record,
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

    fn at(date: chrono::NaiveDate, hour: u32) -> DateTime<Utc> {
        date.and_hms_opt(hour, 0, 0).expect("time").and_utc()
    }

    fn append_usage_at(session: &Session, usage: Usage, cost: f64, when: DateTime<Utc>) {
        append_record(
            session.path(),
            &Record {
                record_type: RECORD_USAGE.to_string(),
                timestamp: Some(when),
                usage: Some(usage),
                cost_usd: cost,
                ..Record::default()
            },
        )
        .expect("append stamped usage");
    }

    fn append_message_at(session: &Session, message: Message, when: DateTime<Utc>) {
        append_record(
            session.path(),
            &Record {
                record_type: RECORD_MESSAGE.to_string(),
                timestamp: Some(when),
                message: Some(message),
                ..Record::default()
            },
        )
        .expect("append stamped message");
    }

    #[test]
    fn stats_daily_providers_tools_and_subagents() {
        let (_dir, store) = new_store();
        let today = Utc::now().date_naive();
        let day = |back: i64| today - chrono::Duration::days(back);

        // Explicit provider, two usage days, and tool activity.
        let explicit = must_create(
            &store,
            SessionMeta {
                id: "session-explicit".to_string(),
                name: "Explicit".to_string(),
                model: "deepseek-v4-pro".to_string(),
                provider: "deepseek-code".to_string(),
                work_dir: "/w".to_string(),
                created_at: Some(at(day(1), 8)),
                ..SessionMeta::default()
            },
        );
        append_usage_at(
            &explicit,
            Usage {
                prompt_tokens: 80,
                completion_tokens: 20,
                total_tokens: 100,
                prompt_cache_hit_tokens: 60,
                prompt_cache_miss_tokens: 20,
                reasoning_tokens: 0,
            },
            0.5,
            at(day(1), 9),
        );
        append_message_at(
            &explicit,
            Message::assistant("").with_tool_calls(vec![
                ToolCall::function("c1", "bash", r#"{"cmd":"ls"}"#),
                ToolCall::function("c2", "read_file", r#"{"path":"a"}"#),
            ]),
            at(day(1), 9),
        );
        append_message_at(
            &explicit,
            Message::tool("c1", "Error: command failed"),
            at(day(1), 9),
        );
        append_message_at(
            &explicit,
            Message::tool("c2", "file contents fine"),
            at(day(1), 9),
        );
        append_usage_at(&explicit, usage(40, 10, 50), 0.25, at(day(0), 10));

        // Inferred provider from the model name.
        let inferred = must_create(
            &store,
            SessionMeta {
                id: "session-inferred".to_string(),
                name: "Inferred".to_string(),
                model: "gpt-4o".to_string(),
                work_dir: "/w".to_string(),
                created_at: Some(at(day(2), 8)),
                ..SessionMeta::default()
            },
        );
        append_usage_at(&inferred, usage(160, 40, 200), 0.9, at(day(2), 9));
        append_message_at(
            &inferred,
            Message::assistant("").with_tool_calls(vec![ToolCall::function(
                "c3",
                "bash",
                r#"{"cmd":"pwd"}"#,
            )]),
            at(day(2), 9),
        );
        append_message_at(
            &inferred,
            Message::tool("c3", "failed to run"),
            at(day(2), 9),
        );

        // A sub-agent with its own model/provider rolls into the parent.
        let child = explicit
            .create_child(ChildSpec {
                parent_tool_call_id: "c1".to_string(),
                agent_id: "agent-1".to_string(),
                agent_type: "explore".to_string(),
                description: "Scout".to_string(),
                model: "claude-sonnet-4".to_string(),
                ..ChildSpec::default()
            })
            .expect("child");
        append_usage_at(&child, usage(25, 5, 30), 0.1, at(day(3), 11));

        // Another inferred provider, on its own day.
        let claude = must_create(
            &store,
            SessionMeta {
                id: "session-claude".to_string(),
                name: "Claude".to_string(),
                model: "claude-sonnet-4".to_string(),
                work_dir: "/w".to_string(),
                created_at: Some(at(day(4), 8)),
                ..SessionMeta::default()
            },
        );
        append_usage_at(&claude, usage(25, 5, 30), 0.15, at(day(4), 9));

        let stats = store.stats().expect("stats");

        // 14 chronological, zero-filled days ending today.
        assert_eq!(stats.daily.len(), DAILY_WINDOW_DAYS);
        assert_eq!(
            stats.daily.last().expect("today").date,
            day(0).format("%Y-%m-%d").to_string()
        );
        assert_eq!(stats.daily[0].date, day(13).format("%Y-%m-%d").to_string());
        for pair in stats.daily.windows(2) {
            assert!(pair[0].date < pair[1].date, "{:?}", pair);
        }
        let quiet = stats
            .daily
            .iter()
            .find(|row| row.date == day(10).format("%Y-%m-%d").to_string())
            .expect("quiet day");
        assert_eq!(quiet.total_tokens, 0);
        assert_eq!(quiet.sessions, 0);

        let row_for = |back: i64| {
            let date = day(back).format("%Y-%m-%d").to_string();
            stats
                .daily
                .iter()
                .find(|row| row.date == date)
                .expect("daily row")
        };
        let yesterday = row_for(1);
        assert_eq!(yesterday.sessions, 1);
        assert_eq!(yesterday.turns, 1);
        assert_eq!(yesterday.prompt_tokens, 80);
        assert_eq!(yesterday.cached_tokens, 60);
        assert_eq!(yesterday.completion_tokens, 20);
        assert_eq!(yesterday.total_tokens, 100);
        assert_approx("yesterday cost", yesterday.cost_usd, 0.5);
        assert_eq!(row_for(0).total_tokens, 50);
        assert_eq!(row_for(2).total_tokens, 200);
        assert_eq!(row_for(2).sessions, 1);
        // The child's day counts once for its parent session.
        assert_eq!(row_for(3).total_tokens, 30);
        assert_eq!(row_for(3).sessions, 1);

        // Providers: sorted by tokens desc, explicit and inferred.
        assert_eq!(stats.providers.len(), 3);
        let by_name = |name: &str| {
            stats
                .providers
                .iter()
                .find(|row| row.provider == name)
                .unwrap_or_else(|| panic!("missing provider {name}: {:?}", stats.providers))
        };
        assert_eq!(
            stats
                .providers
                .iter()
                .map(|row| row.provider.as_str())
                .collect::<Vec<_>>(),
            vec!["openai", "deepseek-code", "claude"]
        );
        let openai = by_name("openai");
        assert_eq!(openai.sessions, 1);
        assert_eq!(openai.turns, 1);
        assert_eq!(openai.tokens, 200);
        assert_approx("openai cost", openai.cost_usd, 0.9);
        let deepseek = by_name("deepseek-code");
        assert_eq!(deepseek.sessions, 1);
        assert_eq!(deepseek.turns, 3);
        // The child inherits the parent's explicit provider.
        assert_eq!(deepseek.tokens, 180);
        assert_eq!(deepseek.cached_tokens, 60);
        assert_approx("deepseek cost", deepseek.cost_usd, 0.85);
        let claude = by_name("claude");
        assert_eq!(claude.sessions, 1);
        assert_eq!(claude.tokens, 30);

        // Session rows carry the resolved provider.
        assert_eq!(
            stats
                .sessions
                .iter()
                .find(|row| row.id == explicit.id())
                .map(|row| row.provider.as_str()),
            Some("deepseek-code")
        );
        assert_eq!(
            stats
                .sessions
                .iter()
                .find(|row| row.id == inferred.id())
                .map(|row| row.provider.as_str()),
            Some("openai")
        );

        // Tools merge across sessions.
        assert_eq!(stats.top_tools.len(), 2);
        assert_eq!(
            stats.top_tools[0],
            ToolStatRow {
                name: "bash".to_string(),
                calls: 2,
                errors: 2,
            }
        );
        assert_eq!(
            stats.top_tools[1],
            ToolStatRow {
                name: "read_file".to_string(),
                calls: 1,
                errors: 0,
            }
        );

        assert_eq!(stats.total_subagents, 1);
        assert_eq!(stats.subagent_count, 1);
        assert!(stats.estimated_cache_savings_usd > 0.0);
    }

    #[test]
    fn aggregate_stats_json_round_trips() {
        let (_dir, store) = new_store();
        let session = must_create(&store, meta("json", "Json", "deepseek-v4-pro", "/w"));
        session
            .append_usage(
                Usage {
                    prompt_tokens: 10,
                    completion_tokens: 5,
                    total_tokens: 15,
                    prompt_cache_hit_tokens: 5,
                    prompt_cache_miss_tokens: 5,
                    reasoning_tokens: 0,
                },
                0.01,
                "h",
            )
            .expect("usage");

        let stats = store.stats().expect("stats");
        let value = serde_json::to_value(&stats).expect("serialize stats");
        assert_eq!(
            value["daily"].as_array().expect("daily array").len(),
            DAILY_WINDOW_DAYS
        );
        assert_eq!(value["providers"][0]["provider"], "deepseek");
        assert_eq!(value["sessions"][0]["provider"], "deepseek");
        assert!(value["total_duration"].is_u64());
        assert!(value["estimated_cache_savings_usd"].as_f64().unwrap_or(0.0) > 0.0);

        let decoded: AggregateStats =
            serde_json::from_value(value.clone()).expect("deserialize stats");
        // Durations are serialized as whole milliseconds, so compare the
        // re-encoded view instead of the in-memory nanosecond value.
        assert_eq!(serde_json::to_value(&decoded).expect("reserialize"), value);
    }

    #[test]
    fn cache_hit_rate_is_clamped_to_one() {
        let bogus = Usage {
            prompt_tokens: 10,
            prompt_cache_hit_tokens: 50,
            prompt_cache_miss_tokens: 0,
            ..Usage::default()
        };
        assert_eq!(cache_hit_rate(&bogus), 1.0);

        let partial = Usage {
            prompt_cache_hit_tokens: 3,
            prompt_cache_miss_tokens: 1,
            ..Usage::default()
        };
        assert_approx("partial", cache_hit_rate(&partial), 0.75);

        let empty = Usage::default();
        assert_eq!(cache_hit_rate(&empty), 0.0);
    }

    #[test]
    fn stats_loads_legacy_headers_without_provider() {
        let (_dir, store) = new_store();
        let path = store.path("legacy");
        let today = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let raw = format!(
            "{{\"type\":\"meta\",\"timestamp\":\"{today}\",\"meta\":{{\"id\":\"legacy\",\"name\":\"Legacy\",\"model\":\"claude-sonnet-4\",\"created_at\":\"{today}\"}}}}\n\
             {{\"type\":\"usage\",\"timestamp\":\"{today}\",\"usage\":{{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}},\"cost_usd\":0.1}}\n"
        );
        fs::write(&path, raw).expect("write legacy transcript");

        let stats = store.stats().expect("stats");
        assert_eq!(stats.session_count, 1);
        assert_eq!(stats.sessions[0].provider, "claude");
        assert_eq!(stats.providers.len(), 1);
        assert_eq!(stats.providers[0].provider, "claude");
        assert_eq!(stats.providers[0].tokens, 3);
        assert_eq!(stats.total_usage.total_tokens, 3);
        let today_row = stats.daily.last().expect("today row");
        assert_eq!(today_row.total_tokens, 3);
    }
}
