//! `tern sessions`, `tern undo` and `tern log`.
//!
//! Session ids are validated by [`tern_session::Store`] before they reach the
//! filesystem. Undo is intentionally scoped to the latest session of the
//! *current* workspace so a destructive rollback can never touch a different
//! project.

use std::io::{BufRead, Write};
use std::path::PathBuf;

use serde::Serialize;

use crate::Env;
use crate::cli::{
    SessionsArgs, SessionsCommand, SessionsDeleteArgs, SessionsForkArgs, SessionsListArgs,
    SessionsRenameArgs, SessionsSearchArgs, SessionsShowArgs, UndoArgs,
};
use crate::util::{
    format_cost, format_count, format_rate, format_time, format_time_seconds, render_table,
    truncate,
};

/// Runs `tern sessions ...`.
pub fn run(
    args: SessionsArgs,
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
    input: &mut dyn BufRead,
    stdin_tty: bool,
) -> i32 {
    let store = match tern_session::Store::new(&env.data_dir) {
        Ok(store) => store,
        Err(error) => {
            let _ = writeln!(err, "tern sessions: {error}");
            return 1;
        }
    };
    let command = args
        .command
        .unwrap_or(SessionsCommand::List(SessionsListArgs {
            json: args.json,
            all: args.all,
            query: None,
        }));
    match command {
        SessionsCommand::List(args) => list(&store, env, args, out, err),
        SessionsCommand::Show(args) => show(&store, args, out, err),
        SessionsCommand::Delete(args) => delete_session(&store, args, out, err, input, stdin_tty),
        SessionsCommand::Rename(args) => rename(&store, args, out, err),
        SessionsCommand::Fork(args) => fork(&store, args, out, err),
        SessionsCommand::Search(args) => search(&store, env, args, out, err),
    }
}

fn search(
    store: &tern_session::Store,
    env: &Env,
    args: SessionsSearchArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let work_dir = (!args.all).then_some(env.work_dir.as_path());
    let hits = match store.search(&args.query, work_dir, 25) {
        Ok(hits) => hits,
        Err(error) => {
            let _ = writeln!(err, "tern sessions search: {error}");
            return 1;
        }
    };

    if args.json {
        match serde_json::to_string_pretty(&hits) {
            Ok(text) => {
                let _ = writeln!(out, "{text}");
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern sessions search: encode JSON: {error}");
                1
            }
        }
    } else if hits.is_empty() {
        let _ = writeln!(out, "No matching sessions found.");
        0
    } else {
        let rows = hits
            .iter()
            .map(|hit| {
                vec![
                    truncate(&hit.session_id, 20),
                    truncate(&hit.name, 24),
                    hit.role.clone(),
                    format_count(hit.match_count),
                    truncate(&hit.snippet, 80),
                ]
            })
            .collect::<Vec<_>>();
        let table = render_table(&["ID", "NAME", "ROLE", "MATCHES", "SNIPPET"], &rows);
        if let Err(error) = out.write_all(table.as_bytes()) {
            let _ = writeln!(err, "tern sessions search: write output: {error}");
            return 1;
        }
        0
    }
}

fn list(
    store: &tern_session::Store,
    env: &Env,
    args: SessionsListArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let query = args.query.unwrap_or_default();
    let mut sessions = match store.list(&query) {
        Ok(sessions) => sessions,
        Err(error) => {
            let _ = writeln!(err, "tern sessions list: {error}");
            return 1;
        }
    };
    if !args.all {
        let work = env.work_dir.to_string_lossy().to_string();
        sessions.retain(|session| session.work_dir == work);
    }

    if args.json {
        match serde_json::to_string_pretty(&sessions) {
            Ok(text) => {
                let _ = writeln!(out, "{text}");
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern sessions list: encode JSON: {error}");
                1
            }
        }
    } else if sessions.is_empty() {
        let _ = writeln!(out, "No sessions found.");
        0
    } else {
        let rows = sessions
            .iter()
            .map(|session| {
                vec![
                    truncate(&session.id, 24),
                    truncate(&session.name, 24),
                    truncate(&session.model, 20),
                    format_count(session.message_count),
                    format_count(session.usage.total_tokens),
                    format_cost(session.cost_usd),
                    format_time(session.updated_at),
                ]
            })
            .collect::<Vec<_>>();
        let table = render_table(
            &[
                "ID", "NAME", "MODEL", "MESSAGES", "TOKENS", "COST", "UPDATED",
            ],
            &rows,
        );
        if let Err(error) = out.write_all(table.as_bytes()) {
            let _ = writeln!(err, "tern sessions list: write output: {error}");
            return 1;
        }
        0
    }
}

#[derive(Serialize)]
struct SessionDetail {
    id: String,
    name: String,
    model: String,
    work_dir: String,
    created_at: Option<chrono::DateTime<chrono::Utc>>,
    messages: usize,
    subagents: usize,
    compactions: usize,
    usage: tern_provider::Usage,
    cost_usd: f64,
    cache_hit_rate: f64,
}

fn show(
    store: &tern_session::Store,
    args: SessionsShowArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let session = match store.open(&args.id) {
        Ok(session) => session,
        Err(error) => {
            let _ = writeln!(err, "tern sessions show: {error}");
            return 1;
        }
    };
    let (usage, cost) = session.usage();
    let detail = SessionDetail {
        id: session.id().to_string(),
        name: session.name(),
        model: session.meta().model.clone(),
        work_dir: session.meta().work_dir.clone(),
        created_at: session.meta().created_at,
        messages: session.replay_messages().len(),
        subagents: session.subagents().len(),
        compactions: session.compactions().len(),
        cache_hit_rate: cache_hit(&usage),
        usage,
        cost_usd: cost,
    };
    if args.json {
        match serde_json::to_string_pretty(&detail) {
            Ok(text) => {
                let _ = writeln!(out, "{text}");
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern sessions show: encode JSON: {error}");
                1
            }
        }
    } else {
        let _ = writeln!(out, "id:         {}", detail.id);
        let _ = writeln!(out, "name:       {}", detail.name);
        let _ = writeln!(out, "model:      {}", detail.model);
        let _ = writeln!(out, "work_dir:   {}", detail.work_dir);
        let _ = writeln!(
            out,
            "created:    {}",
            format_time_seconds(detail.created_at)
        );
        let _ = writeln!(out, "messages:   {}", format_count(detail.messages));
        let _ = writeln!(out, "subagents:  {}", format_count(detail.subagents));
        let _ = writeln!(out, "compactions:{}", format_count(detail.compactions));
        let _ = writeln!(
            out,
            "usage:      {} prompt / {} completion / {} total",
            format_count(detail.usage.prompt_tokens),
            format_count(detail.usage.completion_tokens),
            format_count(detail.usage.total_tokens)
        );
        let _ = writeln!(out, "cache hit:  {}", format_rate(detail.cache_hit_rate));
        let _ = writeln!(out, "cost:       {}", format_cost(detail.cost_usd));
        0
    }
}

fn delete_session(
    store: &tern_session::Store,
    args: SessionsDeleteArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
    input: &mut dyn BufRead,
    stdin_tty: bool,
) -> i32 {
    if !args.yes {
        if !stdin_tty {
            let _ = writeln!(
                err,
                "tern sessions delete: refusing to delete without confirmation; re-run with --yes"
            );
            return 1;
        }
        let _ = write!(out, "Delete session {:?}? [y/N]: ", args.id);
        let _ = out.flush();
        let mut line = String::new();
        if let Err(error) = input.read_line(&mut line) {
            let _ = writeln!(err, "tern sessions delete: read confirmation: {error}");
            return 1;
        }
        let answer = line.trim().to_ascii_lowercase();
        if answer != "y" && answer != "yes" {
            let _ = writeln!(out, "Cancelled.");
            return 0;
        }
    }
    match store.delete(&args.id) {
        Ok(()) => {
            let _ = writeln!(out, "Deleted session {:?}", args.id);
            0
        }
        Err(error) => {
            let _ = writeln!(err, "tern sessions delete: {error}");
            1
        }
    }
}

fn rename(
    store: &tern_session::Store,
    args: SessionsRenameArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    match store.rename(&args.id, &args.name) {
        Ok(()) => {
            let _ = writeln!(out, "Renamed session {:?} to {:?}", args.id, args.name);
            0
        }
        Err(error) => {
            let _ = writeln!(err, "tern sessions rename: {error}");
            1
        }
    }
}

fn fork(
    store: &tern_session::Store,
    args: SessionsForkArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    match store.fork(&args.id, &args.name) {
        Ok(session) => {
            let _ = writeln!(out, "Forked session {} into {}", args.id, session.id());
            0
        }
        Err(error) => {
            let _ = writeln!(err, "tern sessions fork: {error}");
            1
        }
    }
}

fn cache_hit(usage: &tern_provider::Usage) -> f64 {
    let denominator = usage.prompt_cache_hit_tokens + usage.prompt_cache_miss_tokens;
    if denominator > 0 {
        usage.prompt_cache_hit_tokens as f64 / denominator as f64
    } else if usage.prompt_tokens > 0 {
        usage.prompt_cache_hit_tokens as f64 / usage.prompt_tokens as f64
    } else {
        0.0
    }
}

/// `tern undo [n]` — roll back the last `n` checkpoint turns.
pub fn undo(args: UndoArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let count = args.count.unwrap_or(1);
    if count == 0 {
        let _ = writeln!(
            err,
            "tern undo: invalid turn count 0 (want a positive integer)"
        );
        return 2;
    }
    let store = match tern_session::Store::new(&env.data_dir) {
        Ok(store) => store,
        Err(error) => {
            let _ = writeln!(err, "tern undo: {error}");
            return 1;
        }
    };
    let session = match store.latest_for_work_dir(&env.work_dir.to_string_lossy()) {
        Ok(session) => session,
        Err(error) if error.is_not_found() => {
            let _ = writeln!(
                err,
                "tern undo: no session found for {}",
                env.work_dir.display()
            );
            return 1;
        }
        Err(error) => {
            let _ = writeln!(err, "tern undo: {error}");
            return 1;
        }
    };
    let checkpoints =
        match tern_checkpoint::Store::new(env.data_dir.join("checkpoints"), session.id()) {
            Ok(store) => store,
            Err(error) => {
                let _ = writeln!(err, "tern undo: {error}");
                return 1;
            }
        };

    let mut undone = Vec::new();
    let mut restored: Vec<PathBuf> = Vec::new();
    let mut deleted: Vec<PathBuf> = Vec::new();
    for _ in 0..count {
        match checkpoints.undo() {
            Ok(result) => {
                undone.extend(result.turn_ids);
                for path in result.restored {
                    if !restored.contains(&path) {
                        restored.push(path);
                    }
                }
                for path in result.deleted {
                    if !deleted.contains(&path) {
                        deleted.push(path);
                    }
                }
            }
            Err(tern_checkpoint::CheckpointError::NoTurns) => break,
            Err(error) => {
                let _ = writeln!(err, "tern undo: {error}");
                return 1;
            }
        }
    }

    if undone.is_empty() {
        let _ = writeln!(
            out,
            "Nothing to undo: no checkpoints recorded for session {}.",
            session.id()
        );
        return 0;
    }
    let _ = writeln!(
        out,
        "Undid {} checkpoint turn(s) in session {}",
        undone.len(),
        session.id()
    );
    if restored.is_empty() && deleted.is_empty() {
        let _ = writeln!(out, "  No files changed on disk.");
    }
    if !restored.is_empty() {
        let _ = writeln!(out, "  Restored:");
        for path in &restored {
            let _ = writeln!(out, "    - {}", path.display());
        }
    }
    if !deleted.is_empty() {
        let _ = writeln!(out, "  Deleted:");
        for path in &deleted {
            let _ = writeln!(out, "    - {}", path.display());
        }
    }
    if (undone.len() as u64) < count {
        let _ = writeln!(
            out,
            "No more checkpoint turns to undo ({} requested, {} undone).",
            count,
            undone.len()
        );
    }
    0
}

/// `tern log` — list checkpoint turns for the latest workspace session.
pub fn log(env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let store = match tern_session::Store::new(&env.data_dir) {
        Ok(store) => store,
        Err(error) => {
            let _ = writeln!(err, "tern log: {error}");
            return 1;
        }
    };
    let session = match store.latest_for_work_dir(&env.work_dir.to_string_lossy()) {
        Ok(session) => session,
        Err(error) if error.is_not_found() => {
            let _ = writeln!(out, "No sessions found for {}.", env.work_dir.display());
            return 0;
        }
        Err(error) => {
            let _ = writeln!(err, "tern log: {error}");
            return 1;
        }
    };
    let checkpoints =
        match tern_checkpoint::Store::new(env.data_dir.join("checkpoints"), session.id()) {
            Ok(store) => store,
            Err(error) => {
                let _ = writeln!(err, "tern log: {error}");
                return 1;
            }
        };
    let name = session.name();
    if name.trim().is_empty() {
        let _ = writeln!(out, "Checkpoints for session {}", session.id());
    } else {
        let _ = writeln!(out, "Checkpoints for session {} ({})", session.id(), name);
    }
    let _ = writeln!(out, "Workspace: {}", env.work_dir.display());
    let turns = checkpoints.list();
    if turns.is_empty() {
        let _ = writeln!(out, "No checkpoint turns recorded yet.");
        return 0;
    }
    let _ = writeln!(out);
    let rows = turns
        .iter()
        .map(|turn| {
            vec![
                turn.turn_id.to_string(),
                format_time_seconds(Some(turn.timestamp)),
                turn.file_count.to_string(),
                if turn.summary.trim().is_empty() {
                    "-".to_string()
                } else {
                    turn.summary.clone()
                },
            ]
        })
        .collect::<Vec<_>>();
    let table = render_table(&["TURN", "WHEN", "FILES", "SUMMARY"], &rows);
    let _ = out.write_all(table.as_bytes());
    for turn in &turns {
        if turn.paths.is_empty() {
            continue;
        }
        let _ = writeln!(out, "\n  turn {} files:", turn.turn_id);
        for path in &turn.paths {
            let _ = writeln!(out, "    - {}", path.display());
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn env_with_work(root: &TempDir) -> (Env, PathBuf) {
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let env = Env::for_test(work.clone(), root.path());
        (env, work)
    }

    fn create_session(env: &Env, work: &std::path::Path, name: &str) -> String {
        let store = tern_session::Store::new(&env.data_dir).unwrap();
        let session = store
            .create(tern_session::SessionMeta {
                name: name.into(),
                model: "mock-model".into(),
                work_dir: work.to_string_lossy().to_string(),
                ..tern_session::SessionMeta::default()
            })
            .unwrap();
        session.id().to_string()
    }

    #[test]
    fn lists_and_shows_sessions_for_the_workspace() {
        let root = TempDir::new().unwrap();
        let (env, work) = env_with_work(&root);
        let id = create_session(&env, &work, "Demo Session");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input = std::io::Cursor::new(Vec::new());
        assert_eq!(
            run(
                SessionsArgs {
                    command: None,
                    json: false,
                    all: false
                },
                &env,
                &mut out,
                &mut err,
                &mut input,
                false
            ),
            0
        );
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("Demo Session"), "{text}");

        out.clear();
        assert_eq!(
            run(
                SessionsArgs {
                    command: Some(SessionsCommand::Show(SessionsShowArgs { id, json: true })),
                    json: false,
                    all: false
                },
                &env,
                &mut out,
                &mut err,
                &mut input,
                false
            ),
            0
        );
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["name"], "Demo Session");
    }

    #[test]
    fn delete_requires_confirmation_without_a_terminal() {
        let root = TempDir::new().unwrap();
        let (env, work) = env_with_work(&root);
        let id = create_session(&env, &work, "Delete Me");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input = std::io::Cursor::new(Vec::new());
        assert_eq!(
            run(
                SessionsArgs {
                    command: Some(SessionsCommand::Delete(SessionsDeleteArgs {
                        id: id.clone(),
                        yes: false
                    })),
                    json: false,
                    all: false
                },
                &env,
                &mut out,
                &mut err,
                &mut input,
                false
            ),
            1
        );
        assert!(String::from_utf8(err).unwrap().contains("--yes"));
        let store = tern_session::Store::new(&env.data_dir).unwrap();
        assert!(store.open(&id).is_ok());
    }

    #[test]
    fn log_and_undo_use_only_the_current_workspace() {
        let root = TempDir::new().unwrap();
        let (env, work) = env_with_work(&root);
        let id = create_session(&env, &work, "Undo Session");
        // Another workspace's session must never be used by undo.
        create_session(&env, root.path(), "Other");

        let checkpoints =
            tern_checkpoint::Store::new(env.data_dir.join("checkpoints"), &id).unwrap();
        let a = work.join("a.txt");
        let b = work.join("b.txt");
        std::fs::write(&a, "v1").unwrap();
        let turn = checkpoints.begin_turn(1, "first turn");
        turn.record_before(&a).unwrap();
        std::fs::write(&a, "v2").unwrap();
        checkpoints.commit_turn(&turn).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(log(&env, &mut out, &mut err), 0);
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("first turn"), "{text}");
        assert!(text.contains(&a.display().to_string()), "{text}");

        out.clear();
        assert_eq!(
            undo(UndoArgs { count: Some(1) }, &env, &mut out, &mut err),
            0
        );
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("Undid 1 checkpoint turn"), "{text}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "v1");
        assert!(!b.exists());

        out.clear();
        assert_eq!(
            undo(UndoArgs { count: Some(1) }, &env, &mut out, &mut err),
            0
        );
        assert!(
            String::from_utf8_lossy(&out)
                .into_owned()
                .contains("Nothing to undo")
        );
    }

    #[test]
    fn undo_without_a_workspace_session_fails() {
        let root = TempDir::new().unwrap();
        let (env, _work) = env_with_work(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            undo(UndoArgs { count: Some(1) }, &env, &mut out, &mut err),
            1
        );
        assert!(String::from_utf8(err).unwrap().contains("no session found"));
    }
    #[test]
    fn searches_session_transcripts_scoped_to_the_workspace() {
        let root = TempDir::new().unwrap();
        let (env, work) = env_with_work(&root);
        let id = create_session(&env, &work, "Search Session");
        let store = tern_session::Store::new(&env.data_dir).unwrap();
        let session = store.open(&id).unwrap();
        session
            .append_message(tern_provider::Message::user(
                "Please find the hidden needle in this transcript.",
            ))
            .unwrap();
        create_session(&env, root.path(), "Other Workspace");

        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run(
                SessionsArgs {
                    command: Some(SessionsCommand::Search(SessionsSearchArgs {
                        query: "needle".into(),
                        json: true,
                        all: false,
                    })),
                    json: false,
                    all: false,
                },
                &env,
                &mut out,
                &mut err,
                &mut std::io::Cursor::new(Vec::new()),
                false,
            ),
            0
        );
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value.as_array().unwrap().len(), 1);
        assert_eq!(value[0]["session_id"], id);
        assert_eq!(value[0]["role"], "user");
        assert_eq!(value[0]["match_count"], 1);
        assert!(value[0]["snippet"].as_str().unwrap().contains("needle"));
    }
}
