//! `tern stats` — historical usage and activity across every session.

use std::io::Write;

use serde::Serialize;
use tern_provider::Usage;
use tern_session::{AggregateStats, ModelStats, SessionStatRow, Store};

use crate::Env;
use crate::cli::StatsArgs;
use crate::util::{
    format_cost, format_count, format_duration, format_rate, format_time, format_tokens_per_sec,
    render_table, truncate,
};

/// Runs `tern stats`.
pub fn run(args: StatsArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let store = match Store::new(&env.data_dir) {
        Ok(store) => store,
        Err(error) => {
            let _ = writeln!(err, "tern stats: {error}");
            return 1;
        }
    };
    let stats = match store.stats() {
        Ok(stats) => stats,
        Err(error) => {
            let _ = writeln!(err, "tern stats: {error}");
            return 1;
        }
    };

    if args.json {
        match serde_json::to_string_pretty(&StatsJson::from(&stats)) {
            Ok(text) => {
                let _ = writeln!(out, "{text}");
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern stats: encode JSON: {error}");
                1
            }
        }
    } else {
        let text = render(&stats);
        if let Err(error) = out.write_all(text.as_bytes()) {
            let _ = writeln!(err, "tern stats: write output: {error}");
            return 1;
        }
        0
    }
}

/// Renders the human-readable summary, per-model breakdown and recent sessions.
pub fn render(stats: &AggregateStats) -> String {
    let mut out = String::new();
    out.push_str("tern stats\n\n");
    out.push_str(&format!(
        "  {:<13} {}\n",
        "Sessions",
        session_label(stats.session_count, stats.subagent_count)
    ));
    out.push_str(&format!(
        "  {:<13} {}\n",
        "Turns",
        format_count(stats.turn_count)
    ));
    out.push_str(&format!(
        "  {:<13} {}\n",
        "Messages",
        format_count(stats.message_count)
    ));
    out.push_str(&format!(
        "  {:<13} {} prompt / {} completion / {} total\n",
        "Tokens",
        format_count(stats.total_usage.prompt_tokens),
        format_count(stats.total_usage.completion_tokens),
        format_count(usage_tokens(&stats.total_usage)),
    ));
    out.push_str(&format!(
        "  {:<13} {}\n",
        "Cache hit",
        format_rate(stats.cache_hit_rate)
    ));
    out.push_str(&format!(
        "  {:<13} {}\n",
        "Active",
        format_duration(stats.total_duration)
    ));
    out.push_str(&format!(
        "  {:<13} {}\n",
        "Avg speed",
        format_tokens_per_sec(stats.avg_tokens_per_sec)
    ));
    out.push_str(&format!(
        "  {:<13} {}\n",
        "Total cost",
        format_cost(stats.total_cost_usd)
    ));
    out.push_str(&format!(
        "  {:<13} {}\n",
        "First session",
        format_time(stats.first_session_at)
    ));
    out.push_str(&format!(
        "  {:<13} {}\n",
        "Last session",
        format_time(stats.last_session_at)
    ));

    if !stats.models.is_empty() {
        out.push_str("\nModels\n");
        let rows = stats
            .models
            .iter()
            .map(|model| {
                vec![
                    truncate(&model.model, 28),
                    format_count(model.sessions),
                    format_count(model.turns),
                    format_count(usage_tokens(&model.usage)),
                    format_rate(cache_rate(&model.usage)),
                    format_duration(model.duration),
                    format_tokens_per_sec(model.avg_tokens_per_sec),
                    format_cost(model.cost_usd),
                ]
            })
            .collect::<Vec<_>>();
        out.push_str(&render_table(
            &[
                "MODEL", "SESSIONS", "TURNS", "TOKENS", "CACHE", "ACTIVE", "TOK/S", "COST",
            ],
            &rows,
        ));
    }

    if !stats.sessions.is_empty() {
        const RECENT_LIMIT: usize = 10;
        out.push_str("\nRecent sessions\n");
        let limit = stats.sessions.len().min(RECENT_LIMIT);
        let rows = stats.sessions[..limit]
            .iter()
            .map(|row| {
                vec![
                    truncate(&row.id, 24),
                    truncate(&row.name, 24),
                    truncate(&row.model, 20),
                    format_count(row.turns),
                    format_count(usage_tokens(&row.usage)),
                    format_rate(row.cache_hit_rate),
                    format_duration(row.duration),
                    format_tokens_per_sec(row.avg_tokens_per_sec),
                    format_cost(row.cost_usd),
                    format_time(row.updated_at),
                ]
            })
            .collect::<Vec<_>>();
        out.push_str(&render_table(
            &[
                "ID", "NAME", "MODEL", "TURNS", "TOKENS", "CACHE", "ACTIVE", "TOK/S", "COST",
                "UPDATED",
            ],
            &rows,
        ));
        if stats.sessions.len() > limit {
            out.push_str(&format!(
                "  ... {} more session(s)\n",
                stats.sessions.len() - limit
            ));
        }
    }
    out
}

fn session_label(sessions: usize, subagents: usize) -> String {
    if subagents == 0 {
        format_count(sessions)
    } else {
        format!(
            "{} ({} sub-agent(s))",
            format_count(sessions),
            format_count(subagents)
        )
    }
}

fn usage_tokens(usage: &Usage) -> usize {
    if usage.total_tokens > 0 {
        usage.total_tokens
    } else {
        usage.prompt_tokens + usage.completion_tokens
    }
}

/// JSON view of [`AggregateStats`] with durations in milliseconds.
#[derive(Debug, Serialize)]
pub struct StatsJson {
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
    /// Prompt cache hit ratio.
    pub cache_hit_rate: f64,
    /// Aggregated cost in USD.
    pub total_cost_usd: f64,
    /// Aggregated active duration in milliseconds.
    pub total_duration_ms: u128,
    /// Completion tokens per second of active time.
    pub avg_tokens_per_sec: f64,
    /// Earliest session timestamp.
    pub first_session_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Newest activity timestamp.
    pub last_session_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Per-model rollup.
    pub models: Vec<ModelJson>,
    /// Per-session rollup.
    pub sessions: Vec<SessionJson>,
}

/// JSON view of [`ModelStats`].
#[derive(Debug, Serialize)]
pub struct ModelJson {
    /// Model name.
    pub model: String,
    /// Number of parent sessions.
    pub sessions: usize,
    /// Number of usage records.
    pub turns: usize,
    /// Aggregated token usage.
    pub usage: Usage,
    /// Aggregated cost in USD.
    pub cost_usd: f64,
    /// Aggregated active duration in milliseconds.
    pub duration_ms: u128,
    /// Completion tokens per second of active time.
    pub avg_tokens_per_sec: f64,
}

/// JSON view of [`SessionStatRow`].
#[derive(Debug, Serialize)]
pub struct SessionJson {
    /// Session id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Model name.
    pub model: String,
    /// Workspace root.
    pub work_dir: String,
    /// Creation timestamp.
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Newest activity timestamp.
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Usage records.
    pub turns: usize,
    /// Message records.
    pub messages: usize,
    /// Linked child transcripts.
    pub subagents: usize,
    /// Aggregated token usage.
    pub usage: Usage,
    /// Prompt cache hit ratio.
    pub cache_hit_rate: f64,
    /// Aggregated cost in USD.
    pub cost_usd: f64,
    /// Aggregated active duration in milliseconds.
    pub duration_ms: u128,
    /// Completion tokens per second of active time.
    pub avg_tokens_per_sec: f64,
}

impl From<&ModelStats> for ModelJson {
    fn from(stats: &ModelStats) -> Self {
        Self {
            model: stats.model.clone(),
            sessions: stats.sessions,
            turns: stats.turns,
            usage: stats.usage.clone(),
            cost_usd: stats.cost_usd,
            duration_ms: stats.duration.as_millis(),
            avg_tokens_per_sec: stats.avg_tokens_per_sec,
        }
    }
}

impl From<&SessionStatRow> for SessionJson {
    fn from(row: &SessionStatRow) -> Self {
        Self {
            id: row.id.clone(),
            name: row.name.clone(),
            model: row.model.clone(),
            work_dir: row.work_dir.clone(),
            created_at: row.created_at,
            updated_at: row.updated_at,
            turns: row.turns,
            messages: row.messages,
            subagents: row.subagents,
            usage: row.usage.clone(),
            cache_hit_rate: row.cache_hit_rate,
            cost_usd: row.cost_usd,
            duration_ms: row.duration.as_millis(),
            avg_tokens_per_sec: row.avg_tokens_per_sec,
        }
    }
}

impl From<&AggregateStats> for StatsJson {
    fn from(stats: &AggregateStats) -> Self {
        Self {
            session_count: stats.session_count,
            subagent_count: stats.subagent_count,
            turn_count: stats.turn_count,
            message_count: stats.message_count,
            total_usage: stats.total_usage.clone(),
            cache_hit_rate: stats.cache_hit_rate,
            total_cost_usd: stats.total_cost_usd,
            total_duration_ms: stats.total_duration.as_millis(),
            avg_tokens_per_sec: stats.avg_tokens_per_sec,
            first_session_at: stats.first_session_at,
            last_session_at: stats.last_session_at,
            models: stats.models.iter().map(ModelJson::from).collect(),
            sessions: stats.sessions.iter().map(SessionJson::from).collect(),
        }
    }
}

fn cache_rate(usage: &tern_provider::Usage) -> f64 {
    let denominator = usage.prompt_cache_hit_tokens + usage.prompt_cache_miss_tokens;
    if denominator > 0 {
        usage.prompt_cache_hit_tokens as f64 / denominator as f64
    } else if usage.prompt_tokens > 0 {
        usage.prompt_cache_hit_tokens as f64 / usage.prompt_tokens as f64
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn seed(env: &Env) {
        let store = Store::new(&env.data_dir).unwrap();
        let session = store
            .create(tern_session::SessionMeta {
                id: "session-stats".into(),
                name: "Stats Session".into(),
                model: "mock-model".into(),
                work_dir: env.work_dir.to_string_lossy().to_string(),
                ..tern_session::SessionMeta::default()
            })
            .unwrap();
        session
            .append_message(tern_provider::Message::user("hello stats"))
            .unwrap();
        session
            .append_usage_with_duration(
                tern_provider::Usage {
                    prompt_tokens: 100,
                    completion_tokens: 50,
                    total_tokens: 150,
                    prompt_cache_hit_tokens: 60,
                    prompt_cache_miss_tokens: 40,
                    ..tern_provider::Usage::default()
                },
                0.5,
                "hash",
                std::time::Duration::from_secs(10),
            )
            .unwrap();
    }

    #[test]
    fn text_and_json_reports_match_the_expected_shape() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let env = Env::for_test(&work, root.path());
        seed(&env);

        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(run(StatsArgs { json: false }, &env, &mut out, &mut err), 0);
        let text = String::from_utf8_lossy(&out).into_owned();
        for wanted in [
            "tern stats",
            "Sessions",
            "mock-model",
            "Stats Session",
            "150",
            "60.0%",
            "10.0s",
            "5.0 tok/s",
            "$0.5000",
        ] {
            assert!(text.contains(wanted), "missing {wanted:?}:\n{text}");
        }

        out.clear();
        assert_eq!(run(StatsArgs { json: true }, &env, &mut out, &mut err), 0);
        let stats: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(stats["session_count"], 1);
        assert_eq!(stats["turn_count"], 1);
        assert_eq!(stats["message_count"], 1);
        assert_eq!(stats["total_usage"]["total_tokens"], 150);
        assert_eq!(stats["total_cost_usd"], 0.5);
        assert_eq!(stats["models"].as_array().unwrap().len(), 1);
        assert_eq!(stats["sessions"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn empty_stats_render_without_panicking() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let env = Env::for_test(&work, root.path());
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(run(StatsArgs { json: false }, &env, &mut out, &mut err), 0);
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("tern stats"), "{text}");
        assert!(!text.contains("Recent sessions"), "{text}");
    }
}
