//! `tern-tui` — tern's interactive terminal user interface.
//!
//! A pure-Rust `ratatui` + `crossterm` port of the Bubble Tea UI in
//! `internal/tui`. The design is a double-buffered cell grid: [`App`] owns all
//! state and renders one [`ratatui::Frame`] per pass, so a slow terminal can
//! never block the agent loop.
//!
//! # Modules
//!
//! * [`styles`] — the CSS-theme-aware [`styles::Palette`] and semantic styles.
//! * [`markdown`] — streaming-friendly Markdown → [`ratatui::text::Line`].
//! * [`editor`] — the multiline prompt editor with history and completion.
//! * [`clipboard`] — OSC 52 and platform clipboard helpers.
//! * [`sidebar`] — the toggleable inspector.
//! * [`commands`] — the slash-command registry and parser.
//! * [`panels`], [`git_panel`], [`agents_panel`], [`setup_modal`],
//!   [`approvals`] — interactive overlays.
//! * [`modals`] — overlay dispatch and card rendering.
//! * [`app`] — [`App`], [`app::TuiOptions`], layout and rendering.
//!
//! # Example
//!
//! ```no_run
//! # async fn run() -> anyhow::Result<()> {
//! use tern_tui::{App, TuiOptions};
//!
//! let options = TuiOptions::default().with_version("0.8.0");
//! let mut app = App::new(options);
//! assert!(!app.should_quit());
//! # Ok(())
//! # }
//! ```
//!
//! [`run`] wires the app to the terminal, the agent loop, sessions,
//! checkpoints, the theme system, custom commands and skills.

pub mod agents_panel;
pub mod app;
pub mod approvals;
pub mod clipboard;
pub mod commands;
pub mod editor;
pub mod git_panel;
pub mod markdown;
pub mod modals;
pub mod panels;
pub mod setup_modal;
pub mod sidebar;
pub mod styles;
pub mod util;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::EventStream;
use futures::StreamExt;
use tokio::sync::mpsc;

pub use agents_panel::{AgentPeekModal, AgentsModal};
pub use app::{
    App, AppMsg, BalanceFetcher, BoolHook, ClipboardWriter, Entry, EntryKind, Layout,
    PendingApproval, PendingAsk, QueuedMessage, SetupCallback, SidebarHit, StatusAction, StatusHit,
    SteerHandler, SubagentCanceller, SubagentMessage, SubagentSteerer, TabAction, TabHit,
    ThinkingMode, ToolsMode, TuiOptions, TurnReport, TurnRequest, TurnSpawner, UpdateChecker,
    ValueHook,
};
pub use approvals::{ApprovalCard, ApprovalDecision, AskCard, AskResolution};
pub use clipboard::{ClipboardError, ClipboardMethod, ClipboardOptions, Platform};
pub use commands::{
    BUILTIN_COMMANDS, Command, CommandError, CommandSpec, HelpItem, Parsed, complete, help_items,
    parse,
};
pub use editor::Editor;
pub use git_panel::{GitAction, GitModal};
pub use markdown::{MarkdownOptions, render as render_markdown};
pub use modals::{Modal, ModalAction};
pub use panels::{
    AccountDraft, AccountRow, AccountsAction, AccountsModal, HelpModal, McpModal, McpServerRow,
    ModelChoice, ModelModal, ModelSort, PanelView, RewindModal, RewindTurn, SessionRow,
    SessionsModal, SkillRow, SkillsModal, StatsData, StatsModal, StatsSession, StatsTab, TextModal,
};
pub use setup_modal::{
    ProviderOption, SetupAction, SetupModal, SetupResult, SetupStep, provider_options,
};
pub use sidebar::{AgentRow, GitFile, GitSummary, JobRow, SidebarState, SidebarTarget};
pub use styles::{Palette, Styles, ThemeBase};

use app::git_summary;

/// Runs the interactive TUI until the user quits.
///
/// The function owns the terminal (alternate screen + raw mode + mouse
/// capture), streams `crossterm` events, ticks the UI at 100 ms, and forwards
/// agent events, approvals and `ask_user` prompts through an unbounded channel.
/// The terminal is always restored before returning.
pub async fn run(mut opts: TuiOptions) -> anyhow::Result<()> {
    normalize_options(&mut opts);

    let (tx, mut rx) = mpsc::unbounded_channel::<AppMsg>();
    let mut app = App::new(opts.clone());
    app.attach_channel(tx.clone());

    // --- Session, checkpoints and todos ---------------------------------
    let data_dir = tern_config::data_dir().ok();
    let session_store = data_dir
        .as_ref()
        .and_then(|dir| tern_session::Store::new(dir).ok())
        .map(Arc::new);
    let session = opts.session_id.trim().to_string();
    let active_session = session_store.as_ref().and_then(|store| {
        if session.is_empty() {
            None
        } else {
            store.open(&session).ok().map(Arc::new)
        }
    });
    if let Some(session) = &active_session {
        opts.session_id = session.id().to_string();
        app.opts.session_id = opts.session_id.clone();
    }
    if let Some(store) = &session_store {
        app.set_session_store(store.clone());
    }
    let checkpoints = match (&data_dir, active_session.as_ref()) {
        (Some(dir), Some(session)) => tern_checkpoint::Store::new(dir, session.id()).ok(),
        _ => None,
    };
    if let Some(store) = &checkpoints {
        app.set_checkpoints(Arc::new(store.clone()));
    }
    let todos = Arc::new(tern_tools::TodoStore::new());
    if !opts.todos.is_empty() {
        let _ = todos.replace(opts.todos.clone());
    }
    app.set_todos(todos.clone());

    // --- Agent and sub-agents -------------------------------------------
    let provider = build_provider_with_config_dir(&opts.config, opts.config_dir.as_deref());
    let lsp = Arc::new(tern_tools::LspManager::new(opts.work_dir.clone()));
    let registry = tern_tools::Registry::with_lsp(lsp.clone());
    let sandbox = if opts.config.sandbox {
        tern_tools::SandboxPolicy::enabled(true)
    } else {
        tern_tools::SandboxPolicy::disabled()
    };
    app.set_lsp(lsp.clone());
    let permission = Arc::new(tern_permission::Engine::new(tern_permission::Policy {
        mode: tern_permission::Mode::parse(&opts.config.permission_mode).unwrap_or_default(),
        web: tern_permission::WebPolicy::parse(&opts.config.web_permission).unwrap_or_default(),
        work_dir: Some(opts.work_dir.clone()),
        ..tern_permission::Policy::default()
    }));

    let subagent_tx = tx.clone();
    let subagent_manager = Arc::new(tern_subagent::Manager::new(tern_subagent::Config {
        max_agents: usize::try_from(opts.config.max_agents).unwrap_or(4),
        max_depth: usize::try_from(opts.config.max_agent_depth).unwrap_or(1),
        max_cost_usd: opts.config.max_cost_usd,
        max_steps: usize::try_from(opts.config.max_steps).unwrap_or(250),
        model: opts.config.model.clone(),
        reasoning_effort: opts.config.reasoning_effort.clone(),
        work_dir: opts.work_dir.clone(),
        shell: (!opts.config.shell.trim().is_empty()).then(|| opts.config.shell.clone()),
        global_config_dir: opts.config_dir.clone().unwrap_or_default(),
        provider: provider.clone(),
        registry: Some(registry.clone()),
        permission: Some(permission.as_ref().clone()),
        session: active_session.clone(),
        emit: Some(Arc::new(move |event| {
            let _ = subagent_tx.send(AppMsg::Subagent(event));
        })),
        definitions: tern_subagent::builtin_agents(),
        search_backend: opts.config.search_backend.clone(),
        search_endpoint: opts.config.search_endpoint.clone(),
        sandbox,
        lsp: Some(lsp.clone()),
        ..tern_subagent::Config::default()
    }));
    let approval_tx = tx.clone();
    subagent_manager
        .approvals()
        .set_approver(Arc::new(tern_subagent::FnApprover::new(
            move |request: tern_subagent::ApprovalRequest,
                  _cancel: tokio_util::sync::CancellationToken| {
                let tx = approval_tx.clone();
                Box::pin(async move {
                    let (responder, response) = tokio::sync::oneshot::channel();
                    let label = if request.agent_type.is_empty() {
                        request.tool_name.clone()
                    } else {
                        format!("{} · {}", request.agent_type, request.tool_name)
                    };
                    let reason = if request.reason.trim().is_empty() {
                        request.task_description.clone()
                    } else {
                        format!("{}: {}", request.task_description, request.reason)
                    };
                    let agent_request = tern_agent::ApprovalRequest {
                        tool_name: label,
                        reason,
                        path: Some(request.detail.clone()).filter(|detail| !detail.is_empty()),
                        diff: request.diff_preview,
                        ..tern_agent::ApprovalRequest::default()
                    };
                    if tx
                        .send(AppMsg::Approval {
                            request: agent_request,
                            responder: Some(responder),
                        })
                        .is_err()
                    {
                        return Ok::<bool, tern_subagent::ApprovalError>(false);
                    }
                    match response.await {
                        Ok(ApprovalDecision::Deny) | Err(_) => {
                            Ok::<bool, tern_subagent::ApprovalError>(false)
                        }
                        Ok(_) => Ok::<bool, tern_subagent::ApprovalError>(true),
                    }
                }) as tern_subagent::ApprovalFuture
            },
        )));
    registry.register(Arc::new(tern_subagent::TaskTool::new(
        subagent_manager.clone(),
    )));

    let ask_user = Arc::new(TuiAskUser { tx: tx.clone() });
    let event_tx = tx.clone();
    let approve_tx = tx.clone();
    let agent = tern_agent::Agent::new(
        tern_agent::AgentOptions::default()
            .with_config(opts.config.clone())
            .with_registry(registry)
            .with_permissions(permission)
            .with_work_dir(&opts.work_dir)
            .with_todos(todos.clone())
            .with_sandbox(sandbox)
            .with_lsp(lsp.clone())
            .with_on_event(Arc::new(move |event: &tern_agent::Event| {
                let _ = event_tx.send(AppMsg::Agent(event.clone()));
            }))
            .with_on_approve(Arc::new(move |request: tern_agent::ApprovalRequest| {
                let tx = approve_tx.clone();
                Box::pin(async move {
                    let (responder, response) = tokio::sync::oneshot::channel();
                    if tx
                        .send(AppMsg::Approval {
                            request,
                            responder: Some(responder),
                        })
                        .is_err()
                    {
                        return Ok(false);
                    }
                    match response.await {
                        Ok(ApprovalDecision::Deny) | Err(_) => Ok(false),
                        Ok(_) => Ok(true),
                    }
                })
                    as futures::future::BoxFuture<'static, Result<bool, tern_agent::AgentError>>
            }))
            .with_ask_user(ask_user)
            .with_provider_opt(provider)
            .with_session_opt(active_session)
            .with_checkpoints_opt(checkpoints.clone()),
    );
    let runtime = tokio::runtime::Handle::current();
    app.set_agent(agent.clone(), runtime.clone());

    // Provider balance polling: startup, after every turn, on demand, and on
    // the two-minute idle ticker.
    if let Some(client) = build_balance_client(&opts.config) {
        app.set_balance_fetcher(Arc::new(move || {
            let client = client.clone();
            Box::pin(async move {
                client
                    .get_balance()
                    .await
                    .map_err(|error| error.to_string())
            })
        }));
    }
    if !opts.needs_setup {
        app.refresh_balance(false);
    }

    let turn_agent = agent.clone();
    app.set_spawner(Arc::new(move |request: TurnRequest| {
        let agent = turn_agent.clone();
        tokio::spawn(async move {
            match agent
                .run_turn(
                    request.text,
                    request
                        .images
                        .iter()
                        .map(tern_provider::ContentPart::image_url)
                        .collect(),
                    request.cancel,
                )
                .await
            {
                Ok(result) => {
                    let _ = request.sender.send(AppMsg::TurnDone {
                        turn: request.turn,
                        report: Box::new(TurnReport::from(result)),
                    });
                }
                Err(error) => {
                    let _ = request.sender.send(AppMsg::TurnFailed {
                        turn: request.turn,
                        message: error.to_string(),
                        cancelled: error.is_cancelled(),
                    });
                }
            }
        });
    }));
    let steer_agent = agent.clone();
    app.set_steerer(Arc::new(move |text: &str| steer_agent.steer(text)));
    let model_agent = agent.clone();
    let model_subagents = subagent_manager.clone();
    app.set_model_hook(Arc::new(move |model: &str| {
        model_agent.set_model(model);
        model_subagents.set_model(model);
    }));
    let effort_agent = agent.clone();
    app.set_effort_hook(Arc::new(move |effort: &str| {
        effort_agent.set_reasoning_effort(effort)
    }));
    let permission_agent = agent.clone();
    let permission_subagents = subagent_manager.clone();
    app.set_permission_hook(Arc::new(move |mode: &str| {
        if let Ok(mode) = tern_permission::Mode::parse(mode) {
            permission_agent.set_permission_mode(mode);
            let updated = permission_agent.permissions();
            permission_subagents.set_permission(Some((*updated).clone()));
        }
    }));
    let cancel_subagents = subagent_manager.clone();
    app.set_subagent_canceller(Arc::new(move |id: Option<&str>| match id {
        Some(agent_id) => {
            cancel_subagents.cancel_one(agent_id);
        }
        None => {
            cancel_subagents.cancel_all();
        }
    }));
    let steer_subagents = subagent_manager.clone();
    app.set_subagent_steerer(Arc::new(move |id: &str, message: &str| {
        steer_subagents.steer(id, message)
    }));
    let super_agent = agent.clone();
    let super_subagents = subagent_manager.clone();
    app.set_super_yolo_hook(Arc::new(move |enabled: bool| {
        super_agent.set_super_yolo(enabled);
        let permission = (*super_agent.permissions()).clone();
        super_subagents.set_permission(Some(permission));
        super_subagents.set_sandbox(if enabled {
            tern_tools::SandboxPolicy::disabled()
        } else {
            sandbox
        });
    }));
    app.set_job_manager(agent.job_manager());

    // First git snapshot plus GitHub/Cloudflare status, best effort and
    // non-blocking. Mirrors Go's `fetchGitStatusCmd(true)` on startup.
    if !opts.work_dir.as_os_str().is_empty() {
        let work = opts.work_dir.clone();
        let git_tx = tx.clone();
        tokio::spawn(async move {
            let status = tern_integrations::git::status(&work).await;
            let slug = status.repo_slug.clone();
            let _ = git_tx.send(AppMsg::GitStatus(git_summary(status)));
            let (gh, cf) = tokio::join!(
                async {
                    if slug.is_empty() {
                        None
                    } else {
                        Some(tern_integrations::github::get_github_status(&work, &slug).await)
                    }
                },
                tern_integrations::cloudflare::detect_cloudflare(&work)
            );
            if let Some(gh) = gh {
                let _ = git_tx.send(AppMsg::GitHub(Box::new(gh)));
            }
            let _ = git_tx.send(AppMsg::Cloudflare(Box::new(cf)));
        });
        let index_work = opts.work_dir.clone();
        let index_tx = tx.clone();
        tokio::task::spawn_blocking(move || {
            if let Ok(index) = tern_context::index_repo(&index_work, 6000)
                && index.file_count > 0
            {
                let _ = index_tx.send(AppMsg::RepoSummary(index.summary()));
                let _ = index_tx.send(AppMsg::WorkspaceFiles(index.entries));
            }
        });
    }

    // Optional background update check; never blocks startup.
    if let Some(checker) = opts.update_checker.clone() {
        let update_tx = tx.clone();
        tokio::spawn(async move {
            if let Some(version) = checker().await {
                let _ = update_tx.send(AppMsg::UpdateAvailable(version));
            }
        });
    }

    // --- Event loop -----------------------------------------------------
    let mut terminal = ratatui::init();
    {
        let mut stdout = std::io::stdout();
        let _ = crossterm::execute!(
            stdout,
            crossterm::event::EnableMouseCapture,
            crossterm::event::EnableBracketedPaste
        );
    }
    // A panic must never leave the user's terminal in mouse-tracking or
    // bracketed-paste mode. Keep the previous hook so the panic message still
    // prints normally after the modes are restored.
    let previous_panic_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let mut stdout = std::io::stdout();
        let _ = crossterm::execute!(
            stdout,
            crossterm::event::DisableMouseCapture,
            crossterm::event::DisableBracketedPaste
        );
        previous_panic_hook(info);
    }));
    let mut mouse_captured = true;
    let mut events = EventStream::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let result: anyhow::Result<()> = loop {
        if let Err(error) = terminal.draw(|frame| app.draw(frame)) {
            break Err(error.into());
        }
        tokio::select! {
            maybe = events.next() => {
                match maybe {
                    Some(Ok(event)) => app.handle_event(event),
                    Some(Err(error)) => app.handle_msg(AppMsg::Error(format!("input: {error}"))),
                    None => break Ok(()),
                }
            }
            message = rx.recv() => {
                match message {
                    Some(message) => {
                        app.handle_msg(message);
                        // Coalesce any burst of ready backend messages before
                        // the next full-screen redraw (fast token streams).
                        let mut drained = 0;
                        while drained < 64 {
                            match rx.try_recv() {
                                Ok(next) => {
                                    app.handle_msg(next);
                                    drained += 1;
                                }
                                Err(_) => break,
                            }
                        }
                    }
                    None => break Ok(()),
                }
            }
            _ = ticker.tick() => {
                app.handle_msg(AppMsg::Tick);
                if app.tick.is_multiple_of(50) && !app.running && !opts.work_dir.as_os_str().is_empty() {
                    let work = opts.work_dir.clone();
                    let git_tx = tx.clone();
                    tokio::spawn(async move {
                        let status = tern_integrations::git::status(&work).await;
                        let _ = git_tx.send(AppMsg::GitStatus(git_summary(status)));
                    });
                }
            }
        }
        if app.mouse_disabled != !mouse_captured {
            mouse_captured = !app.mouse_disabled;
            let mut stdout = std::io::stdout();
            let _ = if mouse_captured {
                crossterm::execute!(stdout, crossterm::event::EnableMouseCapture)
            } else {
                crossterm::execute!(stdout, crossterm::event::DisableMouseCapture)
            };
        }
        if app.should_quit() {
            break Ok(());
        }
    };
    {
        let mut stdout = std::io::stdout();
        let _ = crossterm::execute!(
            stdout,
            crossterm::event::DisableMouseCapture,
            crossterm::event::DisableBracketedPaste
        );
    }
    ratatui::restore();
    result
}

fn normalize_options(opts: &mut TuiOptions) {
    if opts.work_dir.as_os_str().is_empty() {
        opts.work_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    }
    if let Ok(absolute) = std::path::absolute(&opts.work_dir) {
        opts.work_dir = absolute;
    }
    if opts.config_dir.is_none() {
        opts.config_dir = tern_config::config_dir().ok();
    }
    if opts.theme.is_none() {
        let config_dir = opts.config_dir.clone().unwrap_or_default();
        opts.theme = tern_theme::load(config_dir, &opts.work_dir).ok();
    }
    if opts.commands.is_empty() {
        opts.commands = tern_context::load_commands(&opts.work_dir, opts.config_dir.as_deref())
            .unwrap_or_default();
    }
    if opts.skills.is_empty() {
        opts.skills = tern_context::skills::list_skills(&opts.work_dir, opts.config_dir.as_deref())
            .map(|skills| skills.iter().map(SkillRow::from).collect())
            .unwrap_or_default();
    }
    if opts.version.is_empty() {
        opts.version = "dev".to_string();
    }
    // The interactive binary always restores the prompt history.
    opts.load_history = true;
    // Local providers are keyless: only prompt for setup when the resolved
    // provider actually requires an API key.
    let preset = tern_config::providers::lookup_provider(&opts.config.provider);
    let requires_key = preset.map(|preset| preset.requires_key).unwrap_or(true);
    let local = !requires_key || is_loopback_base_url(&opts.config.base_url);
    if !local && opts.config.api_key.trim().is_empty() {
        opts.needs_setup = true;
    }
}

/// Reports whether `raw_url` targets a loopback host (local inference server).
fn is_loopback_base_url(raw_url: &str) -> bool {
    tern_provider::is_loopback_url(raw_url)
}

/// The concrete client chosen for a configuration.
#[derive(Debug)]
pub(crate) enum BuiltProvider {
    /// Native Anthropic Messages API client.
    Anthropic(tern_provider::AnthropicClient),
    /// OpenAI-compatible HTTP client.
    Compat(tern_provider::DeepSeekClient),
}

impl BuiltProvider {
    fn into_dyn(self) -> Arc<dyn tern_provider::Provider> {
        match self {
            Self::Anthropic(client) => Arc::new(client),
            Self::Compat(client) => Arc::new(client),
        }
    }
}

/// The provider name after alias resolution (`anthropic` → `claude`).
fn canonical_provider_name(config: &tern_config::Config) -> String {
    tern_config::providers::lookup_provider(&config.provider)
        .map(|preset| preset.name.to_string())
        .unwrap_or_else(|| config.provider.trim().to_ascii_lowercase())
}

/// Selects and builds the concrete provider for `config`.
pub(crate) fn select_provider(config: &tern_config::Config) -> Option<BuiltProvider> {
    let preset = tern_config::providers::lookup_provider(&config.provider);
    let requires_key = preset.map(|preset| preset.requires_key).unwrap_or(true);
    let api_key = config.api_key.trim();
    if requires_key && api_key.is_empty() && !is_loopback_base_url(&config.base_url) {
        return None;
    }
    let name = canonical_provider_name(config);
    if name == "claude" {
        return Some(BuiltProvider::Anthropic(
            tern_provider::AnthropicClient::new(api_key, config.base_url.trim()),
        ));
    }
    let headers = preset
        .map(|preset| preset.extra_headers_map())
        .unwrap_or_default();
    Some(BuiltProvider::Compat(
        tern_provider::DeepSeekClient::new_openai_compat(&name, &config.base_url, api_key, headers),
    ))
}

pub fn build_provider(config: &tern_config::Config) -> Option<Arc<dyn tern_provider::Provider>> {
    build_provider_with_config_dir(config, tern_config::config_dir().ok().as_deref())
}

/// Builds a provider using an explicit tern config directory (for accounts).
///
/// When the account store has accounts for the active provider, one provider is
/// built per account. Two or more accounts are wrapped in a
/// [`tern_provider::FailoverProvider`] ordered by the sticky active account and
/// priority. Failover events are persisted back into the account store.
pub(crate) fn build_provider_with_config_dir(
    config: &tern_config::Config,
    config_dir: Option<&std::path::Path>,
) -> Option<Arc<dyn tern_provider::Provider>> {
    if let Some(dir) = config_dir
        && let Ok(store) = tern_config::load_account_store(dir)
    {
        let name = canonical_provider_name(config);
        let chain = store.enabled_failover_chain(&name);
        if !chain.is_empty() {
            let candidates: Vec<tern_provider::FailoverCandidate> = chain
                .iter()
                .filter_map(|account| build_account_candidate(config, &name, account))
                .collect();
            if candidates.len() == 1 {
                return candidates
                    .into_iter()
                    .next()
                    .map(|candidate| candidate.provider);
            }
            if !candidates.is_empty() {
                let auto = store.is_auto_failover(&name);
                let mut provider = tern_provider::FailoverProvider::new(name.clone(), candidates)
                    .with_auto_failover(auto);
                if auto {
                    let state_dir = dir.to_path_buf();
                    let state_provider = name.clone();
                    provider = provider.with_on_failover(Arc::new(move |event| {
                        let _ = tern_config::mark_account_cooldown(
                            &state_dir,
                            &state_provider,
                            &event.from_account_id,
                            &event.cooldown_until,
                            &event.reason,
                        );
                        let _ = tern_config::set_active_account(
                            &state_dir,
                            &state_provider,
                            &event.to_account_id,
                        );
                    }));
                }
                return Some(Arc::new(provider));
            }
        }
    }
    select_provider(config).map(BuiltProvider::into_dyn)
}

fn build_account_candidate(
    config: &tern_config::Config,
    provider_name: &str,
    account: &tern_config::ProviderAccount,
) -> Option<tern_provider::FailoverCandidate> {
    let api_key = if account.api_key.trim().is_empty() {
        config.api_key.trim().to_string()
    } else {
        account.api_key.trim().to_string()
    };
    let base_url = if account.base_url.trim().is_empty() {
        config.base_url.trim().to_string()
    } else {
        account.base_url.trim().to_string()
    };
    let provider: Arc<dyn tern_provider::Provider> = if provider_name == "claude" {
        if api_key.is_empty() {
            return None;
        }
        Arc::new(tern_provider::AnthropicClient::new(api_key, &base_url))
    } else {
        let preset = tern_config::providers::lookup_provider(provider_name);
        let requires_key = preset.map(|preset| preset.requires_key).unwrap_or(true);
        if requires_key && api_key.is_empty() && !is_loopback_base_url(&base_url) {
            return None;
        }
        let headers = preset
            .map(|preset| preset.extra_headers_map())
            .unwrap_or_default();
        Arc::new(tern_provider::DeepSeekClient::new_openai_compat(
            provider_name,
            &base_url,
            &api_key,
            headers,
        ))
    };
    let label = if account.label.trim().is_empty() {
        account.id.clone()
    } else {
        account.label.clone()
    };
    let mut candidate = tern_provider::FailoverCandidate::new(account.id.clone(), label, provider);
    candidate.cooldown_until = account
        .cooldown_until
        .as_deref()
        .and_then(|until| chrono::DateTime::parse_from_rfc3339(until.trim()).ok())
        .map(|until| until.with_timezone(&chrono::Utc));
    candidate.cooldown_reason = account.cooldown_reason.clone();
    Some(candidate)
}

/// Builds the concrete provider client used for balance polling.
pub(crate) fn build_balance_client(
    config: &tern_config::Config,
) -> Option<tern_provider::DeepSeekClient> {
    let preset = tern_config::providers::lookup_provider(&config.provider);
    let requires_key = preset.map(|preset| preset.requires_key).unwrap_or(true);
    let api_key = config.api_key.trim();
    if requires_key && api_key.is_empty() && !is_loopback_base_url(&config.base_url) {
        return None;
    }
    let headers = preset
        .map(|preset| preset.extra_headers_map())
        .unwrap_or_default();
    Some(tern_provider::DeepSeekClient::new_openai_compat(
        &config.provider,
        &config.base_url,
        api_key,
        headers,
    ))
}

struct TuiAskUser {
    tx: mpsc::UnboundedSender<AppMsg>,
}

impl tern_tools::AskUser for TuiAskUser {
    fn ask<'life0, 'async_trait>(
        &'life0 self,
        question: String,
        options: Vec<String>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<String, tern_tools::ToolError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        let tx = self.tx.clone();
        Box::pin(async move {
            let (responder, response) = tokio::sync::oneshot::channel();
            if tx
                .send(AppMsg::AskUser {
                    question,
                    options,
                    responder: Some(responder),
                })
                .is_err()
            {
                return Err(tern_tools::ToolError::new(
                    "ask_user",
                    "the UI is no longer running",
                ));
            }
            match response.await {
                Ok(answer) if !answer.trim().is_empty() => Ok(answer),
                Ok(_) => Err(tern_tools::ToolError::new(
                    "ask_user",
                    "the user dismissed the question",
                )),
                Err(_) => Err(tern_tools::ToolError::new(
                    "ask_user",
                    "the question was cancelled",
                )),
            }
        })
    }
}

/// Helper trait so `AgentOptions` construction reads linearly in [`run`].
trait AgentOptionsExt {
    fn with_provider_opt(self, provider: Option<Arc<dyn tern_provider::Provider>>) -> Self;
    fn with_session_opt(self, session: Option<Arc<tern_session::Session>>) -> Self;
    fn with_checkpoints_opt(self, checkpoints: Option<tern_checkpoint::Store>) -> Self;
}

impl AgentOptionsExt for tern_agent::AgentOptions {
    fn with_provider_opt(mut self, provider: Option<Arc<dyn tern_provider::Provider>>) -> Self {
        if let Some(provider) = provider {
            self = self.with_provider(provider);
        }
        self
    }

    fn with_session_opt(mut self, session: Option<Arc<tern_session::Session>>) -> Self {
        if let Some(session) = session {
            self = self.with_session(session);
        }
        self
    }

    fn with_checkpoints_opt(mut self, checkpoints: Option<tern_checkpoint::Store>) -> Self {
        if let Some(checkpoints) = checkpoints {
            self = self.with_checkpoints(checkpoints);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_options_are_in_memory() {
        let opts = TuiOptions::default();
        assert!(opts.config_dir.is_none());
        assert!(!opts.needs_setup);
        assert_eq!(opts.version, "dev");
        assert!(opts.models.is_empty());
    }

    #[test]
    fn options_builder_sets_fields() {
        let opts = TuiOptions::default()
            .with_version("1.2.3")
            .with_work_dir("/tmp/ws")
            .with_config_dir("/tmp/cfg")
            .with_context_window(4096)
            .with_no_color(true)
            .with_history(true);
        assert_eq!(opts.version, "1.2.3");
        assert_eq!(opts.work_dir, PathBuf::from("/tmp/ws"));
        assert_eq!(opts.config_dir, Some(PathBuf::from("/tmp/cfg")));
        assert_eq!(opts.context_window, 4096);
        assert!(opts.no_color);
        assert!(opts.load_history);
    }

    #[test]
    fn provider_requires_a_key_unless_local() {
        let mut config = tern_config::Config::default();
        config.api_key.clear();
        assert!(build_provider(&config).is_none());
        config.api_key = "sk-test".to_string();
        assert!(build_provider(&config).is_some());
        config.provider = "ollama".to_string();
        config.api_key.clear();
        assert!(build_provider(&config).is_some());
    }

    #[test]
    fn balance_client_requires_a_key_unless_local() {
        let mut config = tern_config::Config::default();
        config.api_key.clear();
        assert!(build_balance_client(&config).is_none());
        config.api_key = "sk-test".to_string();
        assert!(build_balance_client(&config).is_some());
        config.provider = "ollama".to_string();
        config.api_key.clear();
        assert!(build_balance_client(&config).is_some());
    }

    #[test]
    fn build_provider_selects_anthropic_for_claude() {
        let mut config = tern_config::Config {
            provider: "claude".to_string(),
            api_key: "sk-ant-test".to_string(),
            base_url: "https://api.anthropic.com/v1".to_string(),
            ..tern_config::Config::default()
        };
        match select_provider(&config).expect("anthropic provider") {
            BuiltProvider::Anthropic(client) => {
                assert_eq!(client.api_key, "sk-ant-test");
                assert_eq!(client.base_url, "https://api.anthropic.com/v1");
            }
            other => panic!("expected AnthropicClient, got {other:?}"),
        }
        // The alias resolves to the same native client.
        config.provider = "anthropic".to_string();
        assert!(matches!(
            select_provider(&config),
            Some(BuiltProvider::Anthropic(_))
        ));
    }

    #[test]
    fn build_provider_uses_compat_client_for_api_and_local_providers() {
        for name in ["deepseek", "openrouter", "gemini", "ollama", "lmstudio"] {
            let preset = tern_config::providers::lookup_provider(name).expect("preset");
            let config = tern_config::Config {
                provider: name.to_string(),
                api_key: if preset.requires_key {
                    "sk-test".to_string()
                } else {
                    String::new()
                },
                base_url: preset.base_url.to_string(),
                ..tern_config::Config::default()
            };
            assert!(
                matches!(select_provider(&config), Some(BuiltProvider::Compat(_))),
                "expected a compat client for {name}"
            );
        }
    }

    #[test]
    fn loopback_base_url_does_not_require_a_key_or_setup() {
        let dir = tempfile::tempdir().unwrap();
        let mut opts = TuiOptions::default()
            .with_work_dir(dir.path())
            .with_config_dir(dir.path());
        opts.config.provider = "custom".to_string();
        opts.config.base_url = "http://127.0.0.1:8000/v1".to_string();
        opts.config.api_key.clear();
        opts.needs_setup = false;
        normalize_options(&mut opts);
        assert!(!opts.needs_setup);
        assert!(matches!(
            select_provider(&opts.config),
            Some(BuiltProvider::Compat(_))
        ));
    }

    #[test]
    fn local_provider_does_not_force_setup() {
        let dir = tempfile::tempdir().unwrap();
        let mut opts = TuiOptions::default()
            .with_work_dir(dir.path())
            .with_config_dir(dir.path());
        opts.config.provider = "ollama".to_string();
        opts.config.api_key.clear();
        opts.needs_setup = false;
        normalize_options(&mut opts);
        assert!(!opts.needs_setup);
    }

    #[test]
    fn hosted_provider_without_key_forces_setup() {
        let dir = tempfile::tempdir().unwrap();
        let mut opts = TuiOptions::default()
            .with_work_dir(dir.path())
            .with_config_dir(dir.path());
        opts.config.provider = "deepseek".to_string();
        opts.config.api_key.clear();
        opts.needs_setup = false;
        normalize_options(&mut opts);
        assert!(opts.needs_setup);
    }

    #[test]
    fn cancellation_tokens_start_active() {
        let token = tokio_util::sync::CancellationToken::new();
        assert!(!token.is_cancelled());
    }
}
