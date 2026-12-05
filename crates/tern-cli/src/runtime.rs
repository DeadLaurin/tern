//! Wiring for the complete command-line runtime.
//!
//! [`Runtime::build`] constructs every dependency once and shares it with the
//! agent loop, the sub-agent manager and the front ends (`serve`, `acp`, the
//! TUI). The provider is always injected by the caller, which keeps tests
//! hermetic and lets `tern serve` own the HTTP client lifecycle.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tern_agent::adapters::{
    ExtensionToolAdapter, McpTool, register_skill_tool, register_web_tools,
};
use tern_agent::{Agent, AgentOptions, ApprovalHandler, EventHandler};
use tern_checkpoint::Store as CheckpointStore;
use tern_config::{Config, FlagOverrides, LoadOptions};
use tern_ext::{HookEvent, HookInput, Runner, load_hook_configs, load_mcp_configs};
use tern_permission::{Engine, Mode, Policy, WebPolicy};
use tern_provider::{Provider, Usage};
use tern_session::{Session, Store as SessionStore};
use tern_subagent::{Event as SubagentEvent, EventSink, Manager, ManagerConfig, TaskTool};
use tern_tools::{AskUser, JobManager, LspManager, Registry, SandboxPolicy, TodoStore, TodoTool};
use tokio_util::sync::CancellationToken;

use crate::provider_factory::{
    build_provider_with_config_dir, is_loopback_base_url, provider_needs_no_key,
};

/// Controls [`Runtime::build`].
pub struct RuntimeOptions {
    /// Effective configuration.
    pub config: Config,
    /// Absolute workspace root.
    pub work_dir: PathBuf,
    /// Model backend. Always supplied by the caller.
    pub provider: Arc<dyn Provider>,
    /// Global config directory; defaults to the platform path.
    pub config_dir: Option<PathBuf>,
    /// Data directory; defaults to the platform path.
    pub data_dir: Option<PathBuf>,
    /// Resume a specific session id.
    pub resume: Option<String>,
    /// Continue the most recent session for the workspace.
    pub continue_latest: bool,
    /// Force plan (read-only) mode regardless of the configured mode.
    pub plan: bool,
    /// Hidden super-yolo mode: yolo permissions without the OS sandbox.
    pub super_yolo: bool,
    /// Agent event observer.
    pub on_event: Option<EventHandler>,
    /// Sub-agent event observer.
    pub on_subagent_event: Option<EventSink>,
    /// Tool approval handler.
    pub on_approve: Option<ApprovalHandler>,
    /// Interactive question handler for `ask_user`.
    pub on_ask_user: Option<Arc<dyn AskUser>>,
    /// Cancellation token shared with the agent loop.
    pub cancel: Option<CancellationToken>,
}

impl RuntimeOptions {
    /// Builds options with a required config, workspace and provider.
    pub fn new(config: Config, work_dir: impl Into<PathBuf>, provider: Arc<dyn Provider>) -> Self {
        Self {
            config,
            work_dir: work_dir.into(),
            provider,
            config_dir: None,
            data_dir: None,
            resume: None,
            continue_latest: false,
            plan: false,
            super_yolo: false,
            on_event: None,
            on_subagent_event: None,
            on_approve: None,
            on_ask_user: None,
            cancel: None,
        }
    }
}

/// The fully wired command-line application.
pub struct Runtime {
    /// Effective configuration.
    pub config: Config,
    /// Global configuration directory.
    pub config_dir: PathBuf,
    /// Data directory (sessions, checkpoints).
    pub data_dir: PathBuf,
    /// Workspace root.
    pub work_dir: PathBuf,
    /// Provider handle.
    pub provider: Arc<dyn Provider>,
    /// Permission engine shared by the agent and sub-agents.
    pub permissions: Arc<Engine>,
    /// Session persistence.
    pub session_store: SessionStore,
    /// Active session transcript.
    pub session: Arc<Session>,
    /// Checkpoint store for the active session.
    pub checkpoints: CheckpointStore,
    /// Tool registry.
    pub registry: Registry,
    /// Language-server manager shared with tools and sub-agents.
    pub lsp: Arc<LspManager>,
    /// Background shell-job manager shared with the bash tool.
    pub jobs: Arc<JobManager>,
    /// Structured todo store.
    pub todos: Arc<TodoStore>,
    /// Lifecycle hooks.
    pub hooks: Arc<Runner>,
    /// MCP clients.
    pub mcp: Arc<tern_ext::Manager>,
    /// Discovered extensions.
    pub extensions: Vec<tern_ext::Extension>,
    /// Sub-agent manager.
    pub subagents: Arc<Manager>,
    /// The agent loop.
    pub agent: Agent,
    /// Non-fatal startup diagnostics.
    pub warnings: Vec<String>,
    /// Cancellation token for the active turn.
    pub cancel: CancellationToken,
    closed: AtomicBool,
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime")
            .field("work_dir", &self.work_dir)
            .field("config_dir", &self.config_dir)
            .field("data_dir", &self.data_dir)
            .field("model", &self.config.model)
            .field("session", &self.session.id())
            .field("extensions", &self.extensions.len())
            .field("warnings", &self.warnings.len())
            .finish()
    }
}

impl Runtime {
    /// Wires the complete runtime.
    pub async fn build(opts: RuntimeOptions) -> anyhow::Result<Self> {
        let work_dir = absolute_dir(&opts.work_dir)?;
        let config_dir = match opts.config_dir.clone() {
            Some(dir) => dir,
            None => tern_config::config_dir()?,
        };
        let data_dir = match opts.data_dir.clone() {
            Some(dir) => dir,
            None => tern_config::data_dir()?,
        };
        let cancel = opts.cancel.clone().unwrap_or_default();

        let mode_name = if opts.plan {
            "plan".to_string()
        } else {
            opts.config.permission_mode.clone()
        };
        let mode =
            Mode::parse(&mode_name).map_err(|error| anyhow::anyhow!("permission mode: {error}"))?;
        let web = WebPolicy::parse(&opts.config.web_permission)
            .map_err(|error| anyhow::anyhow!("web permission: {error}"))?;
        let permissions = Arc::new(Engine::new(Policy {
            mode,
            web,
            work_dir: Some(work_dir.clone()),
            ..Policy::default()
        }));
        if opts.super_yolo {
            permissions.set_super_yolo(true);
        }
        let sandbox = if opts.config.sandbox && !opts.super_yolo {
            SandboxPolicy::enabled(true)
        } else {
            SandboxPolicy::disabled()
        };

        let session_store = SessionStore::new(&data_dir)?;
        let session = Arc::new(open_session(
            &session_store,
            &work_dir,
            &opts.config.model,
            &opts.config.provider,
            opts.resume.as_deref(),
            opts.continue_latest,
        )?);
        let checkpoints = CheckpointStore::new(data_dir.join("checkpoints"), session.id())?;

        let mut warnings = Vec::new();

        // Project-local `.tern/` configuration is executable code. It only
        // loads for explicitly trusted workspaces.
        let trusted = match tern_config::is_workspace_trusted_in(&config_dir, &work_dir) {
            Ok(trusted) => trusted,
            Err(error) => {
                warnings.push(format!("workspace trust: {error}"));
                false
            }
        };
        if !trusted && tern_config::has_project_extensions(&work_dir) {
            warnings.push(format!(
                "workspace {} is not trusted: skipping project .tern plugins, hooks, and MCP servers (run \"tern trust\" to enable them)",
                work_dir.display()
            ));
        }

        let (extensions, mut ext_warnings) = tern_ext::discover_extensions(
            trusted.then_some(work_dir.as_path()),
            Some(config_dir.as_path()),
        );
        warnings.append(&mut ext_warnings);
        let extension_set = tern_ext::ExtensionSet::new(extensions.clone());

        let (mut hook_configs, mut hook_warnings) =
            load_hook_configs(&config_dir, Some(&work_dir), trusted);
        warnings.append(&mut hook_warnings);
        hook_configs.extend(extension_set.hooks());
        let hooks = Arc::new(Runner::new(hook_configs));

        let (mut mcp_configs, mut mcp_warnings) =
            load_mcp_configs(&config_dir, Some(&work_dir), trusted);
        warnings.append(&mut mcp_warnings);
        mcp_configs.extend(extension_set.mcp_servers());
        let mcp = Arc::new(tern_ext::Manager::new(mcp_configs.clone()));

        // --- Tool registry -------------------------------------------------
        let lsp = Arc::new(LspManager::new(work_dir.clone()));
        let registry = Registry::with_lsp(lsp.clone());
        let jobs = registry.job_manager();
        let todos = Arc::new(TodoStore::new());
        registry.register(Arc::new(TodoTool::with_store(todos.clone())));
        register_skill_tool(&registry, work_dir.clone());

        let searcher = match tern_web::WebSearcher::new(tern_web::SearchConfig {
            backend: opts.config.search_backend.clone(),
            endpoint: opts.config.search_endpoint.clone(),
            ..tern_web::SearchConfig::default()
        }) {
            Ok(searcher) => Some(Arc::new(searcher) as Arc<dyn tern_agent::adapters::WebSearch>),
            Err(error) => {
                warnings.push(format!("web search disabled: {error}"));
                None
            }
        };
        register_web_tools(&registry, tern_web::FetchOptions::default(), searcher);

        for tool in extension_set.tools() {
            registry.register(Arc::new(ExtensionToolAdapter::new(tool)));
        }

        if !mcp_configs.is_empty() {
            let errors = mcp.connect().await;
            for error in errors {
                warnings.push(format!("mcp: {error}"));
            }
            let (tools, errors) = mcp.tools().await;
            for tool in tools {
                registry.register(Arc::new(McpTool::new(Some(mcp.clone()), tool)));
            }
            for error in errors {
                warnings.push(format!("mcp tools: {error}"));
            }
        }

        // --- Sub-agents -----------------------------------------------------
        let hook_runner = hooks.clone();
        let user_sink = opts.on_subagent_event.clone();
        let session_id = session.id().to_string();
        let work_dir_for_hooks = work_dir.clone();
        let emit: EventSink = Arc::new(move |event: SubagentEvent| {
            let input = SubagentEvent::clone(&event);
            if !hook_runner.hooks.is_empty() {
                let runner = hook_runner.clone();
                let session_id = session_id.clone();
                let cwd = work_dir_for_hooks.clone();
                tokio::spawn(async move {
                    let hook_event = match input.event_type.as_str() {
                        tern_subagent::types::EVENT_SUBAGENT_START => HookEvent::SubagentStart,
                        tern_subagent::types::EVENT_SUBAGENT_END => HookEvent::SubagentEnd,
                        _ => return,
                    };
                    if hook_event == HookEvent::SubagentStart
                        && input.status != tern_subagent::types::STATUS_RUNNING
                    {
                        return;
                    }
                    let mut hook = HookInput::new(hook_event)
                        .with_agent(input.agent_type.clone())
                        .with_session_id(session_id)
                        .with_cwd(cwd.display().to_string())
                        .with_extra("agent_id", serde_json::json!(input.agent_id))
                        .with_extra("description", serde_json::json!(input.description))
                        .with_extra("status", serde_json::json!(input.status))
                        .with_extra("summary", serde_json::json!(input.summary))
                        .with_extra("detail", serde_json::json!(input.detail));
                    hook.tool = input.current_tool;
                    let _ = runner.run(&hook).await;
                });
            }
            if let Some(sink) = &user_sink {
                sink(event);
            }
        });

        let pricing = opts.config.clone();
        let cost_fn: tern_subagent::runner::CostFn = Arc::new(move |model: &str, usage: &Usage| {
            let miss = if usage.prompt_cache_miss_tokens == 0 && usage.prompt_cache_hit_tokens == 0
            {
                usage.prompt_tokens
            } else {
                usage.prompt_cache_miss_tokens
            };
            pricing.estimate_cost(
                model,
                usage.prompt_cache_hit_tokens as u64,
                miss as u64,
                usage.completion_tokens as u64,
                chrono::Utc::now(),
            )
        });

        let subagents = Arc::new(Manager::new(ManagerConfig {
            max_agents: usize::try_from(opts.config.max_agents).unwrap_or(4),
            max_depth: usize::try_from(opts.config.max_agent_depth).unwrap_or(1),
            max_cost_usd: opts.config.max_cost_usd,
            max_steps: usize::try_from(opts.config.max_steps).unwrap_or(250),
            model: opts.config.model.clone(),
            reasoning_effort: opts.config.reasoning_effort.clone(),
            work_dir: work_dir.clone(),
            shell: (!opts.config.shell.trim().is_empty()).then(|| opts.config.shell.clone()),
            global_config_dir: config_dir.clone(),
            sandbox,
            lsp: Some(lsp.clone()),
            provider: Some(opts.provider.clone()),
            registry: Some(registry.clone()),
            permission: Some(permissions.as_ref().clone()),
            session: Some(session.clone()),
            emit: Some(emit),
            cost_fn: Some(cost_fn),
            definitions: tern_subagent::builtin_agents(),
            search_backend: opts.config.search_backend.clone(),
            search_endpoint: opts.config.search_endpoint.clone(),
            plan_mode: mode == Mode::Plan,
            ..ManagerConfig::default()
        }));
        registry.register(Arc::new(TaskTool::new(subagents.clone())));

        // --- Agent ----------------------------------------------------------
        let mut agent_options = AgentOptions::default()
            .with_config(opts.config.clone())
            .with_provider(opts.provider.clone())
            .with_registry(registry.clone())
            .with_permissions(permissions.clone())
            .with_checkpoints(checkpoints.clone())
            .with_session(session.clone())
            .with_hooks(hooks.clone())
            .with_todos(todos.clone())
            .with_sandbox(sandbox)
            .with_lsp(lsp.clone())
            .with_work_dir(work_dir.clone());
        if let Some(handler) = opts.on_event {
            agent_options = agent_options.with_on_event(handler);
        }
        if let Some(handler) = opts.on_approve {
            agent_options = agent_options.with_on_approve(handler);
        }
        if let Some(ask_user) = opts.on_ask_user {
            agent_options = agent_options.with_ask_user(ask_user);
        }
        let agent = Agent::new(agent_options);

        Ok(Self {
            config: opts.config,
            config_dir,
            data_dir,
            work_dir,
            provider: opts.provider,
            permissions,
            session_store,
            session,
            checkpoints,
            registry,
            lsp,
            jobs,
            todos,
            hooks,
            mcp,
            extensions,
            subagents,
            agent,
            warnings,
            cancel,
            closed: AtomicBool::new(false),
        })
    }

    /// Cancels the active turn and waits for sub-agents to settle.
    pub async fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.cancel.cancel();
        self.subagents.cancel_all();
        // A fresh token: `cancel_all` already cancelled the sub-agents, so a
        // child of `self.cancel` would make the wait return immediately.
        let wait = CancellationToken::new();
        let timeout = tokio::time::sleep(Duration::from_secs(5));
        tokio::select! {
            _ = self.subagents.wait_context(&wait) => {}
            _ = timeout => {}
        }
        let _ = self.registry.close().await;
        let _ = self.mcp.close().await;
    }

    /// Returns the effective provider, rebuilding it only when a front end
    /// installed a new configuration.
    pub fn rebuild_provider(&self, config: &Config) -> Arc<dyn Provider> {
        build_provider_with_config_dir(config, Some(&self.config_dir))
    }

    /// Loads the effective configuration for this runtime's workspace.
    pub fn effective_config(&self, flags: FlagOverrides) -> anyhow::Result<Config> {
        let flags =
            crate::flags_with_provider_default_model(&self.work_dir, &self.config_dir, flags)?;
        Ok(tern_config::load(&LoadOptions {
            work_dir: Some(self.work_dir.clone()),
            config_dir: Some(self.config_dir.clone()),
            flags,
        })?)
    }
}

/// Opens the session selected by `resume`/`continue`, or creates a new one.
///
/// The active provider is recorded on the transcript so `/stats` and
/// `tern stats` can attribute every turn to the backend that produced it.
pub fn open_session(
    store: &SessionStore,
    work_dir: &Path,
    model: &str,
    provider: &str,
    resume: Option<&str>,
    continue_latest: bool,
) -> anyhow::Result<Session> {
    let provider = provider.trim();
    if let Some(resume) = resume.map(str::trim).filter(|resume| !resume.is_empty()) {
        let session = store
            .open(resume)
            .map_err(|error| anyhow::anyhow!("resume session {resume:?}: {error}"))?;
        record_session_provider(&session, provider);
        return Ok(session);
    }
    if continue_latest {
        match store.latest_for_work_dir(&work_dir.to_string_lossy()) {
            Ok(session) => {
                record_session_provider(&session, provider);
                return Ok(session);
            }
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(anyhow::anyhow!("continue session: {error}")),
        }
    }
    let mut meta = tern_session::SessionMeta {
        model: model.to_string(),
        provider: provider.to_string(),
        work_dir: work_dir.to_string_lossy().to_string(),
        ..tern_session::SessionMeta::default()
    };
    meta.created_at = Some(chrono::Utc::now());
    store
        .create(meta)
        .map_err(|error| anyhow::anyhow!("create session: {error}"))
}

fn record_session_provider(session: &Session, provider: &str) {
    if provider.is_empty() || session.provider() == provider {
        return;
    }
    if let Err(error) = session.set_provider(provider) {
        tracing::debug!("record session provider: {error}");
    }
}

/// Resolves an API key for `provider_name`, prompting once when possible.
///
/// Mirrors Go's `ensureAPIKeyForProvider`: loopback endpoints are keyless, and
/// a non-interactive invocation without stored credentials fails with an
/// actionable message.
pub fn ensure_api_key(
    config_dir: &Path,
    provider_name: &str,
    base_url: &str,
    stdin_tty: bool,
    input: &mut dyn std::io::BufRead,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> anyhow::Result<String> {
    if is_loopback_base_url(base_url) {
        return Ok("local".to_string());
    }
    let stored = tern_config::load_api_key_for_provider(config_dir, provider_name)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    if !stored.trim().is_empty() {
        return Ok(stored);
    }

    let preset = tern_config::lookup_provider(provider_name);
    let needs_key = preset.map(|preset| preset.requires_key).unwrap_or(true);
    if !needs_key {
        return Ok("local".to_string());
    }

    let env_name = preset
        .map(|preset| preset.env_var)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| {
            if provider_name.eq_ignore_ascii_case("deepseek") {
                tern_config::ENV_API_KEY
            } else {
                tern_config::ENV_GENERIC_API_KEY
            }
        });

    if !stdin_tty {
        anyhow::bail!(
            "{env_name} is not set and no stored credentials were found for {provider_name:?}; set {env_name} or run `tern` interactively once to save a key"
        );
    }

    write!(out, "Enter {env_name}: ")?;
    out.flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    writeln!(out)?;
    let key = tern_config::sanitize_api_key(&line);
    if key.is_empty() {
        anyhow::bail!("API key must not be empty");
    }
    tern_config::save_api_key_for_provider(config_dir, provider_name, &key)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    writeln!(
        err,
        "tern: saved {provider_name} API key to {}",
        config_dir.display()
    )?;
    Ok(key)
}

/// Applies the first-run key resolution to `config` in place.
pub fn resolve_config_api_key(
    config: &mut Config,
    config_dir: &Path,
    stdin_tty: bool,
    input: &mut dyn std::io::BufRead,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> anyhow::Result<()> {
    if !config.api_key.trim().is_empty() {
        return Ok(());
    }
    if provider_needs_no_key(config) && is_loopback_base_url(&config.base_url) {
        config.api_key = "local".to_string();
        return Ok(());
    }
    if !provider_needs_no_key(config) {
        let key = ensure_api_key(
            config_dir,
            &config.provider,
            &config.base_url,
            stdin_tty,
            input,
            out,
            err,
        )?;
        config.api_key = key;
    }
    Ok(())
}

fn absolute_dir(path: &Path) -> anyhow::Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(tern_safepath::clean_path(&abs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tern_provider::MockProvider;

    fn config() -> Config {
        Config {
            model: "deepseek-flash".into(),
            api_key: "test".into(),
            ..Config::default()
        }
    }

    #[tokio::test]
    async fn builds_a_complete_runtime_with_mock_provider() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let provider = Arc::new(MockProvider::new());
        let rt = Runtime::build(RuntimeOptions {
            config: config(),
            work_dir: work.clone(),
            provider: provider.clone(),
            config_dir: Some(root.path().join("config")),
            data_dir: Some(root.path().join("data")),
            ..RuntimeOptions::new(config(), work.clone(), provider)
        })
        .await
        .unwrap();

        assert_eq!(rt.work_dir, work);
        assert_eq!(rt.config.model, "deepseek-flash");
        assert_eq!(rt.permissions.mode(), Mode::Ask);
        assert!(!rt.session.id().is_empty());
        for tool in [
            "read",
            "write",
            "edit",
            "bash",
            "todo",
            "web_fetch",
            "task",
            "skill",
        ] {
            assert!(rt.registry.contains(tool), "missing tool {tool}");
        }
        assert!(rt.subagents.definitions().is_ok());
        rt.close().await;
    }

    #[tokio::test]
    async fn plan_mode_overrides_the_configuration() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let provider = Arc::new(MockProvider::new());
        let mut cfg = config();
        cfg.permission_mode = "yolo".into();
        let rt = Runtime::build(RuntimeOptions {
            config: cfg.clone(),
            work_dir: work.clone(),
            provider: provider.clone(),
            config_dir: Some(root.path().join("config")),
            data_dir: Some(root.path().join("data")),
            plan: true,
            ..RuntimeOptions::new(cfg, work, provider)
        })
        .await
        .unwrap();
        assert_eq!(rt.permissions.mode(), Mode::Plan);
        rt.close().await;
    }

    #[tokio::test]
    async fn resume_and_continue_open_the_expected_session() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let config_dir = root.path().join("config");
        let data_dir = root.path().join("data");
        let provider = Arc::new(MockProvider::new());

        let first = Runtime::build(RuntimeOptions {
            config: config(),
            work_dir: work.clone(),
            provider: provider.clone(),
            config_dir: Some(config_dir.clone()),
            data_dir: Some(data_dir.clone()),
            ..RuntimeOptions::new(config(), work.clone(), provider.clone())
        })
        .await
        .unwrap();
        let id = first.session.id().to_string();
        first.close().await;

        let resumed = Runtime::build(RuntimeOptions {
            config: config(),
            work_dir: work.clone(),
            provider: provider.clone(),
            config_dir: Some(config_dir.clone()),
            data_dir: Some(data_dir.clone()),
            resume: Some(id.clone()),
            ..RuntimeOptions::new(config(), work.clone(), provider.clone())
        })
        .await
        .unwrap();
        assert_eq!(resumed.session.id(), id);
        resumed.close().await;

        let continued = Runtime::build(RuntimeOptions {
            config: config(),
            work_dir: work.clone(),
            provider,
            config_dir: Some(config_dir),
            data_dir: Some(data_dir),
            continue_latest: true,
            ..RuntimeOptions::new(config(), work.clone(), Arc::new(MockProvider::new()))
        })
        .await
        .unwrap();
        assert_eq!(continued.session.id(), id);
        continued.close().await;
    }

    #[tokio::test]
    async fn untrusted_project_extensions_are_skipped_until_trusted() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        let plugin = work.join(".tern/plugins/demo");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.toml"),
            "name = \"demo\"\n\n[[tools]]\nname = \"probe\"\ndescription = \"probe\"\ncommand = \"echo\"\nread_only = true\n",
        )
        .unwrap();
        let config_dir = root.path().join("config");
        let data_dir = root.path().join("data");
        let provider = Arc::new(MockProvider::new());

        let untrusted = Runtime::build(RuntimeOptions {
            config: config(),
            work_dir: work.clone(),
            provider: provider.clone(),
            config_dir: Some(config_dir.clone()),
            data_dir: Some(data_dir.clone()),
            ..RuntimeOptions::new(config(), work.clone(), provider.clone())
        })
        .await
        .unwrap();
        assert!(untrusted.extensions.is_empty());
        assert!(
            untrusted.warnings.iter().any(|warning| {
                warning.contains("not trusted") && warning.contains("tern trust")
            })
        );
        untrusted.close().await;

        tern_config::trust_workspace_in(&config_dir, &work).unwrap();
        let trusted = Runtime::build(RuntimeOptions {
            config: config(),
            work_dir: work.clone(),
            provider,
            config_dir: Some(config_dir),
            data_dir: Some(data_dir),
            ..RuntimeOptions::new(config(), work, Arc::new(MockProvider::new()))
        })
        .await
        .unwrap();
        assert_eq!(trusted.extensions.len(), 1);
        assert!(trusted.registry.contains("ext_demo_probe"));
        trusted.close().await;
    }

    #[test]
    fn loopback_base_urls_never_need_a_key() {
        let root = TempDir::new().unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input = std::io::Cursor::new(Vec::new());
        let key = ensure_api_key(
            root.path(),
            "deepseek",
            "http://127.0.0.1:11434/v1",
            false,
            &mut input,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(key, "local");
    }

    #[tokio::test]
    async fn super_yolo_disables_the_sandbox_and_escalates_permissions() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let provider = Arc::new(MockProvider::new());
        let rt = Runtime::build(RuntimeOptions {
            config: config(),
            work_dir: work.clone(),
            provider: provider.clone(),
            config_dir: Some(root.path().join("config")),
            data_dir: Some(root.path().join("data")),
            super_yolo: true,
            ..RuntimeOptions::new(config(), work, provider)
        })
        .await
        .unwrap();
        assert!(rt.permissions.is_super_yolo());
        assert!(!rt.agent.sandbox().enabled);
        assert!(rt.registry.contains("lsp"));
        rt.close().await;
    }

    #[test]
    fn non_interactive_missing_key_is_actionable() {
        let root = TempDir::new().unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input = std::io::Cursor::new(Vec::new());
        let error = ensure_api_key(
            root.path(),
            "deepseek",
            "https://api.deepseek.com",
            false,
            &mut input,
            &mut out,
            &mut err,
        )
        .unwrap_err();
        assert!(error.to_string().contains("DEEPSEEK_API_KEY"), "{error}");
    }
}
