use super::*;

impl App {
    pub(crate) fn handle_subagent_event(&mut self, event: tern_subagent::Event) {
        use tern_subagent::{EVENT_SUBAGENT_DELTA, EVENT_SUBAGENT_END};
        if event.agent_id.is_empty() {
            return;
        }
        let position = self
            .agents
            .iter()
            .position(|agent| agent.id == event.agent_id);
        let index = match position {
            Some(index) => index,
            None => {
                self.agents.push(AgentRow {
                    id: event.agent_id.clone(),
                    ..AgentRow::default()
                });
                self.agents.len() - 1
            }
        };
        let agent = &mut self.agents[index];
        if !event.agent_type.is_empty() {
            agent.agent_type = event.agent_type.clone();
        }
        if !event.description.is_empty() {
            agent.description = event.description.clone();
        }
        if !event.status.is_empty() {
            agent.status = event.status.clone();
        }
        if event.step > 0 {
            agent.step = event.step;
        }
        if !event.current_tool.is_empty() {
            agent.current_tool = event.current_tool.clone();
        }
        if event.elapsed > Duration::ZERO {
            agent.elapsed_secs = event.elapsed.as_secs();
        }
        if event.usage.total_tokens > 0 {
            agent.total_tokens = event.usage.total_tokens;
        }
        if event.cost_usd > 0.0 {
            agent.cost_micro_usd = (event.cost_usd * 1_000_000.0).round().max(0.0) as u64;
        }
        if !event.summary.is_empty() {
            agent.summary = event.summary.clone();
        }
        if !event.detail.is_empty() {
            if event.event_type == EVENT_SUBAGENT_DELTA {
                if let Some(last) = agent.transcript.last_mut() {
                    last.text.push_str(&event.detail);
                } else {
                    agent.transcript.push(crate::sidebar::AgentTranscriptLine {
                        text: event.detail.clone(),
                        reasoning: false,
                    });
                }
            } else {
                agent.steps.push(event.detail.clone());
                if agent.steps.len() > 12 {
                    agent.steps.remove(0);
                }
            }
        }
        if event.event_type == EVENT_SUBAGENT_END {
            agent.current_tool.clear();
        }
        let agent_id = agent.id.clone();
        let snapshot = agent.clone();
        self.sidebar.agents = self.agents.clone();
        if let Some(Modal::Agents(modal)) = &mut self.modal {
            modal.set_agents(self.agents.clone());
        }
        if let Some(Modal::Peek(modal)) = &mut self.modal
            && modal.agent.id == agent_id
        {
            modal.set_agent(snapshot);
        }
        if self.active_agent_tab.as_deref() == Some(agent_id.as_str()) {
            if self.subagent_follow_tail {
                self.subagent_scroll = usize::MAX;
            }
            if event.event_type != EVENT_SUBAGENT_DELTA {
                self.refresh_subagent_transcript(&agent_id);
            }
        }
    }

    /// Opens a sub-agent in a dedicated window tab and switches the main pane to it.
    pub fn open_agent_tab(&mut self, id: &str) {
        let Some(index) = self.agents.iter().position(|agent| agent.id == id) else {
            return;
        };
        let id = self.agents[index].id.clone();
        if !self.open_agent_tabs.iter().any(|tab| tab == &id) {
            self.open_agent_tabs.push(id.clone());
        }
        self.active_agent_tab = Some(id.clone());
        self.agent_focus = index;
        self.sidebar.agent_focus = index;
        self.sidebar.active_agent_id = Some(id.clone());
        self.subagent_scroll = 0;
        self.subagent_follow_tail = true;
        self.modal = None;
        self.refresh_subagent_transcript(&id);
        let label = self.agent_tab_label(&self.agents[index]);
        self.status = format!("Viewing sub-agent · {label} · Esc returns to Main");
    }

    /// Switches the main pane back to the original Main conversation.
    pub fn switch_to_main_tab(&mut self) {
        if self.active_agent_tab.is_none() {
            return;
        }
        self.active_agent_tab = None;
        self.sidebar.active_agent_id = None;
        self.status = if self.running {
            self.running_status()
        } else {
            "Ready".to_string()
        };
    }

    /// Closes an open sub-agent tab, returning to Main if it was active.
    pub fn close_agent_tab(&mut self, id: &str) {
        self.open_agent_tabs.retain(|tab| tab != id);
        if self.active_agent_tab.as_deref() == Some(id) {
            self.switch_to_main_tab();
        }
    }

    /// Cancels one running sub-agent via the wired manager (if any) and updates
    /// the local snapshot immediately.
    pub fn cancel_subagent(&mut self, id: &str) {
        if let Some(canceller) = &self.subagent_canceller {
            canceller(Some(id));
        }
        if let Some(agent) = self.agents.iter_mut().find(|agent| agent.id == id) {
            agent.status = "cancelled".to_string();
            agent.current_tool.clear();
        }
        self.sidebar.agents = self.agents.clone();
        if let Some(Modal::Agents(modal)) = &mut self.modal {
            modal.set_agents(self.agents.clone());
        }
        self.info(format!("Cancelled sub-agent {id}."));
    }

    /// Cancels every active sub-agent via the wired manager (if any) and
    /// updates local snapshots.
    pub fn cancel_all_subagents(&mut self) {
        if let Some(canceller) = &self.subagent_canceller {
            canceller(None);
        }
        for agent in &mut self.agents {
            if agent.is_active() {
                agent.status = "cancelled".to_string();
                agent.current_tool.clear();
            }
        }
        self.sidebar.agents = self.agents.clone();
        if let Some(Modal::Agents(modal)) = &mut self.modal {
            modal.set_agents(self.agents.clone());
        }
        self.info("Cancelled all sub-agents.");
    }

    pub(crate) fn refresh_subagent_transcript(&self, id: &str) {
        let (Some(store), Some(runtime)) = (self.session_store.clone(), self.runtime.clone())
        else {
            return;
        };
        let parent_id = self.opts.session_id.trim().to_string();
        if parent_id.is_empty() {
            return;
        }
        let target_id = id.to_string();
        let sender = self.sender.clone();
        runtime.spawn_blocking(move || {
            let Ok(session) = store.open(&parent_id) else {
                return;
            };
            let Ok(children) = session.list_children() else {
                return;
            };
            for child in children {
                let child_id = child.id();
                if child_id == format!("{parent_id}.sub.{target_id}")
                    || child_id.ends_with(&format!(".sub.{target_id}"))
                    || child_id.ends_with(&format!(".{target_id}"))
                    || child_id.ends_with(&target_id)
                {
                    let messages = child
                        .replay_messages()
                        .into_iter()
                        .map(|msg| SubagentMessage {
                            role: msg.role.as_str().to_string(),
                            content: msg.content,
                            reasoning: msg.reasoning_content,
                            tool_calls: msg
                                .tool_calls
                                .into_iter()
                                .map(|call| (call.function.name, call.function.arguments))
                                .collect(),
                        })
                        .collect();
                    let _ = sender.send(AppMsg::SubagentTranscript {
                        id: target_id,
                        messages,
                    });
                    break;
                }
            }
        });
    }

    pub(crate) fn agent_tab_label(&self, agent: &AgentRow) -> String {
        let raw = if !agent.description.trim().is_empty() {
            agent.description.trim()
        } else if !agent.agent_type.trim().is_empty() {
            agent.agent_type.trim()
        } else {
            agent.id.as_str()
        };
        truncate(&collapse_whitespace(raw), 22)
    }

    pub(crate) fn scroll_subagent(&mut self, delta: isize) {
        let Some(active_id) = self.active_agent_tab.clone() else {
            return;
        };
        let height = self.layout.transcript.height.saturating_sub(1) as usize;
        let total = self
            .subagent_view_lines(&active_id, self.layout.transcript.width as usize)
            .len();
        let max_scroll = total.saturating_sub(height);
        let current = if self.subagent_follow_tail {
            max_scroll
        } else {
            self.subagent_scroll.min(max_scroll)
        };
        let next = if delta < 0 {
            current.saturating_sub(delta.unsigned_abs())
        } else {
            (current + delta as usize).min(max_scroll)
        };
        self.subagent_scroll = next;
        self.subagent_follow_tail = next >= max_scroll;
    }

    pub(crate) fn subagent_copy_text(&self, id: &str) -> Option<String> {
        if let Some(messages) = self.subagent_messages.get(id)
            && let Some(last) = messages
                .iter()
                .rev()
                .find(|msg| msg.role == "assistant" && !msg.content.trim().is_empty())
        {
            return Some(last.content.clone());
        }
        let agent = self.agents.iter().find(|agent| agent.id == id)?;
        if !agent.summary.trim().is_empty() {
            return Some(agent.summary.clone());
        }
        let joined: String = agent
            .transcript
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if !joined.trim().is_empty() {
            return Some(joined);
        }
        None
    }

    pub(crate) fn draw_subagent_window(&mut self, frame: &mut Frame<'_>, area: Rect, id: &str) {
        if Layout::is_empty(area) {
            return;
        }
        let width = area.width as usize;
        let styles = &self.styles;
        let agent = self.agents.iter().find(|agent| agent.id == id).cloned();

        // Top 1-row action and metadata header.
        let header_row = area.y;
        let mut header_spans: Vec<Span<'static>> = Vec::new();
        let mut used = 0usize;

        let back_label = if styles.plain { "< Main" } else { "← Main" };
        let back_w = display_width(back_label);
        if used + back_w <= width {
            let start = area.x + used as u16;
            header_spans.push(Span::styled(back_label.to_string(), styles.accent()));
            self.tab_hits.push(TabHit {
                row: header_row,
                start,
                end: start + back_w as u16,
                action: TabAction::Main,
            });
            used += back_w;
        }

        if let Some(agent) = &agent {
            let mut meta_parts: Vec<String> = Vec::new();
            let agent_type = if agent.agent_type.is_empty() {
                "agent"
            } else {
                agent.agent_type.as_str()
            };
            meta_parts.push(agent_type.to_string());
            if !agent.status.is_empty() {
                meta_parts.push(agent.status.clone());
            }
            if agent.step > 0 {
                meta_parts.push(format!("step {}", agent.step));
            }
            if agent.elapsed_secs > 0 {
                meta_parts.push(compact_duration_secs(agent.elapsed_secs));
            }
            if agent.total_tokens > 0 {
                meta_parts.push(format!("{} tok", compact_tokens(agent.total_tokens)));
            }
            if agent.cost_micro_usd > 0 {
                let usd = agent.cost_micro_usd as f64 / 1_000_000.0;
                meta_parts.push(format!("${usd:.4}"));
            }

            let thought_label = if self.subagent_show_reasoning {
                if styles.plain {
                    "[v thought]"
                } else {
                    "[▾ thought]"
                }
            } else if styles.plain {
                "[> thought]"
            } else {
                "[▸ thought]"
            };
            let cancel_label = if agent.is_active() { "[cancel]" } else { "" };
            let controls_w = display_width(thought_label)
                + if cancel_label.is_empty() {
                    0
                } else {
                    1 + display_width(cancel_label)
                }
                + 2;

            let meta_budget = width.saturating_sub(used + controls_w);
            if meta_budget > 4 {
                let meta = truncate(&format!(" · {}", meta_parts.join(" · ")), meta_budget);
                used += display_width(&meta);
                header_spans.push(Span::styled(meta, styles.muted()));
            }

            let pad = width.saturating_sub(used + controls_w.saturating_sub(2));
            if pad > 0 {
                header_spans.push(Span::raw(" ".repeat(pad)));
                used += pad;
            }

            let thought_w = display_width(thought_label);
            if used + thought_w <= width {
                let start = area.x + used as u16;
                header_spans.push(Span::styled(
                    thought_label.to_string(),
                    if self.subagent_show_reasoning {
                        styles.teal()
                    } else {
                        styles.dim()
                    },
                ));
                self.tab_hits.push(TabHit {
                    row: header_row,
                    start,
                    end: start + thought_w as u16,
                    action: TabAction::ToggleReasoning,
                });
                used += thought_w;
            }

            if !cancel_label.is_empty() {
                let cancel_w = display_width(cancel_label);
                if used + 1 + cancel_w <= width {
                    header_spans.push(Span::raw(" "));
                    used += 1;
                    let start = area.x + used as u16;
                    header_spans.push(Span::styled(cancel_label.to_string(), styles.error()));
                    self.tab_hits.push(TabHit {
                        row: header_row,
                        start,
                        end: start + cancel_w as u16,
                        action: TabAction::CancelAgent(agent.id.clone()),
                    });
                }
            }
        }

        let header_rect = Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: 1,
        };
        frame.render_widget(Paragraph::new(Line::from(header_spans)), header_rect);

        if area.height <= 1 {
            return;
        }
        let body_rect = Rect {
            x: area.x,
            y: area.y + 1,
            width: area.width,
            height: area.height - 1,
        };
        let lines = self.subagent_view_lines(id, width);
        let height = body_rect.height as usize;
        let max_scroll = lines.len().saturating_sub(height);
        let start = if self.subagent_follow_tail {
            max_scroll
        } else {
            self.subagent_scroll.min(max_scroll)
        };
        self.subagent_scroll = start;
        let visible: Vec<Line<'static>> = lines.into_iter().skip(start).take(height).collect();
        frame.render_widget(Paragraph::new(visible), body_rect);
    }

    /// Renders the dedicated sub-agent transcript window body at `width` cells.
    pub fn subagent_view_lines(&self, id: &str, width: usize) -> Vec<Line<'static>> {
        let width = width.max(20);
        let styles = &self.styles;
        let Some(agent) = self.agents.iter().find(|agent| agent.id == id) else {
            return vec![Line::from(Span::styled(
                "Sub-agent not found. Press Esc to return to Main.",
                styles.muted(),
            ))];
        };

        let mut lines: Vec<Line<'static>> = Vec::new();
        let rule_ch = if styles.plain { "-" } else { "─" };
        lines.push(Line::from(Span::styled(
            rule_ch.repeat(width),
            styles.border(),
        )));

        // Task header.
        if !agent.description.trim().is_empty() {
            let marker = if styles.plain { "> " } else { "❯ " };
            let rail = if styles.plain { "| " } else { "┃ " };
            for (idx, part) in
                crate::util::wrap_plain(agent.description.trim(), width.saturating_sub(4))
                    .iter()
                    .enumerate()
            {
                let mut spans = Vec::new();
                if idx == 0 {
                    spans.push(Span::styled(marker.to_string(), styles.prompt()));
                } else {
                    spans.push(Span::styled("  ".to_string(), styles.dim()));
                }
                spans.push(Span::styled(rail.to_string(), styles.muted()));
                spans.push(Span::styled(part.clone(), styles.text()));
                lines.push(Line::from(spans));
            }
            lines.push(Line::default());
        }

        // Persisted child session transcript when available.
        let persisted = self.subagent_messages.get(id);
        let mut rendered_messages = false;
        if let Some(messages) = persisted
            && !messages.is_empty()
        {
            rendered_messages = true;
            for (idx, msg) in messages.iter().enumerate() {
                if idx == 0 && msg.role == "user" {
                    // Only print the full user prompt if it carries more detail
                    // than the short task description already shown above.
                    if msg.content.trim() == agent.description.trim() {
                        continue;
                    }
                    let rail = if styles.plain { "| " } else { "│ " };
                    for part in crate::util::wrap_plain(msg.content.trim(), width.saturating_sub(4))
                    {
                        lines.push(Line::from(vec![
                            Span::styled("  ".to_string(), styles.dim()),
                            Span::styled(rail.to_string(), styles.border()),
                            Span::styled(part, styles.muted()),
                        ]));
                    }
                    lines.push(Line::default());
                    continue;
                }
                match msg.role.as_str() {
                    "assistant" => {
                        if !msg.reasoning.trim().is_empty() {
                            if self.subagent_show_reasoning {
                                let label = if styles.plain {
                                    "  v Thought"
                                } else {
                                    "  ▾ Thought"
                                };
                                lines.push(Line::from(Span::styled(
                                    label.to_string(),
                                    styles.reasoning(),
                                )));
                                let body = markdown::render(
                                    msg.reasoning.trim(),
                                    styles,
                                    MarkdownOptions::new(width.saturating_sub(4)),
                                );
                                for line in body {
                                    let mut spans = vec![Span::styled(
                                        if styles.plain { "  | " } else { "  │ " }.to_string(),
                                        styles.border(),
                                    )];
                                    for span in line.spans {
                                        spans.push(Span::styled(
                                            span.content.into_owned(),
                                            styles.reasoning(),
                                        ));
                                    }
                                    lines.push(Line::from(spans));
                                }
                            } else {
                                let count = msg.reasoning.chars().count();
                                let glyph = if styles.plain { ">" } else { "▸" };
                                lines.push(Line::from(Span::styled(
                                    format!("  {glyph} Thought · {count} chars (Ctrl+T to expand)"),
                                    styles.reasoning(),
                                )));
                            }
                        }
                        for (tool_name, tool_args) in &msg.tool_calls {
                            let check = if styles.plain { "+" } else { "✓" };
                            let mut spans = vec![
                                Span::styled("  ".to_string(), styles.dim()),
                                Span::styled(check.to_string(), styles.sage()),
                                Span::styled(format!(" {tool_name}"), styles.status_value()),
                            ];
                            let summary = tool_summary(tool_args);
                            if !summary.is_empty() {
                                spans.push(Span::styled(format!("  {summary}"), styles.dim()));
                            }
                            lines.push(Line::from(spans));
                        }
                        if !msg.content.trim().is_empty() {
                            lines.extend(markdown::render(
                                msg.content.trim(),
                                styles,
                                MarkdownOptions::new(width),
                            ));
                            lines.push(Line::default());
                        }
                    }
                    "tool" => {
                        let snippet = msg.content.trim();
                        if !snippet.is_empty() {
                            let max_lines = if self.tools == ToolsMode::Expanded {
                                16
                            } else {
                                3
                            };
                            let raw_lines: Vec<&str> = snippet.lines().collect();
                            for part in raw_lines.iter().take(max_lines) {
                                lines.push(Line::from(vec![
                                    Span::styled(
                                        if styles.plain { "  | " } else { "  │ " }.to_string(),
                                        styles.border(),
                                    ),
                                    Span::styled(
                                        truncate(part, width.saturating_sub(4)),
                                        styles.dim(),
                                    ),
                                ]));
                            }
                            if raw_lines.len() > max_lines {
                                lines.push(Line::from(Span::styled(
                                    format!(
                                        "  {} … {} more lines",
                                        if styles.plain { "|" } else { "│" },
                                        raw_lines.len() - max_lines
                                    ),
                                    styles.dim(),
                                )));
                            }
                        }
                    }
                    _ => {
                        if !msg.content.trim().is_empty() {
                            for part in
                                crate::util::wrap_plain(msg.content.trim(), width.saturating_sub(2))
                            {
                                lines.push(Line::from(Span::styled(part, styles.text())));
                            }
                            lines.push(Line::default());
                        }
                    }
                }
            }
        }

        // Live event stream fallback (also fills in live steps/deltas before
        // child session persistence catches up).
        if !rendered_messages {
            if !agent.steps.is_empty() {
                lines.push(Line::from(Span::styled(
                    "Activity",
                    styles.section_header(),
                )));
                for step in &agent.steps {
                    let bullet = if styles.plain { "- " } else { "· " };
                    lines.push(Line::from(vec![
                        Span::styled(format!("  {bullet}"), styles.dim()),
                        Span::styled(
                            truncate(&collapse_whitespace(step), width.saturating_sub(4)),
                            styles.muted(),
                        ),
                    ]));
                }
                lines.push(Line::default());
            }
            for entry in &agent.transcript {
                if entry.reasoning && !self.subagent_show_reasoning {
                    let count = entry.text.chars().count();
                    lines.push(Line::from(Span::styled(
                        format!(
                            "  {} Thought · {count} chars (Ctrl+T to expand)",
                            if styles.plain { ">" } else { "▸" }
                        ),
                        styles.reasoning(),
                    )));
                    continue;
                }
                if entry.reasoning {
                    for part in crate::util::wrap_plain(&entry.text, width.saturating_sub(4)) {
                        lines.push(Line::from(vec![
                            Span::styled(
                                if styles.plain { "  | " } else { "  │ " }.to_string(),
                                styles.border(),
                            ),
                            Span::styled(part, styles.reasoning()),
                        ]));
                    }
                } else {
                    lines.extend(markdown::render(
                        &entry.text,
                        styles,
                        MarkdownOptions::new(width),
                    ));
                }
            }
        }

        // Live status indicator while running.
        if agent.is_active() {
            let spin = if styles.plain {
                "*"
            } else {
                spinner(self.spinner)
            };
            let activity = if !agent.current_tool.is_empty() {
                format!("Running {}…", agent.current_tool)
            } else if agent.status == "queued" {
                "Queued for execution…".to_string()
            } else {
                "Working…".to_string()
            };
            lines.push(Line::from(vec![
                Span::styled(format!("{spin} "), styles.amber()),
                Span::styled(activity, styles.muted()),
            ]));
        } else if !agent.summary.trim().is_empty() && !rendered_messages {
            lines.push(Line::default());
            lines.push(Line::from(Span::styled("Result", styles.section_header())));
            lines.extend(markdown::render(
                agent.summary.trim(),
                styles,
                MarkdownOptions::new(width),
            ));
        }

        if lines.len() <= 2 {
            lines.push(Line::from(Span::styled(
                "Waiting for sub-agent output…",
                styles.muted(),
            )));
        }
        lines
    }
}
