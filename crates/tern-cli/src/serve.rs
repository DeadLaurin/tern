//! `tern serve` — the loopback/LAN web UI.
//!
//! The listener is bound *before* sessions and MCP clients are created so a
//! busy port fails fast. Binding to anything other than loopback automatically
//! enables password authentication unless the user explicitly opted out.

use std::sync::{Arc, RwLock};

use tern_agent::{ApprovalHandler, EventHandler};
use tern_config::FlagOverrides;
use tern_provider::Provider;
use tern_serve::Server;
use tern_tools::{AskUser, ToolError};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::Env;
use crate::cli::{DEFAULT_LOCAL_BASE_URL, ServeArgs};
use crate::provider_factory::{
    build_provider_with_config_dir, is_loopback_base_url, provider_needs_no_key,
};
use crate::runtime::{Runtime, RuntimeOptions, resolve_config_api_key};
use crate::update::check_update_cached;

/// Resolved authentication settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServeAuth {
    /// Password required by the server, when enabled.
    pub password: String,
    /// Whether password authentication is enabled.
    pub enabled: bool,
    /// Whether the password was generated for this run.
    pub generated: bool,
}

/// Decides whether the server requires a password.
pub fn resolve_auth(args: &ServeArgs, host: &str, env_password: Option<&str>) -> ServeAuth {
    if args.no_auth {
        return ServeAuth::default();
    }
    let password = args
        .password
        .as_deref()
        .map(str::trim)
        .filter(|password| !password.is_empty())
        .map(str::to_string)
        .or_else(|| {
            env_password
                .map(str::trim)
                .filter(|password| !password.is_empty())
                .map(str::to_string)
        });
    if let Some(password) = password {
        return ServeAuth {
            password,
            enabled: true,
            generated: false,
        };
    }
    if args.auth || !tern_config::is_loopback_host(host) {
        return ServeAuth {
            password: tern_serve::generate_password(),
            enabled: true,
            generated: true,
        };
    }
    ServeAuth::default()
}

/// Renders the startup banner. User-supplied passwords are never echoed.
pub fn banner(
    version: &str,
    port: u16,
    host: &str,
    auth: &ServeAuth,
    config: &tern_config::Config,
    session_id: &str,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("tern serve {version}\n"));
    out.push_str(&format!("  {:<11} http://127.0.0.1:{port}\n", "local"));
    if !tern_config::is_loopback_host(host) {
        if host != "0.0.0.0" && host != "::" {
            out.push_str(&format!("  {:<11} http://{host}:{port}\n", "lan"));
        } else {
            let addresses = tern_serve::lan_addresses();
            if addresses.is_empty() {
                out.push_str(&format!("  {:<11} (no LAN IPv4 address found)\n", "lan"));
            } else {
                for address in addresses {
                    out.push_str(&format!("  {:<11} http://{address}:{port}\n", "lan"));
                }
            }
        }
    }
    if !auth.enabled {
        let hint = if tern_config::is_loopback_host(host) {
            "disabled (use --password <pw> or --auth to enable)"
        } else {
            "disabled (LAN open — use --password <pw> or --auth to protect)"
        };
        out.push_str(&format!("  {:<11} {hint}\n", "password"));
    } else if auth.generated {
        out.push_str(&format!(
            "  {:<11} {}  (generated)\n",
            "password", auth.password
        ));
    } else {
        out.push_str(&format!(
            "  {:<11} configured (via --password or TERN_SERVE_PASSWORD)\n",
            "password"
        ));
    }
    let effort = if config.reasoning_effort.trim().is_empty() {
        "-"
    } else {
        &config.reasoning_effort
    };
    out.push_str(&format!(
        "  {:<11} {} · effort {} · permission {}\n",
        "model", config.model, effort, config.permission_mode
    ));
    if !session_id.is_empty() {
        out.push_str(&format!("  {:<11} {session_id}\n", "session"));
    }
    out.push_str("press Ctrl+C to stop\n");
    out
}

/// A prepared server that has not started serving yet.
pub struct PreparedServe {
    /// The web server.
    pub server: Server,
    /// Bound listener (already reflects the chosen free port).
    pub listener: TcpListener,
    /// The runtime backing the server.
    pub runtime: Runtime,
    /// Startup banner.
    pub banner: String,
    /// Actual bound port.
    pub port: u16,
}

#[derive(Default)]
struct HandlerSlot {
    event: RwLock<Option<EventHandler>>,
    subagent: RwLock<Option<tern_subagent::EventSink>>,
    approve: RwLock<Option<ApprovalHandler>>,
    ask: RwLock<Option<Arc<dyn AskUser>>>,
}

impl HandlerSlot {
    fn event_handler(self: &Arc<Self>) -> EventHandler {
        let slot = self.clone();
        Arc::new(move |event| {
            let handler = slot.event.read().ok().and_then(|handler| handler.clone());
            if let Some(handler) = handler {
                handler(event);
            }
        })
    }

    fn subagent_event_handler(self: &Arc<Self>) -> tern_subagent::EventSink {
        let slot = self.clone();
        Arc::new(move |event| {
            let handler = slot
                .subagent
                .read()
                .ok()
                .and_then(|handler| handler.clone());
            if let Some(handler) = handler {
                handler(event);
            }
        })
    }

    fn approval_handler(self: &Arc<Self>) -> ApprovalHandler {
        let slot = self.clone();
        Arc::new(move |request| {
            let handler = slot.approve.read().ok().and_then(|handler| handler.clone());
            Box::pin(async move {
                match handler {
                    Some(handler) => handler(request).await,
                    None => Ok(false),
                }
            })
        })
    }

    fn ask_user(self: &Arc<Self>) -> Arc<dyn AskUser> {
        Arc::new(SlotAskUser { slot: self.clone() })
    }

    fn install(&self, server: &Server) {
        if let Ok(mut event) = self.event.write() {
            *event = Some(server.event_handler());
        }
        if let Ok(mut subagent) = self.subagent.write() {
            *subagent = Some(server.subagent_event_handler());
        }
        if let Ok(mut approve) = self.approve.write() {
            *approve = Some(server.approval_handler());
        }
        if let Ok(mut ask) = self.ask.write() {
            *ask = Some(server.ask_user());
        }
    }
}

struct SlotAskUser {
    slot: Arc<HandlerSlot>,
}

#[async_trait::async_trait]
impl AskUser for SlotAskUser {
    async fn ask(&self, question: String, options: Vec<String>) -> Result<String, ToolError> {
        let handler = self
            .slot
            .ask
            .read()
            .ok()
            .and_then(|handler| handler.clone());
        match handler {
            Some(handler) => handler.ask(question, options).await,
            None => Err(ToolError::new(
                "ask_user",
                "interactive questions are not available yet",
            )),
        }
    }
}

/// Builds a server and runtime without serving.
#[allow(clippy::too_many_arguments)]
pub async fn prepare(
    args: &ServeArgs,
    env: &Env,
    flags: &FlagOverrides,
    provider: Option<Arc<dyn Provider>>,
    resume: Option<&str>,
    continue_latest: bool,
    super_yolo: bool,
    stdin_tty: bool,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> anyhow::Result<PreparedServe> {
    let host = args.effective_host();
    if host.trim().is_empty() {
        anyhow::bail!("host must not be empty");
    }
    let auth = resolve_auth(
        args,
        &host,
        std::env::var("TERN_SERVE_PASSWORD").ok().as_deref(),
    );

    let mut config = env.load_config(flags.clone())?;
    if provider.is_none() {
        // Hold the stdin lock only for the synchronous prompt, never across an
        // await: the web server owns stdout but the process may still read
        // stdin later.
        let stdin = std::io::stdin();
        let mut input = stdin.lock();
        resolve_config_api_key(
            &mut config,
            &env.config_dir,
            stdin_tty,
            &mut input,
            out,
            err,
        )?;
    }
    let provider = match provider {
        Some(provider) => provider,
        None => build_provider_with_config_dir(&config, Some(&env.config_dir)),
    };

    let bind_host = if args.local_only {
        "127.0.0.1".to_string()
    } else {
        host.clone()
    };
    let listener = TcpListener::bind((bind_host.as_str(), args.port))
        .await
        .map_err(|error| anyhow::anyhow!("listen on {bind_host}:{}: {error}", args.port))?;
    let port = listener
        .local_addr()
        .map(|addr| addr.port())
        .unwrap_or(args.port);

    let cancel = CancellationToken::new();
    let slot = Arc::new(HandlerSlot::default());
    let runtime = Runtime::build(RuntimeOptions {
        config: config.clone(),
        work_dir: env.work_dir.clone(),
        provider: provider.clone(),
        config_dir: Some(env.config_dir.clone()),
        data_dir: Some(env.data_dir.clone()),
        resume: resume.map(str::to_string),
        continue_latest,
        on_event: Some(slot.event_handler()),
        on_subagent_event: Some(slot.subagent_event_handler()),
        on_approve: Some(slot.approval_handler()),
        on_ask_user: Some(slot.ask_user()),
        cancel: Some(cancel),
        super_yolo,
        ..RuntimeOptions::new(config.clone(), env.work_dir.clone(), provider.clone())
    })
    .await?;

    let config_for_switch = env.config_dir.clone();
    let base_config = config.clone();
    let switch_agent = runtime.agent.clone();
    let switch_subagents = runtime.subagents.clone();
    let switch_session = runtime.session.clone();
    let on_configure_provider: tern_serve::ConfigureProviderFn =
        Arc::new(move |provider_name, base_url, api_key, model| {
            let provider_name = provider_name.trim().to_ascii_lowercase();
            let base_url = base_url.trim();
            let api_key = tern_config::sanitize_api_key(api_key);
            let model = model.trim();
            if !api_key.is_empty() && api_key != "local" && !is_loopback_base_url(base_url) {
                tern_config::save_api_key_for_provider(
                    &config_for_switch,
                    &provider_name,
                    &api_key,
                )
                .map_err(|error| error.to_string())?;
            }
            tern_config::save_global_provider_selection(
                &config_for_switch,
                &provider_name,
                base_url,
                model,
            )
            .map_err(|error| error.to_string())?;

            let mut switch_config = base_config.clone();
            switch_config.provider = provider_name;
            if !base_url.is_empty() {
                switch_config.base_url = base_url.to_string();
            }
            if !model.is_empty() {
                switch_config.model = model.to_string();
            }
            switch_config.api_key = api_key;
            let provider = build_provider_with_config_dir(&switch_config, Some(&config_for_switch));
            let _ = switch_session.set_provider(&switch_config.provider);
            switch_agent.set_provider(Some(provider.clone()));
            if !model.is_empty() {
                switch_agent.set_model(model);
            }
            switch_subagents.set_provider(Some(provider), &switch_config.model);
            Ok(())
        });

    let server = Server::new(tern_serve::Options {
        config: Some(config.clone()),
        permissions: Some(runtime.permissions.clone()),
        checkpoints: Some(runtime.checkpoints.clone()),
        subagents: Some(runtime.subagents.clone()),
        mcp: Some(runtime.mcp.clone()),
        todos: Some(runtime.todos.clone()),
        jobs: Some(runtime.jobs.clone()),
        lsp: Some(runtime.lsp.clone()),
        store: Some(runtime.session_store.clone()),
        provider: Some(runtime.provider.clone()),
        on_configure_provider: Some(on_configure_provider),
        version: env.version.clone(),
        work_dir: Some(env.work_dir.clone()),
        global_config_dir: Some(env.config_dir.clone()),
        password: auth.password.clone(),
        auth_enabled: auth.enabled,
        ..tern_serve::Options::default()
    });
    slot.install(&server);
    server.attach_agent(runtime.agent.clone());

    // Quiet background update check; the banner appears when it completes and
    // never delays server startup.
    {
        let server = server.clone();
        let version = env.version.clone();
        let config_dir = env.config_dir.clone();
        tokio::spawn(async move {
            if let Some(latest) = check_update_cached(&version, &config_dir).await {
                server.set_update_available(latest);
            }
        });
    }

    let banner = banner(
        &env.version,
        port,
        &host,
        &auth,
        &config,
        runtime.session.id(),
    );

    Ok(PreparedServe {
        server,
        listener,
        runtime,
        banner,
        port,
    })
}

/// Runs `tern serve`.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    args: ServeArgs,
    env: &Env,
    flags: &FlagOverrides,
    resume: Option<&str>,
    continue_latest: bool,
    super_yolo: bool,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    let stdin_tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
    let prepared = match prepare(
        &args,
        env,
        flags,
        None,
        resume,
        continue_latest,
        super_yolo,
        stdin_tty,
        out,
        err,
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(error) => {
            let _ = writeln!(err, "tern serve: {error}");
            return 1;
        }
    };
    for warning in &prepared.runtime.warnings {
        let _ = writeln!(err, "tern serve: warning: {warning}");
    }
    let _ = out.write_all(prepared.banner.as_bytes());
    let _ = out.flush();

    let PreparedServe {
        server,
        listener,
        runtime,
        ..
    } = prepared;
    let exit_code = tokio::select! {
        result = server.serve(listener) => {
            if let Err(error) = &result {
                let _ = writeln!(err, "tern serve: {error}");
            }
            serve_result_exit(result)
        }
        _ = tokio::signal::ctrl_c() => {
            let _ = writeln!(err, "tern serve: shutting down");
            0
        }
    };
    runtime.close().await;
    exit_code
}

/// Maps a serve result to the process exit code, matching `acp::run`: a
/// server error is a failure, a clean shutdown is success.
fn serve_result_exit(result: std::io::Result<()>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

/// Returns `true` when `host` only binds the loopback interface.
pub fn is_loopback_host(host: &str) -> bool {
    tern_config::is_loopback_host(host)
}

/// Exposes the default local base URL for help text and tests.
pub const LOCAL_BASE_URL: &str = DEFAULT_LOCAL_BASE_URL;

/// Reports whether the configured provider needs an API key.
pub fn config_needs_key(config: &tern_config::Config) -> bool {
    !provider_needs_no_key(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tern_provider::MockProvider;

    fn serve_args() -> ServeArgs {
        ServeArgs {
            host: "127.0.0.1".into(),
            port: 0,
            lan: false,
            local_only: false,
            password: None,
            auth: false,
            no_auth: false,
        }
    }

    #[test]
    fn serve_errors_return_a_failing_exit_code() {
        assert_eq!(serve_result_exit(Ok(())), 0);
        assert_eq!(
            serve_result_exit(Err(std::io::Error::other("bind failed"))),
            1
        );
    }

    #[test]
    fn loopback_defaults_disable_auth() {
        let auth = resolve_auth(&serve_args(), "127.0.0.1", None);
        assert!(!auth.enabled);
        assert!(!auth.generated);
        assert!(auth.password.is_empty());
    }

    #[test]
    fn non_loopback_binds_generate_a_password() {
        let auth = resolve_auth(&serve_args(), "0.0.0.0", None);
        assert!(auth.enabled);
        assert!(auth.generated);
        assert!(!auth.password.is_empty());
    }

    #[test]
    fn no_auth_disables_authentication_even_on_lan() {
        let mut args = serve_args();
        args.no_auth = true;
        let auth = resolve_auth(&args, "0.0.0.0", None);
        assert!(!auth.enabled);
    }

    #[test]
    fn env_password_enables_auth_without_generating() {
        let auth = resolve_auth(&serve_args(), "127.0.0.1", Some("hunter2"));
        assert!(auth.enabled);
        assert!(!auth.generated);
        assert_eq!(auth.password, "hunter2");
    }

    #[test]
    fn banner_never_echoes_a_user_supplied_password() {
        let config = tern_config::Config::default();
        let auth = ServeAuth {
            password: "user-supplied-secret".into(),
            enabled: true,
            generated: false,
        };
        let text = banner("test", 7433, "0.0.0.0", &auth, &config, "sess");
        assert!(!text.contains("user-supplied-secret"), "{text}");
        assert!(text.contains("configured"), "{text}");
        assert!(text.contains("sess"), "{text}");
    }

    #[test]
    fn banner_shows_a_generated_password() {
        let config = tern_config::Config::default();
        let auth = ServeAuth {
            password: "generated-secret".into(),
            enabled: true,
            generated: true,
        };
        let text = banner("test", 7433, "0.0.0.0", &auth, &config, "sess");
        assert!(text.contains("generated-secret"), "{text}");
        assert!(text.contains("generated"), "{text}");
    }

    #[tokio::test]
    async fn startup_smoke_test_serves_the_status_endpoint() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let env = Env::for_test(&work, root.path());
        let args = serve_args();
        let provider = Arc::new(MockProvider::new());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let prepared = prepare(
            &args,
            &env,
            &FlagOverrides::default(),
            Some(provider),
            None,
            false,
            false,
            false,
            &mut out,
            &mut err,
        )
        .await
        .unwrap_or_else(|error| panic!("prepare: {error}\n{}", String::from_utf8_lossy(&err)));
        let port = prepared.port;
        assert!(prepared.banner.contains("tern serve"));

        let PreparedServe {
            server,
            listener,
            runtime,
            ..
        } = prepared;
        let handle = tokio::spawn(async move { server.serve(listener).await });
        let response = reqwest::get(format!("http://127.0.0.1:{port}/api/status")).await;
        handle.abort();
        runtime.close().await;
        let response = response.expect("status request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = response.json().await.expect("status JSON");
        assert_eq!(body["model"], "deepseek-flash");
    }
}
