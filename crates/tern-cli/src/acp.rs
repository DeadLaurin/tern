//! `tern acp` — Agent Client Protocol over stdio.
//!
//! ACP hosts start this command and speak newline-delimited JSON-RPC 2.0 on
//! stdin/stdout. The runtime is built exactly like print mode, then handed to
//! [`tern_acp::Server`].

use std::sync::{Arc, RwLock};

use tern_acp::Server;
use tern_agent::{ApprovalHandler, EventHandler};
use tern_config::FlagOverrides;
use tern_provider::Provider;
use tokio_util::sync::CancellationToken;

use crate::Env;
use crate::provider_factory::{
    build_provider_with_config_dir, is_loopback_base_url, provider_needs_no_key,
};
use crate::runtime::{Runtime, RuntimeOptions, resolve_config_api_key};

#[derive(Default)]
struct HandlerSlot {
    event: RwLock<Option<EventHandler>>,
    approve: RwLock<Option<ApprovalHandler>>,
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

    fn install(&self, server: &Server) {
        if let Ok(mut event) = self.event.write() {
            *event = Some(server.event_handler());
        }
        if let Ok(mut approve) = self.approve.write() {
            *approve = Some(server.approval_handler());
        }
    }
}

/// A prepared ACP server.
pub struct PreparedAcp {
    /// The protocol server.
    pub server: Server,
    /// The runtime backing it.
    pub runtime: Runtime,
}

/// Builds the ACP server and runtime without serving.
#[allow(clippy::too_many_arguments)]
pub async fn prepare(
    env: &Env,
    flags: &FlagOverrides,
    provider: Option<Arc<dyn Provider>>,
    resume: Option<&str>,
    continue_latest: bool,
    stdin_tty: bool,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> anyhow::Result<PreparedAcp> {
    let mut config = env.load_config(flags.clone())?;
    if provider.is_none() {
        if config.api_key.trim().is_empty()
            && provider_needs_no_key(&config)
            && is_loopback_base_url(&config.base_url)
        {
            config.api_key = "local".to_string();
        }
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
    // Capture the active provider and its priced model catalog before the
    // config is moved into the runtime, so ACP hosts can advertise every
    // model and attribute `session/stats` to the right provider.
    let provider_name = config.provider.clone();
    let priced_models = config.pricing.keys().cloned().collect::<Vec<_>>();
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
        on_approve: Some(slot.approval_handler()),
        cancel: Some(CancellationToken::new()),
        ..RuntimeOptions::new(config, env.work_dir.clone(), provider)
    })
    .await?;

    let subagents_for_mode = runtime.subagents.clone();
    let server = Server::new(
        tern_acp::Options::new()
            .with_version(env.version.clone())
            .with_work_dir(env.work_dir.clone())
            .with_permissions(runtime.permissions.clone())
            .with_session(runtime.session.clone())
            .with_session_store(runtime.session_store.clone())
            .with_provider(runtime.provider.clone())
            .with_provider_name(provider_name)
            .with_priced_models(priced_models)
            .with_on_permission_change(Arc::new(move |engine| {
                subagents_for_mode.set_permission(Some(engine.clone()));
            })),
    );
    slot.install(&server);
    server.attach_agent(runtime.agent.clone());

    Ok(PreparedAcp { server, runtime })
}

/// Runs `tern acp`.
pub async fn run(
    env: &Env,
    flags: &FlagOverrides,
    resume: Option<&str>,
    continue_latest: bool,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    let stdin_tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
    let prepared = match prepare(
        env,
        flags,
        None,
        resume,
        continue_latest,
        stdin_tty,
        out,
        err,
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(error) => {
            let _ = writeln!(err, "tern acp: {error}");
            return 1;
        }
    };
    for warning in &prepared.runtime.warnings {
        let _ = writeln!(err, "tern: warning: {warning}");
    }

    let PreparedAcp { server, runtime } = prepared;
    let cancel = runtime.cancel.clone();
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let result = tokio::select! {
        result = server.serve(cancel.clone(), stdin, tokio::io::stdout()) => result,
        _ = tokio::signal::ctrl_c() => {
            cancel.cancel();
            let _ = writeln!(err, "tern acp: shutting down");
            Ok(())
        }
    };
    runtime.close().await;
    match result {
        Ok(()) => 0,
        Err(error) => {
            let _ = writeln!(err, "tern acp: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tern_provider::MockProvider;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn initialize_handshake_succeeds_over_stdio() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let env = Env::for_test(&work, root.path());
        let provider = Arc::new(MockProvider::new());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let prepared = prepare(
            &env,
            &FlagOverrides::default(),
            Some(provider),
            None,
            false,
            false,
            &mut out,
            &mut err,
        )
        .await
        .unwrap_or_else(|error| panic!("prepare: {error}"));

        let PreparedAcp { server, runtime } = prepared;
        let (client, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let cancel = CancellationToken::new();
        let task = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                server
                    .serve(cancel, BufReader::new(server_read), server_write)
                    .await
            }
        });

        let (client_read, mut client_write) = tokio::io::split(client);
        client_write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
            .await
            .unwrap();
        let mut lines = BufReader::new(client_read).lines();
        let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .expect("initialize timed out")
            .expect("read line")
            .expect("line present");
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["id"], 1);
        assert!(value["result"]["protocolVersion"].is_number(), "{line}");

        cancel.cancel();
        let _ = task.await;
        runtime.close().await;
    }
}
