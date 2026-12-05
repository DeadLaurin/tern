//! Non-interactive print modes, the NDJSON RPC mode, and the interactive TUI
//! launch.
//!
//! Print mode streams the assistant's visible text (or emits JSON events) while
//! the agent runs. The event sink is installed *before* the runtime is built so
//! no streamed text is lost.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use serde_json::{Value, json};
use tern_agent::{Agent, Event, EventHandler, TurnResult};
use tern_config::Config;
use tern_provider::{Provider, Usage};
use tern_subagent::Event as SubagentEvent;
use tern_tui::TuiOptions;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

use crate::Env;
use crate::cli::{Cli, OutputFormat};
use crate::provider_factory::{build_provider, is_loopback_base_url, provider_needs_no_key};
use crate::runtime::{Runtime, RuntimeOptions, resolve_config_api_key};
use crate::update::build_update_checker;

/// Shared, write-through text sink used by print mode.
pub struct PrintSink {
    out: Mutex<Box<dyn Write + Send>>,
    wrote: AtomicBool,
}

impl PrintSink {
    /// Builds a sink that writes to `out`.
    pub fn new(out: impl Write + Send + 'static) -> Arc<Self> {
        Arc::new(Self {
            out: Mutex::new(Box::new(out)),
            wrote: AtomicBool::new(false),
        })
    }

    /// Wraps the sink in an agent event handler.
    pub fn handler(self: &Arc<Self>) -> EventHandler {
        let sink = self.clone();
        Arc::new(move |event: &Event| {
            if event.event_type == tern_agent::EventType::TextDelta && !event.text.is_empty() {
                sink.write_text(&event.text);
            }
        })
    }

    fn write_text(&self, text: &str) {
        if let Ok(mut out) = self.out.lock() {
            let _ = out.write_all(text.as_bytes());
            let _ = out.flush();
            self.wrote.store(true, Ordering::Release);
        }
    }

    /// Emits the accumulated answer when the stream produced no deltas, then a
    /// trailing newline.
    pub fn finish(&self, text: &str) -> std::io::Result<()> {
        let mut out = self
            .out
            .lock()
            .map_err(|_| std::io::Error::other("print sink poisoned"))?;
        if !self.wrote.load(Ordering::Acquire) && !text.is_empty() {
            out.write_all(text.as_bytes())?;
        }
        out.write_all(b"\n")?;
        out.flush()
    }

    /// Whether any text was streamed.
    pub fn wrote(&self) -> bool {
        self.wrote.load(Ordering::Acquire)
    }
}

/// NDJSON sink for JSON events and JSON-RPC responses.
#[derive(Clone)]
pub struct JsonSink {
    out: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl JsonSink {
    /// Builds a sink that writes to `out`.
    pub fn new(out: impl Write + Send + 'static) -> Self {
        Self {
            out: Arc::new(Mutex::new(Box::new(out))),
        }
    }

    /// Writes one serializable value followed by a newline.
    pub fn write_value(&self, value: &impl serde::Serialize) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(value).map_err(std::io::Error::other)?;
        line.push(b'\n');
        let mut out = self
            .out
            .lock()
            .map_err(|_| std::io::Error::other("json sink poisoned"))?;
        out.write_all(&line)?;
        out.flush()
    }

    /// Agent event handler.
    pub fn event_handler(&self) -> EventHandler {
        let sink = self.clone();
        Arc::new(move |event: &Event| {
            let _ = sink.write_value(event);
        })
    }

    /// Sub-agent event handler with the CLI wire shape (ids always present).
    pub fn subagent_handler(&self) -> tern_subagent::EventSink {
        let sink = self.clone();
        Arc::new(move |event: SubagentEvent| {
            let _ = sink.write_value(&SubagentWire::from(&event));
        })
    }
}

/// Stable sub-agent envelope: ids are always serialized, even when empty.
#[derive(serde::Serialize)]
struct SubagentWire<'a> {
    #[serde(rename = "type")]
    event_type: &'a str,
    agent_id: &'a str,
    parent_tool_call_id: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    agent_type: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    description: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    status: &'a str,
    #[serde(skip_serializing_if = "is_zero")]
    step: usize,
    #[serde(skip_serializing_if = "str::is_empty")]
    current_tool: &'a str,
    usage: &'a Usage,
    #[serde(skip_serializing_if = "is_zero_f64")]
    cost_usd: f64,
    elapsed_ms: u128,
    #[serde(skip_serializing_if = "str::is_empty")]
    summary: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    detail: &'a str,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

impl<'a> From<&'a SubagentEvent> for SubagentWire<'a> {
    fn from(event: &'a SubagentEvent) -> Self {
        Self {
            event_type: &event.event_type,
            agent_id: &event.agent_id,
            parent_tool_call_id: &event.parent_tool_call_id,
            agent_type: &event.agent_type,
            description: &event.description,
            status: &event.status,
            step: event.step,
            current_tool: &event.current_tool,
            usage: &event.usage,
            cost_usd: event.cost_usd,
            elapsed_ms: event.elapsed.as_millis(),
            summary: &event.summary,
            detail: &event.detail,
        }
    }
}

/// The final `json` output-format object.
#[derive(serde::Serialize)]
struct JsonResult<'a> {
    text: &'a str,
    reasoning: &'a str,
    turn: usize,
    steps: usize,
    tool_calls: usize,
    usage: &'a Usage,
    cost_usd: f64,
    total_usage: &'a Usage,
    total_cost_usd: f64,
    cache_hit_rate: f64,
    context_tokens: usize,
    compacted: bool,
    stop_reason: &'static str,
    duration_ms: i64,
    tokens_per_sec: f64,
}

impl<'a> From<&'a TurnResult> for JsonResult<'a> {
    fn from(result: &'a TurnResult) -> Self {
        Self {
            text: &result.text,
            reasoning: &result.reasoning,
            turn: result.turn,
            steps: result.steps,
            tool_calls: result.tool_calls,
            usage: &result.usage,
            cost_usd: result.cost_usd,
            total_usage: &result.total_usage,
            total_cost_usd: result.total_cost_usd,
            cache_hit_rate: result.cache_hit_rate,
            context_tokens: result.context_tokens,
            compacted: result.compacted,
            stop_reason: result.stop_reason.as_str(),
            duration_ms: result.duration_ms,
            tokens_per_sec: result.tokens_per_sec,
        }
    }
}

/// Runs the default mode selected by the flags: print, JSON, RPC or the TUI.
pub async fn run_default(cli: Cli, env: Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let stdin_tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
    let prompt_mode = !cli.rpc && (cli.print || cli.prompt.is_some() || !stdin_tty);
    let interactive = !prompt_mode && !cli.rpc;

    let mut prompt = cli.prompt.clone().unwrap_or_default();
    if prompt_mode && !stdin_tty {
        let mut piped = String::new();
        if let Err(error) = std::io::stdin().read_to_string(&mut piped) {
            let _ = writeln!(err, "tern: read stdin: {error}");
            return 1;
        }
        prompt = combine_prompt(&prompt, &piped);
    }
    if prompt_mode && prompt.trim().is_empty() {
        let _ = writeln!(
            err,
            "tern: no prompt provided (pass -p <text>, --prompt <text>, or pipe stdin)"
        );
        return 2;
    }

    let mut config = match env.load_config(cli.flags.flag_overrides()) {
        Ok(config) => config,
        Err(error) => {
            let _ = writeln!(err, "tern: {error:#}");
            return 1;
        }
    };
    if cli.flags.super_yolo {
        config.sandbox = false;
        config.permission_mode = "yolo".to_string();
    }

    let mut needs_setup = false;
    if config.api_key.trim().is_empty() {
        if provider_needs_no_key(&config) {
            if is_loopback_base_url(&config.base_url) {
                config.api_key = "local".to_string();
            }
        } else if interactive {
            needs_setup = true;
        } else {
            let stdin = std::io::stdin();
            let mut stdin = stdin.lock();
            if let Err(error) = resolve_config_api_key(
                &mut config,
                &env.config_dir,
                stdin_tty,
                &mut stdin,
                out,
                err,
            ) {
                let _ = writeln!(err, "tern: {error}");
                return 1;
            }
        }
    }

    let provider = build_provider(&config);

    if cli.rpc {
        return run_rpc(config, env, provider, err).await;
    }

    if !prompt_mode {
        if !stdin_tty {
            let _ = writeln!(
                err,
                "tern: interactive mode requires a terminal; pass -p <text> for non-interactive use"
            );
            return 2;
        }
        return run_interactive(config, env, &cli, needs_setup, err).await;
    }

    let format = if cli.json {
        OutputFormat::StreamJson
    } else {
        cli.output_format
    };

    match format {
        OutputFormat::Text => {
            let sink = PrintSink::new(std::io::stdout());
            let rt = match build_print_runtime(
                config,
                env,
                provider,
                sink.handler(),
                cli.flags.super_yolo,
            )
            .await
            {
                Ok(rt) => rt,
                Err(error) => {
                    let _ = writeln!(err, "tern: {error}");
                    return 1;
                }
            };
            report_warnings(&rt, err);
            let code = run_print(&rt, &prompt, &sink, err).await;
            rt.close().await;
            code
        }
        OutputFormat::StreamJson => {
            let sink = JsonSink::new(std::io::stdout());
            let rt = match build_json_runtime(
                config,
                env,
                provider,
                sink.event_handler(),
                sink.subagent_handler(),
                cli.flags.super_yolo,
            )
            .await
            {
                Ok(rt) => rt,
                Err(error) => {
                    let _ = writeln!(err, "tern: {error}");
                    return 1;
                }
            };
            report_warnings(&rt, err);
            let code = run_json_stream(&rt, &prompt, err).await;
            rt.close().await;
            code
        }
        OutputFormat::Json => {
            let rt = match build_print_runtime(
                config,
                env,
                provider,
                Arc::new(|_: &Event| {}),
                cli.flags.super_yolo,
            )
            .await
            {
                Ok(rt) => rt,
                Err(error) => {
                    let _ = writeln!(err, "tern: {error}");
                    return 1;
                }
            };
            report_warnings(&rt, err);
            let code = run_json_result(&rt, &prompt, out, err).await;
            rt.close().await;
            code
        }
    }
}

fn report_warnings(rt: &Runtime, err: &mut dyn Write) {
    for warning in &rt.warnings {
        let _ = writeln!(err, "tern: warning: {warning}");
    }
}

async fn build_print_runtime(
    config: Config,
    env: Env,
    provider: Arc<dyn Provider>,
    handler: EventHandler,
    super_yolo: bool,
) -> anyhow::Result<Runtime> {
    Runtime::build(RuntimeOptions {
        config: config.clone(),
        work_dir: env.work_dir.clone(),
        provider: provider.clone(),
        config_dir: Some(env.config_dir.clone()),
        data_dir: Some(env.data_dir.clone()),
        on_event: Some(handler),
        super_yolo,
        ..RuntimeOptions::new(config, env.work_dir, provider)
    })
    .await
    .context("build runtime")
}

async fn build_json_runtime(
    config: Config,
    env: Env,
    provider: Arc<dyn Provider>,
    events: EventHandler,
    subagents: tern_subagent::EventSink,
    super_yolo: bool,
) -> anyhow::Result<Runtime> {
    Runtime::build(RuntimeOptions {
        config: config.clone(),
        work_dir: env.work_dir.clone(),
        provider: provider.clone(),
        config_dir: Some(env.config_dir.clone()),
        data_dir: Some(env.data_dir.clone()),
        on_event: Some(events),
        on_subagent_event: Some(subagents),
        super_yolo,
        ..RuntimeOptions::new(config, env.work_dir, provider)
    })
    .await
    .context("build runtime")
}

/// Runs one turn in text print mode.
pub async fn run_print(rt: &Runtime, prompt: &str, sink: &PrintSink, err: &mut dyn Write) -> i32 {
    match rt
        .agent
        .run_turn(prompt, Vec::new(), rt.cancel.clone())
        .await
    {
        Ok(result) => {
            if let Err(error) = sink.finish(&result.text) {
                let _ = writeln!(err, "tern: write output: {error}");
                return 1;
            }
            0
        }
        Err(error) => {
            if !error.is_cancelled() {
                let _ = writeln!(err, "tern: {error}");
            }
            1
        }
    }
}

/// Runs one turn emitting NDJSON agent events.
pub async fn run_json_stream(rt: &Runtime, prompt: &str, err: &mut dyn Write) -> i32 {
    match rt
        .agent
        .run_turn(prompt, Vec::new(), rt.cancel.clone())
        .await
    {
        Ok(_) => 0,
        Err(error) => {
            if !error.is_cancelled() {
                let _ = writeln!(err, "tern: {error}");
            }
            1
        }
    }
}

/// Runs one turn and prints a single JSON result object.
pub async fn run_json_result(
    rt: &Runtime,
    prompt: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    match rt
        .agent
        .run_turn(prompt, Vec::new(), rt.cancel.clone())
        .await
    {
        Ok(result) => {
            let value = JsonResult::from(&result);
            match serde_json::to_string_pretty(&value) {
                Ok(text) => {
                    if let Err(error) = writeln!(out, "{text}") {
                        let _ = writeln!(err, "tern: write output: {error}");
                        return 1;
                    }
                    0
                }
                Err(error) => {
                    let _ = writeln!(err, "tern: encode result: {error}");
                    1
                }
            }
        }
        Err(error) => {
            if !error.is_cancelled() {
                let _ = writeln!(err, "tern: {error}");
            }
            1
        }
    }
}

/// Launches the interactive TUI.
async fn run_interactive(
    config: Config,
    env: Env,
    cli: &Cli,
    needs_setup: bool,
    err: &mut dyn Write,
) -> i32 {
    let mut config = config;
    if cli.flags.super_yolo {
        config.sandbox = false;
        config.permission_mode = "yolo".to_string();
    }
    let trusted =
        tern_config::is_workspace_trusted_in(&env.config_dir, &env.work_dir).unwrap_or(false);
    if !trusted && tern_config::has_project_extensions(&env.work_dir) {
        let _ = writeln!(
            err,
            "tern: warning: workspace {} is not trusted: skipping project .tern plugins, hooks, and MCP servers (run \"tern trust\" to enable them)",
            env.work_dir.display()
        );
    }
    let theme = tern_theme::load(&env.config_dir, &env.work_dir).unwrap_or_default();
    let store = match tern_session::Store::new(&env.data_dir) {
        Ok(store) => store,
        Err(error) => {
            let _ = writeln!(err, "tern: open session store: {error}");
            return 1;
        }
    };
    let session_id = match crate::runtime::open_session(
        &store,
        &env.work_dir,
        &config.model,
        cli.flags.resume.as_deref(),
        cli.flags.continue_session,
    ) {
        Ok(session) => session.id().to_string(),
        Err(error) => {
            let _ = writeln!(err, "tern: open session: {error}");
            return 1;
        }
    };

    let commands =
        tern_context::load_commands(&env.work_dir, Some(&env.config_dir)).unwrap_or_default();
    let skills = tern_context::list_skills(&env.work_dir, Some(&env.config_dir))
        .unwrap_or_default()
        .iter()
        .map(tern_tui::SkillRow::from)
        .collect::<Vec<_>>();
    let capabilities = tern_provider::default_model_capabilities(&config.model);
    let config_dir = env.config_dir.clone();
    let on_setup: tern_tui::SetupCallback = Arc::new(move |result| {
        if !result.api_key.trim().is_empty()
            && result.api_key != "local"
            && !is_loopback_base_url(&result.base_url)
        {
            tern_config::save_api_key_for_provider(&config_dir, &result.provider, &result.api_key)
                .map_err(|error| error.to_string())?;
        }
        tern_config::save_global_provider_selection(
            &config_dir,
            &result.provider,
            &result.base_url,
            &result.model,
        )
        .map_err(|error| error.to_string())
    });

    let update_checker = build_update_checker(env.version.clone(), env.config_dir.clone());
    let options = TuiOptions {
        config: config.clone(),
        work_dir: env.work_dir.clone(),
        config_dir: Some(env.config_dir.clone()),
        session_id,
        version: env.version.clone(),
        theme: Some(theme),
        no_color: no_color(),
        needs_setup,
        models: vec![tern_tui::ModelChoice {
            context: capabilities.context_window,
            ..tern_tui::ModelChoice::new(config.model.clone())
        }],
        commands,
        skills,
        context_window: capabilities.context_window,
        load_history: true,
        on_setup: Some(on_setup),
        update_checker: Some(update_checker),
        ..TuiOptions::default()
    };

    match tern_tui::run(options).await {
        Ok(()) => 0,
        Err(error) => {
            if is_cancellation(&error) {
                0
            } else {
                let _ = writeln!(err, "tern: {error}");
                1
            }
        }
    }
}

fn is_cancellation(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .map(|error| error.kind() == std::io::ErrorKind::Interrupted)
            .unwrap_or(false)
    })
}

/// Whether colour output is disabled by the environment.
pub fn no_color() -> bool {
    std::env::var_os("NO_COLOR").is_some()
        || std::env::var("TERM")
            .map(|term| term.trim().eq_ignore_ascii_case("dumb"))
            .unwrap_or(false)
}

fn combine_prompt(prompt: &str, piped: &str) -> String {
    let prompt = prompt.trim();
    let piped = piped.trim();
    match (prompt.is_empty(), piped.is_empty()) {
        (true, _) => piped.to_string(),
        (_, true) => prompt.to_string(),
        _ => format!("{prompt}\n\n{piped}"),
    }
}

// ---------------------------------------------------------------------------
// RPC mode
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
struct RpcRequest {
    #[serde(default)]
    id: Value,
    #[serde(default)]
    method: String,
    #[serde(default)]
    params: Value,
}

struct RpcState {
    agent: Agent,
    subagents: Arc<tern_subagent::Manager>,
    session_id: String,
    model: String,
    permission: String,
    sink: JsonSink,
    cancel: Mutex<Option<CancellationToken>>,
    running: Mutex<usize>,
}

impl RpcState {
    fn respond(&self, id: &Value, result: Option<Value>, error: Option<String>) {
        let mut value = json!({"type": "response"});
        if !id.is_null() {
            value["id"] = id.clone();
        }
        if let Some(result) = result {
            value["result"] = result;
        }
        if let Some(error) = error {
            value["error"] = Value::String(error);
        }
        let _ = self.sink.write_value(&value);
    }

    fn respond_error(&self, id: &Value, error: impl std::fmt::Display) {
        self.respond(id, None, Some(error.to_string()));
    }

    fn is_busy(&self) -> bool {
        self.running
            .lock()
            .map(|running| *running > 0)
            .unwrap_or(false)
    }

    fn status(&self) -> Value {
        let (usage, cost) = self.agent.total_usage();
        json!({
            "session_id": self.session_id,
            "model": self.model,
            "permission": self.permission,
            "running": self.running.lock().map(|running| *running).unwrap_or(0),
            "usage": usage,
            "cost_usd": cost,
            "agents": self.subagents.list().len(),
        })
    }
}

async fn run_rpc(
    config: Config,
    env: Env,
    provider: Arc<dyn Provider>,
    err: &mut dyn Write,
) -> i32 {
    let sink = JsonSink::new(std::io::stdout());
    let rt = match build_json_runtime(
        config.clone(),
        env,
        provider,
        sink.event_handler(),
        sink.subagent_handler(),
        false,
    )
    .await
    {
        Ok(rt) => rt,
        Err(error) => {
            let _ = writeln!(err, "tern: {error}");
            return 1;
        }
    };
    report_warnings(&rt, err);

    let state = Arc::new(RpcState {
        agent: rt.agent.clone(),
        subagents: rt.subagents.clone(),
        session_id: rt.session.id().to_string(),
        model: config.model.clone(),
        permission: rt.permissions.mode().as_str().to_string(),
        sink: sink.clone(),
        cancel: Mutex::new(None),
        running: Mutex::new(0),
    });

    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(error) => {
                let _ = writeln!(err, "tern: rpc read: {error}");
                return 1;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let request: RpcRequest = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                state.respond(
                    &Value::Null,
                    None,
                    Some(format!("invalid request: {error}")),
                );
                continue;
            }
        };
        let method = request.method.trim().to_ascii_lowercase();
        match method.as_str() {
            "prompt" => {
                if state.is_busy() {
                    state.respond_error(
                        &request.id,
                        "a prompt is already running; cancel it before starting another",
                    );
                    continue;
                }
                let text = prompt_text(&request.params);
                if text.trim().is_empty() {
                    state.respond_error(&request.id, "prompt requires params.text");
                    continue;
                }
                let state_for_turn = state.clone();
                let id = request.id.clone();
                let token = rt.cancel.child_token();
                if let Ok(mut cancel) = state.cancel.lock() {
                    *cancel = Some(token.clone());
                }
                if let Ok(mut running) = state.running.lock() {
                    *running += 1;
                }
                tokio::spawn(async move {
                    let result = state_for_turn.agent.run_turn(text, Vec::new(), token).await;
                    if let Ok(mut running) = state_for_turn.running.lock() {
                        *running = running.saturating_sub(1);
                        if *running == 0
                            && let Ok(mut cancel) = state_for_turn.cancel.lock()
                        {
                            *cancel = None;
                        }
                    }
                    match result {
                        Ok(result) => match serde_json::to_value(&result) {
                            Ok(value) => state_for_turn.respond(&id, Some(value), None),
                            Err(error) => {
                                state_for_turn.respond_error(&id, format!("encode result: {error}"))
                            }
                        },
                        Err(error) => state_for_turn.respond_error(&id, error),
                    }
                });
            }
            "cancel" => {
                let cancelled = state
                    .cancel
                    .lock()
                    .ok()
                    .and_then(|cancel| cancel.clone())
                    .map(|token| {
                        token.cancel();
                        true
                    })
                    .unwrap_or(false);
                state.respond(&request.id, Some(json!({"cancelled": cancelled})), None);
            }
            "cancel_agent" => {
                let id = request
                    .params
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let cancelled = !id.is_empty() && state.subagents.cancel_one(id);
                state.respond(&request.id, Some(json!({"cancelled": cancelled})), None);
            }
            "compact" => {
                if state.is_busy() || state.agent.in_turn() {
                    state.respond_error(
                        &request.id,
                        "cannot compact while a prompt is running; cancel it first",
                    );
                    continue;
                }
                let instructions = request
                    .params
                    .get("instructions")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                match state.agent.compact(instructions).await {
                    Ok(result) => match serde_json::to_value(&result) {
                        Ok(value) => state.respond(&request.id, Some(value), None),
                        Err(error) => {
                            state.respond_error(&request.id, format!("encode result: {error}"))
                        }
                    },
                    Err(error) => state.respond_error(&request.id, error),
                }
            }
            "status" => state.respond(&request.id, Some(state.status()), None),
            "quit" => {
                state.respond(&request.id, Some(json!({"quit": true})), None);
                break;
            }
            "" => state.respond_error(&request.id, "missing method"),
            other => state.respond_error(&request.id, format!("unknown method {other:?}")),
        }
    }

    if let Some(token) = state.cancel.lock().ok().and_then(|cancel| cancel.clone()) {
        token.cancel();
    }
    let _ = tokio::io::stdout().flush().await;
    rt.close().await;
    0
}

fn prompt_text(params: &Value) -> String {
    if let Some(text) = params.as_str() {
        return text.to_string();
    }
    if let Some(text) = params.get("text").and_then(Value::as_str) {
        return text.to_string();
    }
    params
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tern_provider::{MockProvider, StreamEvent};

    fn events(text: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::TextDelta(text.to_string()),
            StreamEvent::Done {
                finish_reason: Some("stop".to_string()),
            },
        ]
    }

    fn test_config() -> Config {
        Config {
            model: "deepseek-flash".into(),
            api_key: "test".into(),
            ..Config::default()
        }
    }

    async fn runtime_with_mock(
        root: &TempDir,
        mock: Arc<MockProvider>,
        handler: EventHandler,
    ) -> Runtime {
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        Runtime::build(RuntimeOptions {
            config: test_config(),
            work_dir: work.clone(),
            provider: mock.clone(),
            config_dir: Some(root.path().join("config")),
            data_dir: Some(root.path().join("data")),
            on_event: Some(handler),
            ..RuntimeOptions::new(test_config(), work, mock)
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn print_mode_streams_and_finishes() {
        let root = TempDir::new().unwrap();
        let mock = Arc::new(MockProvider::new());
        mock.queue_script(events("hello from mock"));
        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        struct Shared(Arc<Mutex<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let sink = PrintSink::new(Shared(buffer.clone()));
        let rt = runtime_with_mock(&root, mock, sink.handler()).await;
        let mut err = Vec::new();
        let code = run_print(&rt, "say hi", &sink, &mut err).await;
        rt.close().await;
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        let out = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
        assert_eq!(out, "hello from mock\n");
    }

    #[tokio::test]
    async fn print_mode_prints_accumulated_text_when_no_deltas_arrive() {
        let root = TempDir::new().unwrap();
        let mock = Arc::new(MockProvider::new());
        mock.queue_script(events("fallback"));
        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        struct Shared(Arc<Mutex<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let sink = PrintSink::new(Shared(buffer.clone()));
        let rt = runtime_with_mock(&root, mock, Arc::new(|_: &Event| {})).await;
        let mut err = Vec::new();
        assert_eq!(run_print(&rt, "hi", &sink, &mut err).await, 0);
        rt.close().await;
        let out = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
        assert_eq!(out, "fallback\n");
    }

    #[tokio::test]
    async fn json_result_mode_emits_one_object() {
        let root = TempDir::new().unwrap();
        let mock = Arc::new(MockProvider::new());
        mock.queue_script(events("json hello"));
        let rt = runtime_with_mock(&root, mock, Arc::new(|_: &Event| {})).await;
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(run_json_result(&rt, "hi", &mut out, &mut err).await, 0);
        rt.close().await;
        let value: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["text"], "json hello");
        assert_eq!(value["stop_reason"], "complete");
    }

    #[tokio::test]
    async fn stream_json_mode_emits_ndjson_events() {
        let root = TempDir::new().unwrap();
        let mock = Arc::new(MockProvider::new());
        mock.queue_script(events("streamed"));
        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        struct Shared(Arc<Mutex<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let sink = JsonSink::new(Shared(buffer.clone()));
        let rt = build_json_runtime(
            test_config(),
            Env::for_test(root.path().join("work"), root.path()),
            mock,
            sink.event_handler(),
            sink.subagent_handler(),
            false,
        )
        .await
        .unwrap();
        let mut err = Vec::new();
        assert_eq!(run_json_stream(&rt, "hi", &mut err).await, 0);
        rt.close().await;
        let out = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
        let lines: Vec<Value> = out
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(lines.iter().any(|line| line["type"] == "text_delta"));
        assert!(lines.iter().any(|line| line["type"] == "turn_end"));
    }

    #[test]
    fn prompts_combine_trimmed_parts() {
        assert_eq!(
            combine_prompt("  say hi ", " context "),
            "say hi\n\ncontext"
        );
        assert_eq!(combine_prompt("", "context"), "context");
        assert_eq!(combine_prompt("prompt", ""), "prompt");
    }

    #[test]
    fn rpc_prompt_param_shapes_are_accepted() {
        assert_eq!(prompt_text(&json!({"text": "a"})), "a");
        assert_eq!(prompt_text(&json!({"prompt": "b"})), "b");
        assert_eq!(prompt_text(&json!("c")), "c");
        assert_eq!(prompt_text(&Value::Null), "");
    }

    #[test]
    fn subagent_wire_keeps_ids() {
        let event = SubagentEvent {
            event_type: "subagent_start".into(),
            agent_id: "a1".into(),
            status: "running".into(),
            ..SubagentEvent::default()
        };
        let value = serde_json::to_value(SubagentWire::from(&event)).unwrap();
        assert_eq!(value["agent_id"], "a1");
        assert!(value.get("parent_tool_call_id").is_some());
    }

    #[test]
    fn no_color_honors_the_environment_variable() {
        // The variable may already be set by the test runner; the assertion is
        // deliberately one-directional.
        if std::env::var_os("NO_COLOR").is_some() {
            assert!(no_color());
        }
    }
}
