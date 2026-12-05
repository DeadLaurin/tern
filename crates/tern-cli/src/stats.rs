//! `tern stats` — historical usage and activity across every session.

use std::io::Write;

use serde::Serialize;
use tern_config::{ProviderKind, lookup_provider};
use tern_provider::Usage;
use tern_session::{
    AggregateStats, DailyStatRow, ModelStats, ProviderStatRow, SessionStatRow, Store, ToolStatRow,
};

use crate::Env;
use crate::cli::StatsArgs;
use crate::util::{
    format_cost, format_count, format_duration, format_rate, format_time, format_tokens_per_sec,
    render_table, truncate,
};

/// Runs `tern stats`.
pub async fn run(args: StatsArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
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

/// Renders the human-readable summary, activity sparkline, provider and tool
/// breakdowns, per-model breakdown and recent sessions.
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
        "Cache saved",
        format_cost(stats.estimated_cache_savings_usd)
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

    if !stats.daily.is_empty() {
        out.push_str("\nActivity (last 14 days)\n");
        let tokens = stats
            .daily
            .iter()
            .map(|day| day.total_tokens)
            .collect::<Vec<_>>();
        let first = stats
            .daily
            .first()
            .map(|day| day.date.as_str())
            .unwrap_or("-");
        let last = stats
            .daily
            .last()
            .map(|day| day.date.as_str())
            .unwrap_or("-");
        let total = tokens.iter().sum::<usize>();
        out.push_str(&format!(
            "  {}  {} → {}   {} tokens\n",
            sparkline(&tokens),
            first,
            last,
            format_count(total)
        ));
    }

    if !stats.providers.is_empty() {
        out.push_str("\nBy Provider\n");
        let rows = stats
            .providers
            .iter()
            .map(|provider| {
                vec![
                    truncate(&provider.provider, 24),
                    provider_kind(&provider.provider).to_string(),
                    format_count(provider.sessions),
                    format_count(provider.turns),
                    format_count(provider.tokens),
                    format_count(provider.cached_tokens),
                    format_cost(provider.cost_usd),
                ]
            })
            .collect::<Vec<_>>();
        out.push_str(&render_table(
            &[
                "PROVIDER", "TYPE", "SESSIONS", "TURNS", "TOKENS", "CACHED", "COST",
            ],
            &rows,
        ));
    }

    if !stats.top_tools.is_empty() {
        out.push_str("\nTop Tools\n");
        let rows = stats
            .top_tools
            .iter()
            .map(|tool| {
                let error_rate = if tool.calls == 0 {
                    0.0
                } else {
                    tool.errors as f64 / tool.calls as f64
                };
                vec![
                    truncate(&tool.name, 28),
                    format_count(tool.calls),
                    format_count(tool.errors),
                    format_rate(error_rate),
                ]
            })
            .collect::<Vec<_>>();
        out.push_str(&render_table(
            &["TOOL", "CALLS", "ERRORS", "ERROR RATE"],
            &rows,
        ));
    }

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
    /// Approximate USD saved by prompt caching.
    pub estimated_cache_savings_usd: f64,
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
    /// Trailing 14-day activity timeline, oldest day first.
    pub daily: Vec<DailyStatRow>,
    /// Per-provider breakdown.
    pub providers: Vec<ProviderStatRow>,
    /// Busiest tools across every transcript.
    pub top_tools: Vec<ToolStatRow>,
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
    /// Provider name (explicit or inferred).
    pub provider: String,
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
            provider: row.provider.clone(),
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
            estimated_cache_savings_usd: stats.estimated_cache_savings_usd,
            total_duration_ms: stats.total_duration.as_millis(),
            avg_tokens_per_sec: stats.avg_tokens_per_sec,
            first_session_at: stats.first_session_at,
            last_session_at: stats.last_session_at,
            models: stats.models.iter().map(ModelJson::from).collect(),
            sessions: stats.sessions.iter().map(SessionJson::from).collect(),
            daily: stats.daily.clone(),
            providers: stats.providers.clone(),
            top_tools: stats.top_tools.clone(),
        }
    }
}

/// Renders a Unicode sparkline (`▁▂▃▄▅▆▇█`) with one glyph per value.
pub fn sparkline(values: &[usize]) -> String {
    const GLYPHS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let max = values.iter().copied().max().unwrap_or(0);
    values
        .iter()
        .map(|value| {
            if max == 0 {
                GLYPHS[0]
            } else {
                let scaled = (*value as f64 / max as f64) * (GLYPHS.len() - 1) as f64;
                GLYPHS[scaled.round() as usize]
            }
        })
        .collect()
}

fn provider_kind(provider: &str) -> &'static str {
    match lookup_provider(provider).map(|preset| preset.kind) {
        Some(ProviderKind::Local) => "Local",
        Some(ProviderKind::Api) | None => "API",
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
                provider: "deepseek".into(),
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

    #[tokio::test]
    async fn text_and_json_reports_match_the_expected_shape() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let env = Env::for_test(&work, root.path());
        seed(&env);

        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(StatsArgs { json: false }, &env, &mut out, &mut err).await,
            0
        );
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
        assert_eq!(
            run(StatsArgs { json: true }, &env, &mut out, &mut err).await,
            0
        );
        let stats: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(stats["session_count"], 1);
        assert_eq!(stats["turn_count"], 1);
        assert_eq!(stats["message_count"], 1);
        assert_eq!(stats["total_usage"]["total_tokens"], 150);
        assert_eq!(stats["total_cost_usd"], 0.5);
        assert_eq!(stats["models"].as_array().unwrap().len(), 1);
        assert_eq!(stats["sessions"].as_array().unwrap().len(), 1);
        assert!(stats["estimated_cache_savings_usd"].is_number());
        assert_eq!(
            stats["daily"].as_array().unwrap().len(),
            tern_session::DAILY_WINDOW_DAYS
        );
        assert!(!stats["providers"].as_array().unwrap().is_empty());
        assert!(stats["top_tools"].is_array());
        assert_eq!(stats["sessions"][0]["provider"], "deepseek");
    }

    #[tokio::test]
    async fn empty_stats_render_without_panicking() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let env = Env::for_test(&work, root.path());
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(StatsArgs { json: false }, &env, &mut out, &mut err).await,
            0
        );
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("tern stats"), "{text}");
        assert!(!text.contains("Recent sessions"), "{text}");
    }

    #[test]
    fn sparkline_uses_the_eight_level_glyphs() {
        assert_eq!(sparkline(&[]), "");
        assert_eq!(sparkline(&[0, 0]), "▁▁");
        assert_eq!(sparkline(&[1, 2, 4, 8]), "▂▃▅█");
        assert_eq!(sparkline(&[5]).chars().count(), 1);
        assert!(sparkline(&[3, 1]).chars().all(|ch| "▁▂▃▄▅▆▇█".contains(ch)));
    }

    #[test]
    fn rich_render_includes_activity_providers_and_tools() {
        let stats = AggregateStats {
            session_count: 2,
            turn_count: 3,
            total_usage: Usage {
                prompt_tokens: 300,
                completion_tokens: 150,
                total_tokens: 450,
                ..Usage::default()
            },
            total_cost_usd: 0.25,
            estimated_cache_savings_usd: 0.04,
            daily: (0..tern_session::DAILY_WINDOW_DAYS)
                .map(|index| DailyStatRow {
                    date: format!("2026-01-{:02}", index + 1),
                    total_tokens: index * 10,
                    ..DailyStatRow::default()
                })
                .collect(),
            providers: vec![
                ProviderStatRow {
                    provider: "deepseek".into(),
                    sessions: 1,
                    turns: 2,
                    tokens: 300,
                    cached_tokens: 120,
                    cost_usd: 0.20,
                },
                ProviderStatRow {
                    provider: "ollama".into(),
                    sessions: 1,
                    turns: 1,
                    tokens: 150,
                    cached_tokens: 0,
                    cost_usd: 0.05,
                },
            ],
            top_tools: vec![ToolStatRow {
                name: "read".into(),
                calls: 9,
                errors: 1,
            }],
            ..AggregateStats::default()
        };
        let text = render(&stats);
        for wanted in [
            "Activity (last 14 days)",
            "\u{2581}",
            "By Provider",
            "deepseek",
            "API",
            "ollama",
            "Local",
            "Top Tools",
            "read",
            "Cache saved",
        ] {
            assert!(text.contains(wanted), "missing {wanted:?}:\n{text}");
        }
        assert!(!text.contains("CLI Subscription Quotas"), "{text}");
    }
}
