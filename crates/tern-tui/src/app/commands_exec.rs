use super::*;

impl App {
    /// Refreshes the shell jobs shown in the inspector from the job manager.
    pub fn refresh_jobs(&mut self) {
        let Some(manager) = self.job_manager.clone() else {
            return;
        };
        let snapshots = manager.list_snapshots();
        self.sidebar.jobs = snapshots
            .into_iter()
            .map(|snapshot| crate::sidebar::JobRow {
                id: snapshot.id,
                command: snapshot.command,
                status: snapshot.status.as_str().to_string(),
                elapsed_secs: snapshot.duration.as_secs(),
                output_tail: output_tail(&snapshot.output, 2000),
            })
            .collect();
    }

    /// Opens a scrollable detail card for one background shell job.
    pub fn open_job_modal(&mut self, id: &str) {
        let Some(job) = self.sidebar.jobs.iter().find(|job| job.id == id).cloned() else {
            self.error(format!("No background job {id}."));
            return;
        };
        let mut lines = vec![
            format!("Job       {}", job.id),
            format!("Command   {}", job.command),
            format!("Status    {}", job.status),
            format!("Elapsed   {}", compact_duration_secs(job.elapsed_secs)),
            String::new(),
            "Output".to_string(),
        ];
        if job.output_tail.trim().is_empty() {
            lines.push("(no output captured yet)".to_string());
        } else {
            lines.extend(job.output_tail.lines().map(str::to_string));
        }
        self.modal = Some(Modal::Diff(TextModal::new(
            format!("Shell job · {}", job.id),
            lines,
            "↑↓ scroll · esc close",
        )));
    }

    // ------------------------------------------------------------------
    // Image attachments
    // ------------------------------------------------------------------

    /// Dispatches a slash command line.
    pub fn handle_slash(&mut self, line: &str) {
        match commands::parse(line, &self.opts.commands) {
            Ok(Parsed::Builtin(command)) => self.dispatch_command(command),
            Ok(Parsed::Custom { expanded, .. }) => self.submit_text(expanded),
            Ok(Parsed::Unknown { name }) => {
                self.error(format!(
                    "Unknown command /{name}. Type /help for available commands."
                ));
            }
            Err(error) => self.error(error.to_string()),
        }
    }

    /// Executes one parsed built-in command.
    pub fn dispatch_command(&mut self, command: Command) {
        let args = command.args().trim().to_string();
        match command {
            Command::Help => {
                let modal = crate::panels::HelpModal::new(&self.opts.commands);
                self.modal = Some(Modal::Help(modal));
            }
            Command::Accounts => self.open_accounts(),
            Command::Model(_) => {
                if args.eq_ignore_ascii_case("free") {
                    self.open_model_picker();
                    if let Some(Modal::Model(modal)) = &mut self.modal {
                        modal.free_only = true;
                        modal.rebuild(None);
                    }
                } else if args.is_empty() {
                    self.open_model_picker();
                } else {
                    let name = args
                        .split_whitespace()
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    self.apply_model(&name);
                    self.info(format!("Model set to {name}."));
                }
            }
            Command::Provider | Command::Setup => self.open_setup(false),
            Command::Logout(_) => {
                let provider = if args.trim().is_empty() {
                    self.effective_provider()
                } else {
                    args.trim().to_ascii_lowercase()
                };
                self.logout_provider(&provider);
            }
            Command::Effort(_) => {
                if args.is_empty() {
                    self.open_model_picker();
                    return;
                }
                let level = args.to_ascii_lowercase();
                if !crate::panels::REASONING_EFFORTS.contains(&level.as_str()) {
                    self.error("effort: expected one of none, low, high, max");
                    return;
                }
                self.apply_effort(&level);
                self.info(format!("Reasoning effort set to {level}."));
            }
            Command::SuperYolo => self.toggle_super_yolo(),
            Command::Attach(_) => {
                if args.eq_ignore_ascii_case("clear") || args.eq_ignore_ascii_case("none") {
                    self.clear_attachments();
                } else if args.is_empty() {
                    if self.attachments.is_empty() {
                        self.info("No images attached. Usage: /attach <path> or /attach clear");
                    } else {
                        let names: Vec<String> = self
                            .attachments
                            .iter()
                            .map(|(name, _)| name.clone())
                            .collect();
                        self.info(format!(
                            "Attached {} image(s): {} · /attach clear removes them",
                            names.len(),
                            names.join(", ")
                        ));
                    }
                } else if self.attach_image(&args) {
                    self.info(format!(
                        "Attached {args} · sent with the next prompt ({})",
                        self.attachments.len()
                    ));
                }
            }
            Command::Diff(_) => self.open_diff(&args),
            Command::Jobs(_) => self.handle_jobs(&args),
            Command::Memory(_) => self.handle_memory(&args),
            Command::Mode(_) => {
                if args.is_empty() {
                    self.info("Usage: /mode <ask|auto-edit|yolo|plan>");
                    return;
                }
                match tern_permission::Mode::parse(&args) {
                    Ok(mode) => {
                        self.apply_permission_mode(mode.as_str());
                        self.info(format!("Permission mode set to {}.", mode.as_str()));
                    }
                    Err(_) => self.error("Usage: /mode <ask|auto-edit|yolo|plan>"),
                }
            }
            Command::Yolo => self.toggle_yolo(),
            Command::Plan => self.toggle_plan(),
            Command::Clear => {
                self.entries.clear();
                self.transcript_cache.borrow_mut().clear();
                self.transcript_scroll = 0;
                self.info("Cleared the transcript view. Session history on disk is unchanged.");
            }
            Command::Compact(_) => {
                if self.running {
                    self.error("Cannot compact while a turn is running. Press Ctrl+C first.");
                    return;
                }
                if let (Some(agent), Some(runtime)) = (self.agent.clone(), self.runtime.clone()) {
                    let sender = self.sender.clone();
                    let instructions = args.clone();
                    runtime.spawn(async move {
                        match agent.compact(instructions).await {
                            Ok(result) => {
                                let _ = sender.send(AppMsg::Compacted {
                                    before: result.messages_before,
                                    after: result.messages_after,
                                    summarized: result.messages_summarized,
                                    kept: result.kept_tail,
                                });
                            }
                            Err(error) => {
                                let _ = sender
                                    .send(AppMsg::Error(format!("compaction failed: {error}")));
                            }
                        }
                    });
                    self.info("Compacting context…");
                } else {
                    self.info("Compaction needs a live provider and runtime.");
                }
            }
            Command::Sessions(_) => self.open_sessions(&args),
            Command::Fork(_) => {
                let id = self.opts.session_id.clone();
                self.fork_session(&id, &args);
            }
            Command::Name(_) => {
                if args.is_empty() {
                    self.error("Usage: /name <name>");
                    return;
                }
                let id = self.opts.session_id.clone();
                self.rename_session(&id, &args);
            }
            Command::Rewind(_) => {
                if args.is_empty() {
                    self.open_rewind();
                } else if let Ok(turn) = args.parse::<i64>() {
                    self.perform_rewind(turn);
                } else {
                    self.error("rewind: turn must be an integer");
                }
            }
            Command::Export(_) => self.export_session(&args),
            Command::Git(_) => {
                if args == "status" {
                    if let Some(git) = &self.sidebar.git {
                        let mut text = format!("Branch: {}", git.branch);
                        if git.files.is_empty() {
                            text.push_str("\nWorking tree clean.");
                        } else {
                            for file in &git.files {
                                text.push_str(&format!(
                                    "\n  {} {} (+{} -{})",
                                    file.status, file.path, file.added, file.removed
                                ));
                            }
                        }
                        self.info(text);
                    } else {
                        self.info("Not inside a git repository.");
                    }
                } else {
                    self.open_git_picker(None);
                }
            }
            Command::Agents(_) => {
                if args.is_empty() {
                    self.open_agents();
                } else if self.agents.iter().any(|agent| agent.id == args) {
                    self.open_agent_tab(&args);
                } else {
                    self.error(format!("No sub-agent {args}."));
                }
            }
            Command::Mcp => {
                let modal = McpModal::new(self.opts.mcp_servers.clone());
                self.modal = Some(Modal::Mcp(modal));
            }
            Command::Skills(_) => {
                if args.is_empty() {
                    let modal = SkillsModal::new(self.opts.skills.clone());
                    self.modal = Some(Modal::Skills(modal));
                } else {
                    self.load_skill(&args);
                }
            }
            Command::Queue(_) => match args.to_ascii_lowercase().as_str() {
                "" => self.show_queue(),
                "clear" => {
                    let count = self.queued.len();
                    self.queued.clear();
                    self.hold_queue = false;
                    self.info(if count == 0 {
                        "Queue is already empty.".to_string()
                    } else {
                        format!("Cleared {count} queued message(s).")
                    });
                }
                "run" => {
                    if self.running {
                        self.info(format!(
                            "{} queued · waiting for the current turn to finish.",
                            self.queued.len()
                        ));
                    } else if self.queued.is_empty() {
                        self.info("Queue is empty.");
                    } else {
                        self.hold_queue = false;
                        self.advance_queue();
                    }
                }
                _ => {
                    let text = args.trim().to_string();
                    if self.running {
                        self.queued.push_back(QueuedMessage::new(text));
                        self.info(format!(
                            "Queued message ({}). Press ^S to steer now.",
                            self.queued.len()
                        ));
                        self.status = format!("{} queued", self.queued.len());
                    } else {
                        self.record_history(&text);
                        self.start_turn(text);
                    }
                }
            },
            Command::Cost => self.info(self.cost_text()),
            Command::Context => self.info(self.context_text()),
            Command::Stats => {
                let data = self.stats_data();
                self.modal = Some(Modal::Stats(Box::new(StatsModal::new(data))));
                self.status = "Stats dashboard".to_string();
            }
            Command::Config => self.info(self.config_text()),
            Command::Tools(_) => {
                let arg = args.to_ascii_lowercase();
                match arg.as_str() {
                    "" => self.tools = self.tools.next(),
                    "hide" | "hidden" | "off" => self.tools = ToolsMode::Hidden,
                    "expand" | "expanded" | "full" => self.tools = ToolsMode::Expanded,
                    "compact" | "show" | "on" => self.tools = ToolsMode::Compact,
                    _ => {
                        self.error("Usage: /tools [compact|expanded|hidden]");
                        return;
                    }
                }
                self.status = format!("Tools {}", self.tools.label());
            }
            Command::Theme(_) => {
                let base = match args.to_ascii_lowercase().as_str() {
                    "" => self.theme_base.toggle(),
                    "dark" => ThemeBase::Dark,
                    "light" => ThemeBase::Light,
                    _ => {
                        self.error("Usage: /theme [dark|light]");
                        return;
                    }
                };
                let theme = self.opts.theme.clone();
                self.set_theme(base, theme.as_ref());
                self.info(format!("Theme set to {}.", base.as_str()));
            }
            Command::Steps(_) => {
                if args.is_empty() {
                    self.info(format!(
                        "Current max steps per turn: {} (usage: /steps <number>)",
                        self.config.max_steps
                    ));
                    return;
                }
                match args.parse::<i64>() {
                    Ok(steps) if (1..=10_000).contains(&steps) => {
                        self.config.max_steps = steps;
                        self.opts.config.max_steps = steps;
                        self.info(format!("Max steps per turn set to {steps}."));
                    }
                    _ => self.error("Usage: /steps <1..10000>"),
                }
            }
            Command::Steer(_) => {
                if args.is_empty() {
                    self.handle_steer_key();
                    return;
                }
                if self.running {
                    self.steer_text(&args);
                } else {
                    self.record_history(&args);
                    self.start_turn(args);
                }
            }
            Command::Copy => self.copy_last_response(),
            Command::Undo => {
                if let Some(checkpoints) = &self.checkpoints {
                    match checkpoints.undo() {
                        Ok(result) => self.info(format!(
                            "Undid the latest turn: {} restored, {} deleted.",
                            result.restored.len(),
                            result.deleted.len()
                        )),
                        Err(error) => self.error(format!("undo failed: {error}")),
                    }
                } else {
                    self.error("Checkpoints are not enabled for this session.");
                }
            }
            Command::Balance => self.refresh_balance(true),
            Command::GitHub(_) => self.handle_github(&args),
            Command::Cloudflare(_) => self.handle_cloudflare(&args),
            Command::Changelog => self.open_changelog(),
            Command::Version => {
                self.info(format!("tern {}", self.opts.version));
            }
            Command::Plugins => self.open_plugins(),
            Command::Mouse => {
                self.mouse_disabled = !self.mouse_disabled;
                self.status = if self.mouse_disabled {
                    "Mouse capture off — native terminal selection active (/mouse)".to_string()
                } else {
                    "Mouse capture on".to_string()
                };
            }
            Command::Quit => self.should_quit = true,
        }
    }

    // ------------------------------------------------------------------
    // Model, effort, permission, theme
    // ------------------------------------------------------------------

    /// Normalized active provider identifier (defaults to `"deepseek"`).
    pub(crate) fn effective_provider(&self) -> String {
        let raw = self.config.provider.trim();
        if !raw.is_empty() {
            return raw.to_ascii_lowercase();
        }
        let inferred = tern_config::infer_provider_from_base_url(&self.config.base_url);
        if inferred.is_empty() {
            "deepseek".to_string()
        } else {
            inferred.to_string()
        }
    }

    /// Converts a provider [`tern_provider::RemoteModel`] into a TUI [`ModelChoice`].
    fn remote_model_to_choice(model: tern_provider::RemoteModel, remote: bool) -> ModelChoice {
        let label = if model.name.trim().is_empty() {
            model.id.clone()
        } else {
            model.name
        };
        ModelChoice {
            name: model.id,
            label,
            context: model.context_length,
            prompt_per_m: model.prompt_per_m,
            output_per_m: model.output_per_m,
            is_free: model.is_free,
            remote,
        }
    }

    /// Builds the immediate model catalog for the currently active provider.
    pub(crate) fn models_for_current_provider(&self) -> Vec<ModelChoice> {
        let provider = self.effective_provider();
        let mut seen = std::collections::BTreeSet::new();
        let mut models = Vec::new();

        if provider == "deepseek" {
            for (name, pricing) in &self.config.pricing {
                if seen.insert(name.clone()) {
                    models.push(ModelChoice {
                        name: name.clone(),
                        label: name.clone(),
                        context: usize::try_from(pricing.context_window).unwrap_or(0),
                        prompt_per_m: pricing.off_peak_cache_miss_per_m,
                        output_per_m: pricing.off_peak_output_per_m,
                        is_free: false,
                        remote: false,
                    });
                }
            }
        }

        for remote in tern_provider::fallback_models_for_provider(&provider) {
            if seen.insert(remote.id.clone()) {
                models.push(Self::remote_model_to_choice(remote, false));
            }
        }

        let current = self.config.model.trim();
        if !current.is_empty() && seen.insert(current.to_string()) {
            let caps = tern_provider::default_model_capabilities(current);
            models.push(ModelChoice {
                name: current.to_string(),
                label: current.to_string(),
                context: caps.context_window,
                is_free: current.to_ascii_lowercase().ends_with(":free"),
                ..ModelChoice::default()
            });
        }
        models
    }

    /// Resets the model list to the active provider's curated models and spawns
    /// a background `GET /models` fetch for OpenAI-compatible HTTP endpoints.
    pub(crate) fn refresh_models_for_provider(&mut self) {
        let provider = self.effective_provider();
        let fallback = self.models_for_current_provider();
        self.opts.models = fallback.clone();
        self.models_provider = provider.clone();

        let Some(runtime) = self.runtime.clone() else {
            return;
        };
        if matches!(provider.as_str(), "claude" | "anthropic") {
            return;
        }
        let is_local = matches!(provider.as_str(), "ollama" | "lmstudio")
            || self.config.base_url.contains("localhost")
            || self.config.base_url.contains("127.0.0.1");
        if self.config.api_key.trim().is_empty() && !is_local {
            return;
        }
        let key = if self.config.api_key.trim().is_empty() {
            "local"
        } else {
            self.config.api_key.as_str()
        };
        let extra_headers = tern_config::lookup_provider(&provider)
            .map(|preset| preset.extra_headers_map())
            .unwrap_or_default();
        let client = tern_provider::DeepSeekClient::new_openai_compat(
            &provider,
            &self.config.base_url,
            key,
            extra_headers,
        );
        let current_model = self.config.model.clone();
        let sender = self.sender.clone();
        runtime.spawn(async move {
            let fetched =
                tokio::time::timeout(Duration::from_secs(8), tern_provider::fetch_models(&client))
                    .await;
            let Ok(Ok(remote)) = fetched else {
                return;
            };
            if remote.is_empty() {
                return;
            }
            let mut seen = std::collections::BTreeSet::new();
            let mut merged = Vec::with_capacity(remote.len() + fallback.len());
            for model in remote {
                if seen.insert(model.id.clone()) {
                    merged.push(Self::remote_model_to_choice(model, true));
                }
            }
            for model in fallback {
                if seen.insert(model.name.clone()) {
                    merged.push(model);
                }
            }
            let current = current_model.trim();
            if !current.is_empty() && seen.insert(current.to_string()) {
                let caps = tern_provider::default_model_capabilities(current);
                merged.push(ModelChoice {
                    name: current.to_string(),
                    label: current.to_string(),
                    context: caps.context_window,
                    is_free: current.to_ascii_lowercase().ends_with(":free"),
                    ..ModelChoice::default()
                });
            }
            let _ = sender.send(AppMsg::ProviderModels {
                provider,
                models: merged,
            });
        });
    }

    /// Opens the model picker.
    pub fn open_model_picker(&mut self) {
        self.open_model_picker_with_origin(false);
    }

    pub(crate) fn open_model_picker_with_origin(&mut self, from_setup: bool) {
        let provider = self.effective_provider();
        if self.opts.models.is_empty() || !self.models_provider.eq_ignore_ascii_case(&provider) {
            self.refresh_models_for_provider();
        }
        let mut modal = crate::panels::ModelModal::new(
            self.opts.models.clone(),
            &self.config.model,
            &self.config.reasoning_effort,
            &provider,
        );
        modal.from_setup = from_setup;
        if provider == "openrouter" {
            modal.sort = crate::panels::ModelSort::Free;
            modal.rebuild(Some(self.config.model.clone()));
        }
        self.modal = Some(Modal::Model(modal));
        self.status = format!("Choose model for {provider} and reasoning effort");
    }

    pub(crate) fn apply_model(&mut self, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        self.config.model = name.to_string();
        self.opts.config.model = name.to_string();
        self.sidebar.model = name.to_string();
        if let Some(pricing) = self.config.pricing.get(name)
            && pricing.context_window > 0
        {
            self.sidebar.context_window = pricing.context_window as usize;
        } else if let Some(choice) = self.opts.models.iter().find(|m| m.name == name)
            && choice.context > 0
        {
            self.sidebar.context_window = choice.context;
        } else {
            let caps = tern_provider::default_model_capabilities(name);
            if caps.context_window > 0 {
                self.sidebar.context_window = caps.context_window;
            }
        }
        if let Some(config_dir) = self.opts.config_dir.as_deref() {
            let _ = tern_config::save_global_provider_selection(
                config_dir,
                &self.effective_provider(),
                &self.config.base_url,
                name,
            );
        }
        if let Some(hook) = &self.on_model {
            hook(name);
        }
    }

    pub(crate) fn apply_effort(&mut self, effort: &str) {
        let effort = effort.trim();
        if effort.is_empty() {
            return;
        }
        self.config.reasoning_effort = effort.to_string();
        self.opts.config.reasoning_effort = effort.to_string();
        self.sidebar.effort = effort.to_string();
        if let Some(hook) = &self.on_effort {
            hook(effort);
        }
    }

    pub(crate) fn cycle_effort(&mut self, delta: isize) {
        let efforts = crate::panels::REASONING_EFFORTS;
        let current = efforts
            .iter()
            .position(|effort| *effort == self.config.reasoning_effort)
            .unwrap_or(2) as isize;
        let next = (current + delta).rem_euclid(efforts.len() as isize) as usize;
        self.apply_effort(efforts[next]);
        self.status = format!("Reasoning effort: {}", efforts[next]);
    }

    pub(crate) fn apply_permission_mode(&mut self, mode: &str) {
        self.config.permission_mode = mode.to_string();
        self.opts.config.permission_mode = mode.to_string();
        self.sidebar.mode = mode.to_string();
        if mode != "yolo" && self.super_yolo {
            self.set_super_yolo(false);
        }
        if let Some(hook) = &self.on_permission {
            hook(mode);
        }
        if mode == "yolo" {
            self.approve_all_pending(ApprovalDecision::Allow, "Auto-approved (YOLO)");
        }
    }

    pub(crate) fn toggle_yolo(&mut self) {
        if self.config.permission_mode == "yolo" {
            let target = self
                .previous_mode
                .take()
                .filter(|mode| mode != "yolo")
                .unwrap_or_else(|| "ask".to_string());
            self.apply_permission_mode(&target);
            self.info(format!("YOLO mode disabled: permission mode is {target}."));
        } else {
            self.previous_mode = Some(self.config.permission_mode.clone());
            self.apply_permission_mode("yolo");
            self.info("YOLO mode enabled: every tool call is allowed without prompting.");
        }
    }

    pub(crate) fn toggle_super_yolo(&mut self) {
        if self.super_yolo {
            self.set_super_yolo(false);
            let target = self
                .previous_mode
                .take()
                .filter(|mode| mode != "yolo")
                .unwrap_or_else(|| "ask".to_string());
            self.apply_permission_mode(&target);
            self.info("SUPER YOLO disabled — safety guards and OS sandbox restored.");
        } else {
            self.previous_mode = Some(self.config.permission_mode.clone());
            self.apply_permission_mode("yolo");
            self.set_super_yolo(true);
            self.info("⚠ SUPER YOLO enabled — OS sandbox and default safety guards disabled.");
        }
    }

    pub(crate) fn set_super_yolo(&mut self, enabled: bool) {
        if self.super_yolo == enabled {
            return;
        }
        self.super_yolo = enabled;
        if let Some(hook) = &self.on_super_yolo {
            hook(enabled);
        }
        self.status = if enabled {
            "SUPER YOLO enabled".to_string()
        } else {
            "Super YOLO disabled".to_string()
        };
    }

    pub(crate) fn toggle_plan(&mut self) {
        if self.config.permission_mode == "plan" {
            self.apply_permission_mode("ask");
            self.info("Plan mode disabled: permission mode is ask.");
        } else {
            self.previous_mode = Some(self.config.permission_mode.clone());
            self.apply_permission_mode("plan");
            self.info("Plan mode enabled: writes and mutating commands are denied.");
        }
    }

    // ------------------------------------------------------------------
    // Modals
    // ------------------------------------------------------------------

    pub(crate) fn open_setup(&mut self, first_run: bool) {
        self.open_setup_with_notice(first_run, None, None);
    }

    pub(crate) fn open_setup_with_notice(
        &mut self,
        first_run: bool,
        focus_provider: Option<&str>,
        notice: Option<String>,
    ) {
        let mut options = provider_options(self.opts.config_dir.as_deref());
        for option in &mut options {
            if self
                .logged_out_providers
                .contains(&option.name.to_ascii_lowercase())
            {
                option.has_saved_key = false;
            }
        }
        let target = focus_provider.unwrap_or(&self.config.provider);
        let mut modal = SetupModal::new(first_run, options, target);
        if let Some(notice) = notice {
            modal.set_notice(notice);
        }
        self.modal = Some(Modal::Setup(modal));
        self.status = if first_run {
            "Welcome to tern — choose a provider".to_string()
        } else {
            "Choose AI provider".to_string()
        };
    }

    pub(crate) fn apply_setup(&mut self, result: SetupResult) {
        self.logged_out_providers
            .remove(&result.provider.trim().to_ascii_lowercase());
        let is_local = result.api_key == "local"
            || matches!(
                result.provider.trim().to_ascii_lowercase().as_str(),
                "ollama" | "lmstudio"
            );

        self.config.provider = result.provider.clone();
        self.config.base_url = result.base_url.clone();
        self.config.model = result.model.clone();
        if is_local {
            self.config.api_key = "local".to_string();
        } else if !result.api_key.is_empty() {
            self.config.api_key = result.api_key.clone();
        } else if let Some(config_dir) = self.opts.config_dir.as_deref() {
            self.config.api_key =
                tern_config::load_api_key_for_provider(config_dir, &result.provider)
                    .unwrap_or_default();
        } else {
            self.config.api_key.clear();
        }
        self.opts.config = self.config.clone();
        self.sidebar.provider = result.provider.clone();
        self.sidebar.model = result.model.clone();
        let caps = tern_provider::default_model_capabilities(&result.model);
        if caps.context_window > 0 {
            self.sidebar.context_window = caps.context_window;
        }
        self.needs_setup = false;
        self.opts.needs_setup = false;
        self.modal = None;
        if let Some(agent) = &self.agent {
            agent.set_model(&result.model);
            agent.set_reasoning_effort(&self.config.reasoning_effort);
            if let Some(provider) =
                crate::build_provider_with_config_dir(&self.config, self.opts.config_dir.as_deref())
            {
                agent.set_provider(Some(provider));
            }
        }
        if let Some(callback) = &self.opts.on_setup
            && let Err(error) = callback(result.clone())
        {
            self.error(error);
            return;
        }
        self.refresh_models_for_provider();
        self.info(format!(
            "Configured {} · {}.",
            result.provider, result.model
        ));
        if !result.provider.eq_ignore_ascii_case("custom") {
            self.open_model_picker_with_origin(true);
        }
    }

    // ------------------------------------------------------------------
    // Accounts and logout
    // ------------------------------------------------------------------

    /// `/accounts`: open the interactive multi-account manager.
    pub(crate) fn open_accounts(&mut self) {
        self.open_accounts_for(None, None);
    }

    pub(crate) fn open_accounts_for(
        &mut self,
        focus_provider: Option<&str>,
        notice: Option<String>,
    ) {
        let provider = focus_provider
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(|name| name.to_ascii_lowercase())
            .unwrap_or_else(|| self.effective_provider());
        let mut rows = Vec::new();
        let mut auto_failover = true;
        if let Some(dir) = self.opts.config_dir.as_deref() {
            match tern_config::load_account_store(dir) {
                Ok(store) => {
                    rows = account_rows(&store);
                    auto_failover = store.is_auto_failover(&provider);
                }
                Err(error) => self.error(format!("accounts: {error}")),
            }
        }
        let mut modal = AccountsModal::new(rows, &provider, auto_failover);
        if let Some(notice) = notice {
            modal.set_notice(notice);
        }
        self.modal = Some(Modal::Accounts(modal));
        self.status = "Accounts".to_string();
    }

    /// Applies one [`AccountsAction`] and refreshes the modal.
    pub(crate) fn handle_accounts_action(&mut self, action: AccountsAction) {
        match action {
            AccountsAction::None => {}
            AccountsAction::Close => {
                self.modal = None;
                self.status = "Ready".to_string();
            }
            AccountsAction::Select { provider, id } => self.select_account(&provider, &id),
            AccountsAction::Add {
                provider,
                label,
                api_key,
            } => self.add_account(&provider, &label, &api_key),
            AccountsAction::Logout { provider, id } => self.logout_account(&provider, &id),
            AccountsAction::ToggleFailover { provider } => self.toggle_account_failover(&provider),
            AccountsAction::ClearCooldown { provider, id } => {
                self.clear_account_cooldown(&provider, &id);
            }
            AccountsAction::Delete { provider, id } => self.delete_account(&provider, &id),
        }
    }

    /// Rebuilds the live provider so account/failover changes take effect now.
    pub(crate) fn rebuild_live_provider(&mut self) {
        let Some(agent) = &self.agent else {
            return;
        };
        agent.set_model(&self.config.model);
        match crate::build_provider_with_config_dir(&self.config, self.opts.config_dir.as_deref()) {
            Some(provider) => agent.set_provider(Some(provider)),
            None => agent.set_provider(None),
        }
    }

    pub(crate) fn add_account(&mut self, provider: &str, label: &str, api_key: &str) {
        let Some(dir) = self.opts.config_dir.clone() else {
            self.error("Accounts need a global config directory.");
            return;
        };
        let provider = provider.trim().to_ascii_lowercase();
        let label = label.trim();
        let label = if label.is_empty() { &provider } else { label };
        let id = tern_config::slugify_account_id(label);
        let key = if api_key.trim().is_empty() {
            tern_config::load_api_key_for_provider(&dir, &provider).unwrap_or_default()
        } else {
            api_key.trim().to_string()
        };
        let account = tern_config::ProviderAccount {
            id: id.clone(),
            provider: provider.clone(),
            label: label.to_string(),
            api_key: key,
            enabled: true,
            ..tern_config::ProviderAccount::default()
        };
        let mut notice = None;
        match tern_config::upsert_account(&dir, account) {
            Ok(_) => {
                let msg = format!("Added {provider} account {label}.");
                self.info(msg.clone());
                notice = Some(msg);
            }
            Err(error) => self.error(format!("accounts: {error}")),
        }
        self.rebuild_live_provider();
        self.open_accounts_for(Some(&provider), notice);
    }

    pub(crate) fn select_account(&mut self, provider: &str, id: &str) {
        let provider = provider.trim().to_ascii_lowercase();
        let Some(dir) = self.opts.config_dir.clone() else {
            self.error("Accounts need a global config directory.");
            return;
        };
        if let Err(error) = tern_config::set_active_account(&dir, &provider, id) {
            self.error(format!("accounts: {error}"));
            return;
        }
        let store = tern_config::load_account_store(&dir).unwrap_or_default();
        let account = store
            .accounts_for(&provider)
            .into_iter()
            .find(|account| account.id == id)
            .cloned()
            .unwrap_or_default();
        let changed = !provider.eq_ignore_ascii_case(&self.config.provider);
        self.config.provider = provider.clone();
        if !account.api_key.trim().is_empty() {
            self.config.api_key = account.api_key.clone();
        } else {
            self.config.api_key =
                tern_config::load_api_key_for_provider(&dir, &provider).unwrap_or_default();
        }
        if !account.base_url.trim().is_empty() {
            self.config.base_url = account.base_url.clone();
        }
        self.opts.config = self.config.clone();
        self.sidebar.provider = provider.clone();
        self.needs_setup = false;
        self.opts.needs_setup = false;
        self.rebuild_live_provider();
        if changed {
            self.refresh_models_for_provider();
        }
        self.info(format!("Activated {provider} account {id}."));
        self.open_accounts();
    }

    pub(crate) fn toggle_account_failover(&mut self, provider: &str) {
        let Some(dir) = self.opts.config_dir.clone() else {
            self.error("Accounts need a global config directory.");
            return;
        };
        let store = tern_config::load_account_store(&dir).unwrap_or_default();
        let enabled = !store.is_auto_failover(provider);
        match tern_config::set_auto_failover(&dir, provider, enabled) {
            Ok(_) => self.info(format!(
                "Auto-failover {} for {}.",
                if enabled { "enabled" } else { "disabled" },
                provider
            )),
            Err(error) => self.error(format!("accounts: {error}")),
        }
        self.rebuild_live_provider();
        self.open_accounts();
    }

    pub(crate) fn clear_account_cooldown(&mut self, provider: &str, id: &str) {
        let Some(dir) = self.opts.config_dir.clone() else {
            self.error("Accounts need a global config directory.");
            return;
        };
        match tern_config::clear_account_cooldown(&dir, provider, id) {
            Ok(_) => self.info(format!("Reset cooldown for {provider} account {id}.")),
            Err(error) => self.error(format!("accounts: {error}")),
        }
        self.rebuild_live_provider();
        self.open_accounts();
    }

    pub(crate) fn delete_account(&mut self, provider: &str, id: &str) {
        let Some(dir) = self.opts.config_dir.clone() else {
            self.error("Accounts need a global config directory.");
            return;
        };
        match tern_config::remove_account(&dir, provider, id) {
            Ok(true) => self.info(format!("Deleted {provider} account {id}.")),
            Ok(false) => self.info(format!("No {provider} account {id}.")),
            Err(error) => self.error(format!("accounts: {error}")),
        }
        self.rebuild_live_provider();
        self.open_accounts();
    }

    fn logout_account(&mut self, provider: &str, id: &str) {
        let Some(dir) = self.opts.config_dir.clone() else {
            self.error("Accounts need a global config directory.");
            return;
        };
        let store = tern_config::load_account_store(&dir).unwrap_or_default();
        let Some(account) = store
            .accounts_for(provider)
            .into_iter()
            .find(|account| account.id == id)
            .cloned()
        else {
            self.error(format!("No {provider} account {id}."));
            return;
        };
        let had_other_accounts = store.accounts_for(provider).len() > 1;
        let mut cleared = account;
        cleared.api_key.clear();
        if let Err(error) = tern_config::upsert_account(&dir, cleared) {
            self.error(format!("accounts: {error}"));
            return;
        }
        // Clearing one account must not log out every other account of the
        // same provider by deleting the provider-wide credential.
        if !had_other_accounts {
            let _ = tern_config::delete_api_key_for_provider(&dir, provider);
        }
        if provider.eq_ignore_ascii_case(&self.effective_provider()) {
            self.config.api_key.clear();
            self.opts.config = self.config.clone();
            if let Some(agent) = &self.agent {
                agent.set_provider(None);
            }
        }
        let notice = format!("Logged out of {provider} account {id}. The API key was cleared.");
        self.info(notice.clone());
        self.rebuild_live_provider();
        self.open_accounts_for(Some(provider), Some(notice));
    }

    /// `/logout [provider]`: delete credentials and reopen provider setup.
    pub(crate) fn logout_provider(&mut self, provider_name: &str) {
        let provider = provider_name.trim().to_ascii_lowercase();
        let active = provider.eq_ignore_ascii_case(&self.effective_provider());
        if provider.is_empty() {
            self.error("Usage: /logout [provider]");
            return;
        }
        self.logged_out_providers.insert(provider.clone());

        let mut removed = false;
        if let Some(dir) = self.opts.config_dir.as_deref() {
            match tern_config::delete_api_key_for_provider(dir, &provider) {
                Ok(changed) => removed = changed,
                Err(error) => {
                    self.error(format!("logout: {error}"));
                    return;
                }
            }
        }
        if active {
            self.config.api_key.clear();
            self.opts.config = self.config.clone();
            if let Some(agent) = &self.agent {
                agent.set_provider(None);
            }
        }
        let env_still_set = tern_config::lookup_provider(&provider)
            .filter(|preset| !preset.env_var.is_empty())
            .and_then(|preset| {
                std::env::var(preset.env_var)
                    .ok()
                    .filter(|val| !val.trim().is_empty())
                    .map(|_| preset.env_var)
            });
        let notice = match (removed, env_still_set) {
            (_, Some(env_var)) => format!(
                "Logged out of {provider} (note: {env_var} is still exported in your shell). Pick another provider or enter a new key."
            ),
            (true, None) => {
                format!("Logged out of {provider}. Choose another provider or enter a new key.")
            }
            (false, None) => format!(
                "Logged out of {provider} (no saved key on disk). Choose a provider to continue."
            ),
        };
        self.info(notice.clone());
        self.status = format!("Logged out {provider}");
        self.open_setup_with_notice(false, Some(&provider), Some(notice));
    }

    pub(crate) fn open_agents(&mut self) {
        let modal = crate::agents_panel::AgentsModal::new(self.agents.clone());
        self.modal = Some(Modal::Agents(modal));
        self.status = "Sub-agents".to_string();
    }

    pub(crate) fn open_sessions(&mut self, query: &str) {
        let query = query.trim();
        if let Some(term) = query.strip_prefix("search ") {
            self.search_sessions(term.trim());
            return;
        }
        let sessions = self.load_sessions();
        let mut modal = SessionsModal::new(sessions, &self.opts.session_id);
        if matches!(query.to_ascii_lowercase().as_str(), "clear" | "delete-all") {
            let deletable = modal
                .all
                .iter()
                .filter(|session| session.id != modal.active_id)
                .count();
            if deletable > 0 {
                modal.confirm_delete_all = true;
                modal.notice = Some(format!("Delete all {deletable} other session(s)? (y/n)"));
            } else {
                modal.notice = Some("No other sessions to delete.".to_string());
            }
            self.modal = Some(Modal::Sessions(modal));
            return;
        }
        if !query.is_empty() {
            modal.filter = query.to_string();
            modal.filter_active = true;
        }
        self.modal = Some(Modal::Sessions(modal));
    }

    /// `/sessions search <query>`: full-text search across stored sessions.
    pub(crate) fn search_sessions(&mut self, query: &str) {
        let Some(store) = self.session_store.clone() else {
            self.error("Session storage is not configured.");
            return;
        };
        if query.is_empty() {
            self.error("Usage: /sessions search <query>");
            return;
        }
        let work_dir = self.opts.work_dir.clone();
        match store.search(query, Some(&work_dir), 25) {
            Ok(hits) if hits.is_empty() => {
                self.info(format!("No session matches for {query:?}."));
            }
            Ok(hits) => {
                let mut lines = vec![
                    format!("Search results for {query:?} ({} session(s))", hits.len()),
                    String::new(),
                ];
                for hit in &hits {
                    let name = if hit.name.trim().is_empty() {
                        "untitled"
                    } else {
                        hit.name.trim()
                    };
                    lines.push(format!(
                        "{} · {name} · {} · {} match(es)",
                        hit.session_id, hit.role, hit.match_count
                    ));
                    if !hit.snippet.trim().is_empty() {
                        lines.push(format!("    {}", hit.snippet.trim()));
                    }
                    lines.push(String::new());
                }
                lines.push("Open one with /sessions <id>. Press esc to close.".to_string());
                self.modal = Some(Modal::Diff(TextModal::new(
                    format!("Session search · {query}"),
                    lines,
                    "↑↓ scroll · esc close",
                )));
            }
            Err(error) => self.error(format!("session search: {error}")),
        }
    }

    pub(crate) fn load_sessions(&mut self) -> Vec<SessionRow> {
        let Some(store) = &self.session_store else {
            if !self.opts.session_id.is_empty() {
                return vec![SessionRow {
                    id: self.opts.session_id.clone(),
                    model: self.config.model.clone(),
                    is_active: true,
                    ..SessionRow::default()
                }];
            }
            return Vec::new();
        };
        let active = self.opts.session_id.clone();
        store
            .list("")
            .map(|sessions| {
                sessions
                    .into_iter()
                    .map(|summary| SessionRow {
                        id: summary.id.clone(),
                        name: summary.name.clone(),
                        model: summary.model.clone(),
                        messages: summary.message_count,
                        turns: summary.message_count / 2,
                        total_tokens: summary.usage.total_tokens,
                        cost_usd: summary.cost_usd,
                        updated: summary
                            .updated_at
                            .map(|at| at.format("%m-%d %H:%M").to_string())
                            .unwrap_or_default(),
                        preview: summary.preview.clone(),
                        is_active: summary.id == active,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn open_session(&mut self, id: &str) {
        self.opts.session_id = id.to_string();
        self.modal = None;
        self.status = "Ready".to_string();
        if let (Some(store), Some(agent), Some(runtime)) = (
            self.session_store.clone(),
            self.agent.clone(),
            self.runtime.clone(),
        ) {
            match store.open(id) {
                Ok(session) => {
                    let session = Arc::new(session);
                    let sender = self.sender.clone();
                    let session_id = id.to_string();
                    runtime.spawn(async move {
                        agent.switch_session(Some(session)).await;
                        let _ = sender.send(AppMsg::Info(format!("Resumed session {session_id}.")));
                    });
                    return;
                }
                Err(error) => {
                    self.error(format!("resume: {error}"));
                    return;
                }
            }
        }
        self.info(format!("Resumed session {id}."));
    }

    pub(crate) fn fork_session(&mut self, id: &str, name: &str) {
        let Some(store) = &self.session_store else {
            self.error("Session storage is not configured.");
            return;
        };
        match store.fork(id, name) {
            Ok(session) => {
                self.info(format!(
                    "Forked session {}. Start tern with --resume {} to continue it.",
                    session.id(),
                    session.id()
                ));
                let sessions = self.load_sessions();
                if let Some(Modal::Sessions(modal)) = &mut self.modal {
                    modal.set_sessions(sessions);
                }
            }
            Err(error) => self.error(format!("fork: {error}")),
        }
    }

    pub(crate) fn delete_session(&mut self, id: &str) {
        let Some(store) = &self.session_store else {
            self.error("Session storage is not configured.");
            return;
        };
        match store.delete(id) {
            Ok(()) => {
                self.info(format!("Deleted session {id}."));
                let sessions = self.load_sessions();
                if let Some(Modal::Sessions(modal)) = &mut self.modal {
                    modal.set_sessions(sessions);
                }
            }
            Err(error) => self.error(format!("delete: {error}")),
        }
    }

    pub(crate) fn delete_all_sessions(&mut self) {
        let Some(store) = self.session_store.clone() else {
            self.error("Session storage is not configured.");
            return;
        };
        let active_id = self.opts.session_id.clone();
        let sessions = self.load_sessions();
        let mut deleted = 0usize;
        let mut errors = 0usize;
        for row in sessions {
            if row.id == active_id {
                continue;
            }
            match store.delete(&row.id) {
                Ok(()) => deleted += 1,
                Err(_) => errors += 1,
            }
        }
        let refreshed = self.load_sessions();
        let notice = if errors > 0 {
            format!("Deleted {deleted} session(s) ({errors} failed).")
        } else if deleted == 0 {
            "No other sessions to delete.".to_string()
        } else {
            format!("Deleted {deleted} session(s).")
        };
        self.info(notice.clone());
        if let Some(Modal::Sessions(modal)) = &mut self.modal {
            modal.set_sessions(refreshed);
            modal.notice = Some(notice);
        }
    }

    pub(crate) fn rename_session(&mut self, id: &str, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let Some(store) = &self.session_store else {
            self.error("Session storage is not configured.");
            return;
        };
        match store.rename(id, name) {
            Ok(()) => self.info(format!("Session renamed to {name}.")),
            Err(error) => self.error(format!("rename failed: {error}")),
        }
    }

    pub(crate) fn open_rewind(&mut self) {
        let Some(checkpoints) = &self.checkpoints else {
            self.error("Checkpoints are not enabled for this session.");
            return;
        };
        let turns: Vec<RewindTurn> = checkpoints.list().into_iter().map(turn_row).collect();
        if turns.is_empty() {
            self.info("No checkpointed turns.");
            return;
        }
        self.modal = Some(Modal::Rewind(RewindModal::new(turns)));
    }

    pub(crate) fn perform_rewind(&mut self, turn: i64) {
        let Some(checkpoints) = &self.checkpoints else {
            self.error("Checkpoints are not enabled for this session.");
            return;
        };
        match checkpoints.rewind_before(turn) {
            Ok(result) => self.info(format!(
                "Rewound to before turn {turn}: {} restored, {} deleted.",
                result.restored.len(),
                result.deleted.len()
            )),
            Err(error) => self.error(format!("rewind failed: {error}")),
        }
    }

    pub(crate) fn open_git_picker(&mut self, path: Option<String>) {
        let Some(status) = self.sidebar.git.clone() else {
            self.info("Not inside a git repository.");
            return;
        };
        let mut modal = crate::git_panel::GitModal::new(status);
        if let Some(path) = path
            && let Some(index) = modal.status.files.iter().position(|file| file.path == path)
        {
            modal.index = index;
        }
        let selected = modal
            .selected_file()
            .map(|file| (file.path.clone(), file.staged));
        modal.diff_path = selected.as_ref().map(|(path, _)| path.clone());
        self.modal = Some(Modal::Git(modal));
        if let Some((path, staged)) = selected {
            self.perform_git(crate::git_panel::GitAction::LoadDiff { path, staged });
        }
    }

    pub(crate) fn perform_git(&mut self, action: crate::git_panel::GitAction) {
        use crate::git_panel::GitAction;
        let work_dir = self.opts.work_dir.clone();
        let runtime = self.runtime.clone();
        let sender = self.sender.clone();
        let spawn =
            move |future: std::pin::Pin<Box<dyn std::future::Future<Output = AppMsg> + Send>>| {
                if let Some(runtime) = runtime.clone() {
                    let sender = sender.clone();
                    runtime.spawn(async move {
                        let msg = future.await;
                        let _ = sender.send(msg);
                    });
                }
            };
        match action {
            GitAction::None | GitAction::Close => {}
            GitAction::Refresh => {
                spawn(Box::pin(async move {
                    let status = tern_integrations::git::status(&work_dir).await;
                    AppMsg::GitStatus(git_summary(status))
                }));
            }
            GitAction::LoadDiff { path, staged } => {
                let work = work_dir.clone();
                spawn(Box::pin(async move {
                    match tern_integrations::git::diff(&work, Some(path.as_str()), staged).await {
                        Ok(text) => AppMsg::GitDiff {
                            path,
                            lines: text.lines().map(str::to_string).collect(),
                            error: None,
                        },
                        Err(error) => AppMsg::GitDiff {
                            path,
                            lines: Vec::new(),
                            error: Some(error.to_string()),
                        },
                    }
                }));
            }
            GitAction::Stage(path) => {
                let work = work_dir.clone();
                spawn(Box::pin(async move {
                    match tern_integrations::git::stage(&work, &[path.as_str()]).await {
                        Ok(()) => AppMsg::GitFeedback {
                            message: format!("Staged {path}."),
                            is_error: false,
                        },
                        Err(error) => AppMsg::GitFeedback {
                            message: format!("stage: {error}"),
                            is_error: true,
                        },
                    }
                }));
            }
            GitAction::Unstage(path) => {
                let work = work_dir.clone();
                spawn(Box::pin(async move {
                    match tern_integrations::git::unstage(&work, &[path.as_str()]).await {
                        Ok(()) => AppMsg::GitFeedback {
                            message: format!("Unstaged {path}."),
                            is_error: false,
                        },
                        Err(error) => AppMsg::GitFeedback {
                            message: format!("unstage: {error}"),
                            is_error: true,
                        },
                    }
                }));
            }
            GitAction::StageAll => {
                let work = work_dir.clone();
                spawn(Box::pin(async move {
                    match tern_integrations::git::stage(&work, &[] as &[&str]).await {
                        Ok(()) => AppMsg::GitFeedback {
                            message: "Staged every change.".to_string(),
                            is_error: false,
                        },
                        Err(error) => AppMsg::GitFeedback {
                            message: format!("stage all: {error}"),
                            is_error: true,
                        },
                    }
                }));
            }
            GitAction::UnstageAll => {
                let work = work_dir.clone();
                spawn(Box::pin(async move {
                    match tern_integrations::git::unstage(&work, &[] as &[&str]).await {
                        Ok(()) => AppMsg::GitFeedback {
                            message: "Unstaged everything.".to_string(),
                            is_error: false,
                        },
                        Err(error) => AppMsg::GitFeedback {
                            message: format!("unstage all: {error}"),
                            is_error: true,
                        },
                    }
                }));
            }
            GitAction::Commit { message, push } => {
                let work = work_dir.clone();
                spawn(Box::pin(async move {
                    match tern_integrations::git::commit(&work, &message, true).await {
                        Ok(result) => {
                            let mut text = format!("Committed {} ({})", result.sha, result.summary);
                            if push {
                                match tern_integrations::git::push(&work).await {
                                    Ok(output) => text.push_str(&format!(" · pushed: {output}")),
                                    Err(error) => {
                                        return AppMsg::GitFeedback {
                                            message: format!("{text} · push failed: {error}"),
                                            is_error: true,
                                        };
                                    }
                                }
                            }
                            AppMsg::GitFeedback {
                                message: text,
                                is_error: false,
                            }
                        }
                        Err(error) => AppMsg::GitFeedback {
                            message: format!("commit: {error}"),
                            is_error: true,
                        },
                    }
                }));
            }
            GitAction::Push => {
                let work = work_dir.clone();
                spawn(Box::pin(async move {
                    match tern_integrations::git::push(&work).await {
                        Ok(output) => AppMsg::GitFeedback {
                            message: output,
                            is_error: false,
                        },
                        Err(error) => AppMsg::GitFeedback {
                            message: format!("push: {error}"),
                            is_error: true,
                        },
                    }
                }));
            }
            GitAction::DraftMessage | GitAction::CreatePr(_) => {
                if let GitAction::CreatePr(title) = action {
                    let work = work_dir.clone();
                    spawn(Box::pin(async move {
                        match tern_integrations::github::create_pr(&work, &title, "", "", false)
                            .await
                        {
                            Ok(url) => AppMsg::GitHubReport {
                                status: None,
                                text: format!("Created PR: {url}"),
                                is_error: false,
                                refresh_git: true,
                            },
                            Err(error) => AppMsg::GitHubReport {
                                status: None,
                                text: format!("GitHub PR: {error}"),
                                is_error: true,
                                refresh_git: false,
                            },
                        }
                    }));
                    if let Some(Modal::Git(modal)) = &mut self.modal {
                        modal.busy = true;
                    }
                    return;
                }
                if let Some(Modal::Git(modal)) = &mut self.modal {
                    modal.busy = false;
                    modal.set_feedback(
                        "Drafting is unavailable in this build. Write a message and commit.",
                        true,
                    );
                }
            }
        }
    }

    /// `/gh [status|prs|issues|releases|pr <title>]`.
    pub(crate) fn handle_github(&mut self, args: &str) {
        let args = args.trim();
        let (sub, rest) = match args.split_once(char::is_whitespace) {
            Some((sub, rest)) => (sub.to_ascii_lowercase(), rest.trim()),
            None => (args.to_ascii_lowercase(), ""),
        };
        let work_dir = self.opts.work_dir.clone();
        if work_dir.as_os_str().is_empty() {
            self.error("GitHub actions need a workspace directory.");
            return;
        }
        match sub.as_str() {
            "pr" if !rest.is_empty() => {
                // `/gh pr <title>` creates a pull request for the current branch.
                let title = rest.to_string();
                self.status = format!(
                    "Creating PR: {}…",
                    truncate(&collapse_whitespace(&title), 40)
                );
                self.spawn_task(async move {
                    match tern_integrations::github::create_pr(&work_dir, &title, "", "", false)
                        .await
                    {
                        Ok(url) => AppMsg::GitHubReport {
                            status: None,
                            text: format!("Created PR: {url}"),
                            is_error: false,
                            refresh_git: true,
                        },
                        Err(error) => AppMsg::GitHubReport {
                            status: None,
                            text: format!("GitHub PR: {error}"),
                            is_error: true,
                            refresh_git: false,
                        },
                    }
                });
            }
            "prs" | "pr" => {
                self.gh_refreshes = self.gh_refreshes.wrapping_add(1);
                self.status = "Fetching GitHub pull requests…".to_string();
                self.spawn_task(async move {
                    match tern_integrations::github::list_prs(&work_dir, 10).await {
                        Ok(prs) if prs.is_empty() => AppMsg::GitHubReport {
                            status: None,
                            text: "No open pull requests.".to_string(),
                            is_error: false,
                            refresh_git: false,
                        },
                        Ok(prs) => {
                            let lines: Vec<String> = prs
                                .iter()
                                .map(|pr| format!("#{0} {1} ({2})", pr.number, pr.title, pr.url))
                                .collect();
                            AppMsg::GitHubReport {
                                status: None,
                                text: format!("Open PRs:\n{}", lines.join("\n")),
                                is_error: false,
                                refresh_git: false,
                            }
                        }
                        Err(error) => AppMsg::GitHubReport {
                            status: None,
                            text: format!("GitHub PRs: {error}"),
                            is_error: true,
                            refresh_git: false,
                        },
                    }
                });
            }
            "issues" | "issue" => {
                self.gh_refreshes = self.gh_refreshes.wrapping_add(1);
                self.status = "Fetching GitHub issues…".to_string();
                self.spawn_task(async move {
                    match tern_integrations::github::list_issues(&work_dir, 10).await {
                        Ok(issues) if issues.is_empty() => AppMsg::GitHubReport {
                            status: None,
                            text: "No open issues.".to_string(),
                            is_error: false,
                            refresh_git: false,
                        },
                        Ok(issues) => {
                            let lines: Vec<String> = issues
                                .iter()
                                .map(|issue| {
                                    format!("#{0} {1} ({2})", issue.number, issue.title, issue.url)
                                })
                                .collect();
                            AppMsg::GitHubReport {
                                status: None,
                                text: format!("Open issues:\n{}", lines.join("\n")),
                                is_error: false,
                                refresh_git: false,
                            }
                        }
                        Err(error) => AppMsg::GitHubReport {
                            status: None,
                            text: format!("GitHub issues: {error}"),
                            is_error: true,
                            refresh_git: false,
                        },
                    }
                });
            }
            "releases" | "release" => {
                self.gh_refreshes = self.gh_refreshes.wrapping_add(1);
                self.status = "Fetching GitHub releases…".to_string();
                self.spawn_task(async move {
                    match tern_integrations::github::list_releases(&work_dir, 10).await {
                        Ok(releases) if releases.is_empty() => AppMsg::GitHubReport {
                            status: None,
                            text: "No releases found.".to_string(),
                            is_error: false,
                            refresh_git: false,
                        },
                        Ok(releases) => {
                            let mut lines = Vec::new();
                            for release in &releases {
                                let mut tag = release.tag_name.clone();
                                if release.is_latest {
                                    tag.push_str(" [latest]");
                                }
                                lines.push(tag);
                            }
                            AppMsg::GitHubReport {
                                status: None,
                                text: format!("Releases:\n{}", lines.join("\n")),
                                is_error: false,
                                refresh_git: false,
                            }
                        }
                        Err(error) => AppMsg::GitHubReport {
                            status: None,
                            text: format!("GitHub releases: {error}"),
                            is_error: true,
                            refresh_git: false,
                        },
                    }
                });
            }
            _ => {
                let slug = self.repo_slug();
                if slug.is_empty() {
                    self.info("No GitHub remote detected for this workspace.");
                    return;
                }
                self.gh_refreshes = self.gh_refreshes.wrapping_add(1);
                self.status = "Fetching GitHub status…".to_string();
                self.spawn_task(async move {
                    let status =
                        tern_integrations::github::get_github_status(&work_dir, &slug).await;
                    let text = tern_integrations::github::format_github_summary(&status);
                    AppMsg::GitHubReport {
                        status: Some(Box::new(status)),
                        text,
                        is_error: false,
                        refresh_git: false,
                    }
                });
            }
        }
    }

    /// `/cf [status|deploy]`.
    pub(crate) fn handle_cloudflare(&mut self, args: &str) {
        let work_dir = self.opts.work_dir.clone();
        if work_dir.as_os_str().is_empty() {
            self.error("Cloudflare actions need a workspace directory.");
            return;
        }
        if args.trim().eq_ignore_ascii_case("deploy") {
            self.status = "Deploying to Cloudflare…".to_string();
            self.spawn_task(async move {
                match tern_integrations::cloudflare::deploy_cloudflare(&work_dir).await {
                    Ok(output) => AppMsg::CloudflareReport {
                        status: None,
                        text: output,
                        is_error: false,
                        refresh_git: true,
                    },
                    Err(error) => AppMsg::CloudflareReport {
                        status: None,
                        text: format!("Cloudflare deploy: {error}"),
                        is_error: true,
                        refresh_git: false,
                    },
                }
            });
            return;
        }
        self.cf_refreshes = self.cf_refreshes.wrapping_add(1);
        self.status = "Fetching Cloudflare status…".to_string();
        self.spawn_task(async move {
            let status = tern_integrations::cloudflare::detect_cloudflare(&work_dir).await;
            let text = tern_integrations::cloudflare::format_cloudflare_summary(&status);
            AppMsg::CloudflareReport {
                status: Some(Box::new(status)),
                text,
                is_error: false,
                refresh_git: false,
            }
        });
    }

    /// `/plugins`: plugins, runtime trust and live LSP status.
    pub(crate) fn open_plugins(&mut self) {
        let backend = tern_tools::sandbox_backend();
        let mut lines = vec![
            "Runtime".to_string(),
            format!(
                "  Workspace trust   {}",
                if self.config.sandbox {
                    "sandboxed"
                } else {
                    "trusted (no OS sandbox)"
                }
            ),
            format!("  Sandbox backend   {backend}"),
            format!(
                "  Super YOLO        {}",
                if self.super_yolo {
                    "enabled (!!)"
                } else {
                    "disabled"
                }
            ),
            String::new(),
            "LSP servers".to_string(),
        ];
        match &self.lsp {
            Some(lsp) => {
                let status = lsp.status();
                if status.is_empty() {
                    lines.push("  No language servers detected in this workspace.".to_string());
                } else {
                    for server in status {
                        let state = if server.running {
                            "running"
                        } else if server.installed {
                            "installed"
                        } else {
                            "missing"
                        };
                        lines.push(format!(
                            "  {:<12} {:<28} {state}",
                            server.language, server.command
                        ));
                    }
                }
            }
            None => lines.push("  Not initialized.".to_string()),
        }
        lines.push(String::new());
        lines.push(format!("MCP servers ({})", self.opts.mcp_servers.len()));
        if self.opts.mcp_servers.is_empty() {
            lines.push("  None configured.".to_string());
        } else {
            for server in &self.opts.mcp_servers {
                let state = if server.connected {
                    format!("connected · {} tool(s)", server.tool_count)
                } else if let Some(error) = &server.error {
                    format!("error: {error}")
                } else {
                    "disconnected".to_string()
                };
                lines.push(format!(
                    "  {:<16} {:<10} {state}",
                    server.name, server.transport
                ));
            }
        }
        lines.push(String::new());
        lines.push(format!("Skills ({})", self.opts.skills.len()));
        if self.opts.skills.is_empty() {
            lines.push("  None loaded.".to_string());
        } else {
            for skill in &self.opts.skills {
                lines.push(format!(
                    "  {:<20} {:<8} {}",
                    skill.name, skill.scope, skill.description
                ));
            }
        }
        lines.push(String::new());
        lines.push(format!("Custom commands ({})", self.opts.commands.len()));
        if self.opts.commands.is_empty() {
            lines.push("  None loaded.".to_string());
        } else {
            for command in &self.opts.commands {
                lines.push(format!("  /{:<20} {}", command.name, command.description));
            }
        }
        self.modal = Some(Modal::Diff(TextModal::new(
            "Plugins & Runtime",
            lines,
            "↑↓ scroll · esc close",
        )));
    }

    /// `/diff [file]`: load and show a workspace diff.
    pub(crate) fn open_diff(&mut self, file: &str) {
        let work_dir = self.opts.work_dir.clone();
        if work_dir.as_os_str().is_empty() {
            self.error("Diff needs a workspace directory.");
            return;
        }
        let file = file.trim().trim_matches(['"', '\'']).to_string();
        let path = (!file.is_empty()).then_some(file.clone());
        self.status = match &path {
            Some(path) => format!("Loading diff for {path}…"),
            None => "Loading workspace diff…".to_string(),
        };
        self.spawn_task(async move {
            let title = match &path {
                Some(path) => format!("Diff · {path}"),
                None => "Diff · workspace".to_string(),
            };
            match tern_integrations::git::diff(&work_dir, path.as_deref(), false).await {
                Ok(text) if text.trim().is_empty() => AppMsg::Info("No diff.".to_string()),
                Ok(text) => AppMsg::DiffView { title, text },
                Err(error) => AppMsg::Error(format!("diff: {error}")),
            }
        });
    }

    /// `/jobs [kill <id>]`: inspect or terminate background shell jobs.
    pub(crate) fn handle_jobs(&mut self, args: &str) {
        self.refresh_jobs();
        let args = args.trim();
        if let Some(id) = args.strip_prefix("kill ") {
            let id = id.trim();
            let Some(manager) = self.job_manager.clone() else {
                self.error("Background jobs are not available.");
                return;
            };
            if manager.kill_job(id) {
                self.info(format!("Killed background job {id}."));
            } else {
                self.error(format!("No running background job {id}."));
            }
            self.refresh_jobs();
            return;
        }
        self.modal = Some(Modal::Jobs(JobsModal::new(self.sidebar.jobs.clone())));
    }

    /// Rebuilds the interactive jobs panel from the job manager.
    pub(crate) fn refresh_jobs_modal(&mut self) {
        self.refresh_jobs();
        if let Some(Modal::Jobs(modal)) = &mut self.modal {
            modal.set_jobs(self.sidebar.jobs.clone());
        }
    }

    /// Opens the interactive project-memory panel.
    pub(crate) fn open_memory_modal(&mut self) {
        let work_dir = self.opts.work_dir.clone();
        let config_dir = self.opts.config_dir.clone();
        match tern_context::list_memories(&work_dir, config_dir.as_deref()) {
            Ok(entries) => {
                self.modal = Some(Modal::Memory(MemoryModal::new(entries)));
            }
            Err(error) => self.error(format!("memory: {error}")),
        }
    }

    /// `/memory [list|show <name>|add <name> <text>|rm <name>] [--global]`.
    pub(crate) fn handle_memory(&mut self, args: &str) {
        let work_dir = self.opts.work_dir.clone();
        let config_dir = self.opts.config_dir.clone();
        let mut rest = args.trim();
        let mut scope = tern_context::Scope::Project;
        if let Some(tail) = rest.strip_prefix("--global") {
            scope = tern_context::Scope::Global;
            rest = tail.trim();
        } else if let Some(tail) = rest.strip_prefix("-g") {
            scope = tern_context::Scope::Global;
            rest = tail.trim();
        }
        let (sub, tail) = match rest.split_once(char::is_whitespace) {
            Some((sub, tail)) => (sub.to_ascii_lowercase(), tail.trim()),
            None => (rest.to_ascii_lowercase(), ""),
        };
        match sub.as_str() {
            "" => self.open_memory_modal(),
            "list" => match tern_context::list_memories(&work_dir, config_dir.as_deref()) {
                Ok(memories) if memories.is_empty() => self.info(
                    "No memories yet. Add one with /memory add <name> <text> (--global for all projects).",
                ),
                Ok(memories) => {
                    let mut text = format!("Memories ({}):", memories.len());
                    for entry in &memories {
                        text.push_str(&format!("\n  {} · {}", entry.name, entry.scope));
                        let preview = collapse_whitespace(entry.content.trim());
                        if !preview.is_empty() {
                            text.push_str(&format!(" — {}", truncate(&preview, 64)));
                        }
                    }
                    text.push_str("\n\nUse /memory show <name> to read one.");
                    self.info(text);
                }
                Err(error) => self.error(format!("memory: {error}")),
            },
            "show" => {
                let name = tail.trim();
                if name.is_empty() {
                    self.error("Usage: /memory show <name>");
                    return;
                }
                match tern_context::load_memory(&work_dir, config_dir.as_deref(), name) {
                    Ok(entry) => self.info(format!(
                        "# {} ({} · {})\n\n{}",
                        entry.name,
                        entry.scope,
                        entry.path.display(),
                        entry.content.trim_end()
                    )),
                    Err(error) => self.error(format!("memory: {error}")),
                }
            }
            "add" | "set" => {
                let (name, body) = match tail.split_once(char::is_whitespace) {
                    Some((name, body)) => (name.trim(), body.trim()),
                    None => (tail.trim(), ""),
                };
                if name.is_empty() || body.is_empty() {
                    self.error("Usage: /memory add <name> <text>");
                    return;
                }
                match tern_context::save_memory(
                    &work_dir,
                    config_dir.as_deref(),
                    scope,
                    name,
                    &format!("{body}\n"),
                ) {
                    Ok(entry) => self.info(format!(
                        "Saved memory {} ({}).",
                        entry.name, entry.scope
                    )),
                    Err(error) => self.error(format!("memory: {error}")),
                }
            }
            "rm" | "delete" | "remove" => {
                let name = tail.trim();
                if name.is_empty() {
                    self.error("Usage: /memory rm <name>");
                    return;
                }
                match tern_context::delete_memory(
                    &work_dir,
                    config_dir.as_deref(),
                    scope,
                    name,
                ) {
                    Ok(true) => self.info(format!("Deleted memory {name}.")),
                    Ok(false) => self.info(format!("No memory named {name}.")),
                    Err(error) => self.error(format!("memory: {error}")),
                }
            }
            _ => self.error("Usage: /memory [list|show <name>|add <name> <text>|rm <name>]"),
        }
    }

    pub(crate) fn load_skill(&mut self, name: &str) {
        let config_dir = self.opts.config_dir.clone();
        match tern_context::skills::load_skill(&self.opts.work_dir, config_dir.as_deref(), name) {
            Ok(skill) => {
                self.modal = None;
                self.info(format!("# {}\n\n{}", skill.meta.name, skill.body));
            }
            Err(error) => {
                self.modal = None;
                self.error(format!("skills: {error}"));
            }
        }
    }

    pub(crate) fn export_session(&mut self, args: &str) {
        let mut format = "md";
        let mut rest = args.trim();
        if let Some(first) = rest.split_whitespace().next() {
            let lower = first.to_ascii_lowercase();
            if lower == "md" || lower == "markdown" {
                rest = rest[first.len()..].trim();
            } else if lower == "html" || lower == "htm" {
                format = "html";
                rest = rest[first.len()..].trim();
            }
        }
        let path = if rest.is_empty() {
            self.opts.work_dir.join(format!(
                "tern-{}.{}",
                if self.opts.session_id.is_empty() {
                    "session"
                } else {
                    self.opts.session_id.as_str()
                },
                format
            ))
        } else {
            let candidate = PathBuf::from(rest.trim_matches(['"', '\'']));
            if candidate.is_absolute() {
                candidate
            } else {
                self.opts.work_dir.join(candidate)
            }
        };
        let content = if format == "html" {
            self.export_html()
        } else {
            self.export_markdown()
        };
        match std::fs::write(&path, content) {
            Ok(()) => self.info(format!("Exported session to {}", path.display())),
            Err(error) => self.error(format!("export: {error}")),
        }
    }

    /// Renders the session as Markdown.
    pub fn export_markdown(&self) -> String {
        let mut out = String::new();
        for entry in &self.entries {
            match entry.kind {
                EntryKind::User => out.push_str(&format!("## User\n\n{}\n\n", entry.text)),
                EntryKind::Assistant => {
                    out.push_str(&format!("## Assistant\n\n{}\n\n", entry.text))
                }
                EntryKind::Reasoning => {
                    out.push_str(&format!("> thinking: {}\n\n", entry.text));
                }
                EntryKind::Tool => out.push_str(&format!(
                    "- tool `{}`{}: {}\n\n",
                    entry.tool_name,
                    if entry.is_error { " (failed)" } else { "" },
                    entry.output
                )),
                EntryKind::Info => out.push_str(&format!("> {}\n\n", entry.text)),
                EntryKind::Error => out.push_str(&format!("> error: {}\n\n", entry.text)),
            }
        }
        out
    }

    /// Renders the session as a minimal standalone HTML document.
    pub fn export_html(&self) -> String {
        let mut body = String::new();
        for entry in &self.entries {
            let class = match entry.kind {
                EntryKind::User => "user",
                EntryKind::Assistant => "assistant",
                EntryKind::Tool => "tool",
                EntryKind::Error => "error",
                _ => "info",
            };
            let text = entry
                .text
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            body.push_str(&format!(
                "<section class=\"{class}\"><pre>{text}</pre></section>\n"
            ));
        }
        format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>tern session</title><style>body{{font-family:system-ui;margin:2rem}}pre{{white-space:pre-wrap}}</style></head><body>{body}</body></html>"
        )
    }

    // ------------------------------------------------------------------
    // Copy and stats
    // ------------------------------------------------------------------
}

pub(crate) fn account_rows(store: &tern_config::AccountStore) -> Vec<AccountRow> {
    let mut providers: Vec<String> = store
        .accounts
        .iter()
        .map(|account| account.provider.trim().to_ascii_lowercase())
        .collect();
    providers.sort();
    providers.dedup();
    let mut rows = Vec::new();
    for provider in providers {
        let active = store.active_account_id(&provider).map(str::to_string);
        let auto_failover = store.is_auto_failover(&provider);
        for account in store.accounts_for(&provider) {
            rows.push(AccountRow {
                id: account.id.clone(),
                provider: provider.clone(),
                label: if account.label.trim().is_empty() {
                    account.id.clone()
                } else {
                    account.label.clone()
                },
                masked_key: if account.api_key.trim().is_empty() {
                    "—".to_string()
                } else {
                    tern_config::mask_api_key(&account.api_key)
                },
                active: active.as_deref() == Some(account.id.as_str()),
                priority: account.priority,
                cooldown_until: account.cooldown_until.clone(),
                cooldown_reason: account.cooldown_reason.clone(),
                auto_failover,
            });
        }
    }
    rows
}
