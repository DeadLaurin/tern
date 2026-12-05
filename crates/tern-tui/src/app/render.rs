use super::*;

impl App {
    /// Renders the transcript to styled lines at `width` cells.
    ///
    /// Finalized entries are served from a per-entry cache keyed on their
    /// content shape and the active render modes, so a streaming tail entry
    /// only re-renders itself on each frame.
    pub fn transcript_lines(&self, width: usize) -> Vec<Line<'static>> {
        let width = width.max(20);
        if self.entries.is_empty() {
            return self.welcome_lines(width);
        }
        let mut cache = self.transcript_cache.borrow_mut();
        cache.resize(self.entries.len());
        let mut lines: Vec<Line<'static>> = Vec::new();
        for (index, entry) in self.entries.iter().enumerate() {
            if index > 0 {
                lines.push(Line::default());
            }
            let key = EntryKey::for_entry(
                entry,
                width,
                self.styles.plain,
                self.theme_base,
                self.thinking,
                self.tools,
            );
            let cached = cache.entries[index]
                .as_ref()
                .filter(|cached| cached.key == key)
                .map(|cached| cached.lines.clone());
            match cached {
                Some(rendered) => {
                    self.cache_hits.set(self.cache_hits.get() + 1);
                    lines.extend(rendered);
                }
                None => {
                    self.cache_misses.set(self.cache_misses.get() + 1);
                    let rendered = self.entry_lines(entry, width);
                    cache.entries[index] = Some(CachedEntry {
                        key,
                        lines: rendered.clone(),
                    });
                    lines.extend(rendered);
                }
            }
        }
        lines
    }

    pub(crate) fn entry_lines(&self, entry: &Entry, width: usize) -> Vec<Line<'static>> {
        let styles = &self.styles;
        match entry.kind {
            EntryKind::User => {
                let marker = if styles.plain { "> " } else { "❯ " };
                let rail = if styles.plain { "| " } else { "┃ " };
                let mut out = Vec::new();
                for (index, part) in crate::util::wrap_plain(&entry.text, width.saturating_sub(4))
                    .iter()
                    .enumerate()
                {
                    let mut spans = Vec::new();
                    if index == 0 {
                        spans.push(Span::styled(marker.to_string(), styles.prompt()));
                    } else {
                        spans.push(Span::styled("  ".to_string(), styles.dim()));
                    }
                    spans.push(Span::styled(rail.to_string(), styles.muted()));
                    spans.push(Span::styled(part.clone(), styles.text()));
                    out.push(Line::from(spans));
                }
                out
            }
            EntryKind::Assistant => {
                markdown::render(&entry.text, styles, MarkdownOptions::new(width))
            }
            EntryKind::Reasoning => match self.thinking {
                ThinkingMode::Hidden => Vec::new(),
                ThinkingMode::Collapsed => {
                    let count = entry.text.chars().count();
                    vec![Line::from(Span::styled(
                        format!("  ▸ Thought · {count} chars"),
                        styles.reasoning(),
                    ))]
                }
                ThinkingMode::Expanded => {
                    let mut out = vec![Line::from(Span::styled("  ▾ Thought", styles.reasoning()))];
                    let body = markdown::render(
                        &entry.text,
                        styles,
                        MarkdownOptions::new(width.saturating_sub(4)),
                    );
                    for line in body {
                        let mut spans = vec![Span::styled("  │ ", styles.border())];
                        for span in line.spans {
                            spans.push(Span::styled(span.content.into_owned(), styles.reasoning()));
                        }
                        out.push(Line::from(spans));
                    }
                    out
                }
            },
            EntryKind::Tool => {
                if self.tools == ToolsMode::Hidden {
                    return Vec::new();
                }
                let (glyph, glyph_style) = if entry.is_error {
                    ("✗", styles.error())
                } else if entry.finished {
                    ("✓", styles.sage())
                } else {
                    ("◐", styles.amber())
                };
                let glyph = if styles.plain {
                    if entry.is_error {
                        "!"
                    } else if entry.finished {
                        "+"
                    } else {
                        "*"
                    }
                } else {
                    glyph
                };
                let mut head: Vec<Span<'static>> = vec![
                    Span::styled("  ".to_string(), styles.dim()),
                    Span::styled(glyph.to_string(), glyph_style),
                    Span::styled(format!(" {}", entry.tool_name), styles.status_value()),
                ];
                let summary = tool_summary(&entry.args);
                if !summary.is_empty() {
                    head.push(Span::styled(format!("  {summary}"), styles.dim()));
                }
                if let Some(elapsed) = entry.elapsed {
                    head.push(Span::styled(
                        format!("  {}", format_duration(elapsed)),
                        styles.dim(),
                    ));
                }
                if entry.is_error {
                    head.push(Span::styled("  failed", styles.error()));
                }
                if self.tools != ToolsMode::Expanded {
                    return vec![Line::from(head)];
                }
                let mut out = vec![Line::from(head)];
                if !entry.args.trim().is_empty() && entry.args != "{}" {
                    for line in crate::util::wrap_plain(&entry.args, width.saturating_sub(6)) {
                        out.push(Line::from(vec![
                            Span::styled("  │ ", styles.border()),
                            Span::styled(line, styles.dim()),
                        ]));
                    }
                }
                if !entry.output.trim().is_empty() {
                    let (head, _) = crate::util::split_at_width(&entry.output, 4000);
                    for line in crate::util::wrap_plain(&head, width.saturating_sub(6)) {
                        out.push(Line::from(vec![
                            Span::styled("  │ ", styles.border()),
                            Span::styled(
                                line,
                                if entry.is_error {
                                    styles.error()
                                } else {
                                    styles.dim()
                                },
                            ),
                        ]));
                    }
                }
                out
            }
            EntryKind::Error => {
                let marker = if styles.plain { "! " } else { "✗ " };
                let mut out = Vec::new();
                for (index, line) in crate::util::wrap_plain(&entry.text, width.saturating_sub(2))
                    .iter()
                    .enumerate()
                {
                    out.push(Line::from(Span::styled(
                        if index == 0 {
                            format!("{marker}{line}")
                        } else {
                            format!("  {line}")
                        },
                        styles.error(),
                    )));
                }
                out
            }
            EntryKind::Info => {
                let marker = if styles.plain { "- " } else { "• " };
                let mut out = Vec::new();
                for (index, line) in crate::util::wrap_plain(&entry.text, width.saturating_sub(2))
                    .iter()
                    .enumerate()
                {
                    let mut spans = Vec::new();
                    if index == 0 {
                        spans.push(Span::styled(marker.to_string(), styles.info()));
                    } else {
                        spans.push(Span::styled("  ".to_string(), styles.dim()));
                    }
                    spans.push(Span::styled(line.clone(), styles.dim()));
                    out.push(Line::from(spans));
                }
                out
            }
        }
    }

    pub(crate) fn welcome_lines(&self, width: usize) -> Vec<Line<'static>> {
        let styles = &self.styles;
        let center = |line: Line<'static>| -> Line<'static> {
            if styles.plain {
                line
            } else {
                line.alignment(Alignment::Center)
            }
        };
        let mut lines: Vec<Line<'static>> = Vec::new();
        let height = self.layout.full.height;
        if (height == 0 || height >= 20) && width >= 40 {
            let emblem: &[&str] = if styles.plain {
                &PLAIN_EMBLEM
            } else {
                &BLOCK_EMBLEM
            };
            let max_emblem_w = emblem
                .iter()
                .map(|line| display_width(line))
                .max()
                .unwrap_or(0);
            let total_rows = emblem.len();
            for (row, line) in emblem.iter().enumerate() {
                let pad = max_emblem_w.saturating_sub(display_width(line));
                let padded = format!("{line}{}", " ".repeat(pad));
                lines.push(center(Line::from(Span::styled(
                    truncate(&padded, width),
                    styles.emblem_row(row, total_rows),
                ))));
            }
            lines.push(Line::default());
        }
        let mut heading = vec![Span::styled("tern".to_string(), styles.heading())];
        if !self.opts.version.is_empty() {
            heading.push(Span::styled(
                format!(" {}", self.opts.version),
                styles.dim(),
            ));
        }
        lines.push(center(Line::from(heading)));
        let mut model_spans = vec![Span::styled(self.config.model.clone(), styles.teal())];
        if !self.config.reasoning_effort.is_empty() {
            model_spans.push(Span::styled(" · ".to_string(), styles.dim()));
            model_spans.push(Span::styled(
                self.config.reasoning_effort.clone(),
                styles.amber(),
            ));
        }
        lines.push(center(Line::from(model_spans)));
        if !self.repo_summary.trim().is_empty() {
            lines.push(center(Line::from(Span::styled(
                truncate(self.repo_summary.trim(), width),
                styles.dim(),
            ))));
        }
        if !self.update_available.is_empty() {
            lines.push(center(Line::from(Span::styled(
                truncate(
                    &format!(
                        "update {} available · run tern update",
                        self.update_available
                    ),
                    width,
                ),
                styles.warn(),
            ))));
        }
        lines.push(Line::default());
        lines.push(center(Line::from(vec![
            Span::styled("Ctrl+P".to_string(), styles.accent()),
            Span::styled(" model".to_string(), styles.muted()),
            Span::styled("  ·  ".to_string(), styles.dim()),
            Span::styled("Shift+Tab".to_string(), styles.accent()),
            Span::styled(" effort".to_string(), styles.muted()),
            Span::styled("  ·  ".to_string(), styles.dim()),
            Span::styled("/help".to_string(), styles.accent()),
            Span::styled(" commands".to_string(), styles.muted()),
        ])));
        lines
    }

    pub(crate) fn has_status_notice(&self) -> bool {
        let trimmed = self.status.trim();
        self.running || !self.attachments.is_empty() || (!trimmed.is_empty() && trimmed != "Ready")
    }

    // ------------------------------------------------------------------
    // Rendering
    // ------------------------------------------------------------------

    /// Draws the whole UI into `frame`.
    pub fn draw(&mut self, frame: &mut Frame<'_>) {
        let area = frame.area();
        if area.width == 0 || area.height == 0 {
            return;
        }
        let layout = self.compute_layout(area);
        self.layout = layout;
        self.tab_hits.clear();
        self.draw_tabs(frame, layout);
        self.draw_transcript(frame, layout);
        self.draw_notice(frame, layout);
        self.draw_queue(frame, layout);
        self.draw_slash(frame, layout);
        self.draw_editor(frame, layout);
        self.draw_status(frame, layout);
        if let (Some(divider), Some(sidebar_rect)) = (layout.divider, layout.sidebar) {
            self.draw_sidebar(frame, divider, sidebar_rect);
        }
        self.draw_overlays(frame, area);
    }

    pub(crate) fn compute_layout(&mut self, area: Rect) -> Layout {
        let two_pane = sidebar::is_two_pane(area.width as usize, self.sidebar_hidden);
        let (col_x, col_w, left_pane_w) = if two_pane {
            let left_w = sidebar::left_pane_width(area.width as usize) as u16;
            let inner_w = left_w.saturating_sub(2).max(1);
            (area.x + 1, inner_w, left_w)
        } else {
            let width = if area.width <= 80 {
                area.width
            } else {
                area.width.saturating_sub(4).min(96)
            }
            .max(1);
            let pad = area.width.saturating_sub(width) / 2;
            (area.x + pad, width, area.width)
        };
        // Measure the actual editor body width even in plain mode. Using the
        // full column width there over-estimated available space and clipped
        // long wrapped prompts when NO_COLOR=1.
        let editor_inner_w = col_w.saturating_sub(4).max(1) as usize;
        // Rendering the editor records its hit-testing metadata.
        let editor_lines = self.editor.render(editor_inner_w, &self.styles).len() as u16;
        let suggestion_lines = self.editor.render_suggestions(6, &self.styles).len() as u16;

        let status = Rect {
            x: col_x,
            y: area.y + area.height.saturating_sub(1),
            width: col_w,
            height: 1,
        };
        let editor_height = (editor_lines + 2)
            .clamp(3, 12)
            .min(area.height.saturating_sub(2).max(3));
        let notice_height = u16::from(self.has_status_notice());
        let queue_height = if self.queued.is_empty() { 0 } else { 2 };
        let slash_height = suggestion_lines.min(7);
        let tabs_height: u16 =
            if !self.open_agent_tabs.is_empty() || self.active_agent_tab.is_some() {
                if area.height >= 10 { 2 } else { 1 }
            } else {
                0
            };
        let used = tabs_height
            .saturating_add(notice_height)
            .saturating_add(queue_height)
            .saturating_add(slash_height)
            .saturating_add(editor_height)
            .saturating_add(1);
        let transcript_height = area.height.saturating_sub(used).max(1);

        let mut y = area.y;
        let tabs = Rect {
            x: col_x,
            y,
            width: col_w,
            height: tabs_height,
        };
        y += tabs_height;
        let transcript = Rect {
            x: col_x,
            y,
            width: col_w,
            height: transcript_height,
        };
        y += transcript_height;
        let notice = Rect {
            x: col_x,
            y,
            width: col_w,
            height: notice_height,
        };
        y += notice_height;
        let queue = Rect {
            x: col_x,
            y,
            width: col_w,
            height: queue_height,
        };
        y += queue_height;
        let slash = Rect {
            x: col_x,
            y,
            width: col_w,
            height: slash_height,
        };
        y += slash_height;
        let editor = Rect {
            x: col_x,
            y,
            width: col_w,
            height: editor_height,
        };
        let editor_inner = Rect {
            x: editor.x + 2,
            y: editor.y + 1,
            width: editor.width.saturating_sub(4),
            height: editor.height.saturating_sub(2),
        };
        let (divider, sidebar_rect) = if two_pane {
            let divider = Rect {
                x: area.x + left_pane_w,
                y: area.y,
                width: 3,
                height: area.height,
            };
            let sidebar_rect = Rect {
                x: area.x + left_pane_w + 3,
                y: area.y,
                width: area.width.saturating_sub(left_pane_w + 3),
                height: area.height,
            };
            (Some(divider), Some(sidebar_rect))
        } else {
            (None, None)
        };
        let clamp_rect = |rect: Rect| -> Rect {
            let x = rect.x.max(area.x);
            let y = rect.y.max(area.y);
            let right = (rect.x + rect.width).min(area.x + area.width);
            let bottom = (rect.y + rect.height).min(area.y + area.height);
            Rect {
                x,
                y,
                width: right.saturating_sub(x),
                height: bottom.saturating_sub(y),
            }
        };
        Layout {
            full: area,
            header: Rect::default(),
            tabs: clamp_rect(tabs),
            transcript: clamp_rect(transcript),
            notice: clamp_rect(notice),
            queue: clamp_rect(queue),
            slash: clamp_rect(slash),
            editor: clamp_rect(editor),
            editor_inner: clamp_rect(editor_inner),
            status: clamp_rect(status),
            sidebar: sidebar_rect.map(clamp_rect),
            divider: divider.map(clamp_rect),
        }
    }

    pub(crate) fn draw_tabs(&mut self, frame: &mut Frame<'_>, layout: Layout) {
        if Layout::is_empty(layout.tabs) {
            return;
        }
        let styles = &self.styles;
        let width = layout.tabs.width as usize;
        let row = layout.tabs.y;
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut used = 0usize;

        // 1. Main conversation tab.
        let main_active = self.active_agent_tab.is_none();
        let main_glyph = if self.running {
            if styles.plain {
                "* "
            } else {
                spinner(self.spinner)
            }
        } else {
            ""
        };
        let main_text = if main_glyph.is_empty() {
            " Main ".to_string()
        } else if styles.plain {
            format!(" {main_glyph}Main ")
        } else {
            format!(" {main_glyph} Main ")
        };
        let main_w = display_width(&main_text);
        if used + main_w <= width {
            let start = layout.tabs.x + used as u16;
            let end = start + main_w as u16;
            let style = if main_active {
                styles.selected()
            } else {
                styles.muted()
            };
            spans.push(Span::styled(main_text, style));
            self.tab_hits.push(TabHit {
                row,
                start,
                end,
                action: TabAction::Main,
            });
            used += main_w;
        }

        // 2. Open sub-agent window tabs.
        let close_glyph = if styles.plain { "x" } else { "×" };
        for id in self.open_agent_tabs.clone() {
            let Some(agent) = self.agents.iter().find(|agent| agent.id == id) else {
                continue;
            };
            let is_active = self.active_agent_tab.as_deref() == Some(id.as_str());
            let sep = " ";
            if used + 1 >= width {
                break;
            }
            spans.push(Span::raw(sep));
            used += 1;

            let (icon, icon_style) = if agent.is_active() {
                (
                    if styles.plain {
                        "*"
                    } else {
                        spinner(self.spinner)
                    },
                    styles.amber(),
                )
            } else if agent.status == "done" {
                (if styles.plain { "+" } else { "✓" }, styles.sage())
            } else if agent.status == "failed" || agent.status == "cancelled" {
                (if styles.plain { "!" } else { "✗" }, styles.error())
            } else {
                (if styles.plain { "o" } else { "○" }, styles.dim())
            };

            let remaining = width.saturating_sub(used);
            if remaining < 8 {
                break;
            }
            let max_label = remaining.saturating_sub(6).min(20);
            let label = truncate(&self.agent_tab_label(agent), max_label);
            let body_text = format!(" {icon} {label} ");
            let close_text = format!("{close_glyph} ");
            let body_w = display_width(&body_text);
            let close_w = display_width(&close_text);
            if used + body_w + close_w > width {
                break;
            }

            let body_start = layout.tabs.x + used as u16;
            let body_end = body_start + body_w as u16;
            let close_start = body_end;
            let close_end = close_start + close_w as u16;

            let tab_style = if is_active {
                styles.selected()
            } else {
                styles.dim()
            };
            let tab_icon_style = if is_active { tab_style } else { icon_style };
            spans.push(Span::styled(" ".to_string(), tab_style));
            spans.push(Span::styled(icon.to_string(), tab_icon_style));
            spans.push(Span::styled(format!(" {label} "), tab_style));
            spans.push(Span::styled(
                close_text,
                if is_active { tab_style } else { styles.dim() },
            ));

            self.tab_hits.push(TabHit {
                row,
                start: body_start,
                end: body_end,
                action: TabAction::Agent(id.clone()),
            });
            self.tab_hits.push(TabHit {
                row,
                start: close_start,
                end: close_end,
                action: TabAction::CloseAgent(id),
            });
            used += body_w + close_w;
        }

        let mut lines = vec![Line::from(spans)];
        if layout.tabs.height >= 2 {
            let rule_ch = if styles.plain { "-" } else { "─" };
            lines.push(Line::from(Span::styled(
                rule_ch.repeat(width),
                styles.border(),
            )));
        }
        frame.render_widget(Paragraph::new(lines), layout.tabs);
    }

    pub(crate) fn draw_notice(&mut self, frame: &mut Frame<'_>, layout: Layout) {
        if Layout::is_empty(layout.notice) {
            return;
        }
        let styles = &self.styles;
        let width = layout.notice.width as usize;
        let line = if self.running {
            let spin = spinner(self.spinner);
            let msg = truncate(
                self.status.trim(),
                width.saturating_sub(display_width(spin) + 1),
            );
            Line::from(vec![
                Span::styled(format!("{spin} "), styles.amber()),
                Span::styled(msg, styles.muted()),
            ])
        } else if !self.attachments.is_empty() {
            let names: Vec<String> = self
                .attachments
                .iter()
                .map(|(name, _)| name.clone())
                .collect();
            let label = format!(
                "📎 {} image(s): {} · /attach clear",
                names.len(),
                names.join(", ")
            );
            Line::from(Span::styled(truncate(&label, width), styles.teal()))
        } else {
            Line::from(Span::styled(
                truncate(self.status.trim(), width),
                styles.muted(),
            ))
        };
        frame.render_widget(Paragraph::new(line), layout.notice);
    }

    pub(crate) fn draw_transcript(&mut self, frame: &mut Frame<'_>, layout: Layout) {
        if Layout::is_empty(layout.transcript) {
            return;
        }
        if let Some(active_id) = self.active_agent_tab.clone() {
            self.draw_subagent_window(frame, layout.transcript, &active_id);
            return;
        }
        let width = layout.transcript.width as usize;
        let lines = self.transcript_lines(width);
        let height = layout.transcript.height as usize;
        let max_scroll = lines.len().saturating_sub(height);
        let start = if self.follow_tail {
            max_scroll
        } else {
            self.transcript_scroll.min(max_scroll)
        };
        self.transcript_scroll = start;
        let visible: Vec<Line<'static>> = lines.into_iter().skip(start).take(height).collect();
        frame.render_widget(Paragraph::new(visible), layout.transcript);
    }

    pub(crate) fn draw_queue(&mut self, frame: &mut Frame<'_>, layout: Layout) {
        if Layout::is_empty(layout.queue) || self.queued.is_empty() {
            return;
        }
        let styles = &self.styles;
        let width = layout.queue.width as usize;
        let preview = |text: &str| truncate(&collapse_whitespace(text), 32);
        let mut items: Vec<String> = Vec::new();
        for (index, item) in self.queued.iter().take(2).enumerate() {
            items.push(format!("{}. \"{}\"", index + 1, preview(&item.text)));
        }
        let head = format!("Queued ({}):  {}", self.queued.len(), items.join("  ·  "));
        let mut hint = "^S steer  ·  /queue clear".to_string();
        if self.queued.len() > 2 {
            hint = format!("+{} more  ·  {hint}", self.queued.len() - 2);
        }
        let lines = vec![
            Line::from(Span::styled(truncate(&head, width), styles.dim())),
            Line::from(Span::styled(truncate(&hint, width), styles.dim())),
        ];
        frame.render_widget(Paragraph::new(lines), layout.queue);
    }

    pub(crate) fn draw_slash(&mut self, frame: &mut Frame<'_>, layout: Layout) {
        if Layout::is_empty(layout.slash) {
            return;
        }
        let lines = self.editor.render_suggestions(6, &self.styles);
        if lines.is_empty() {
            return;
        }
        frame.render_widget(Paragraph::new(lines), layout.slash);
    }

    pub(crate) fn draw_editor(&mut self, frame: &mut Frame<'_>, layout: Layout) {
        if Layout::is_empty(layout.editor) {
            return;
        }
        let active_subagent = self.active_agent_tab.as_ref().is_some_and(|id| {
            self.agents
                .iter()
                .any(|agent| &agent.id == id && agent.is_active())
        });
        let placeholder = if active_subagent {
            Some(if self.styles.plain {
                "Steer sub-agent | Esc returns to Main"
            } else {
                "Steer sub-agent · Esc returns to Main"
            })
        } else if self.running {
            Some(if self.styles.plain {
                "Steer with Enter... (Ctrl+Enter queues · Ctrl+C stops)"
            } else {
                "Steer with Enter… (Ctrl+Enter queues · Ctrl+C stops)"
            })
        } else if self.active_agent_tab.is_some() {
            Some(if self.styles.plain {
                "Viewing sub-agent | Esc returns to Main | Enter sends to Main"
            } else {
                "Viewing sub-agent · Esc returns to Main · Enter sends to Main"
            })
        } else {
            None
        };
        let lines = self.editor.render_with_placeholder(
            layout.editor_inner.width as usize,
            &self.styles,
            placeholder,
        );
        let border_style = if self.config.permission_mode == "yolo" {
            self.styles.coral()
        } else if self.running {
            self.styles.amber()
        } else if !self.editor.is_empty() {
            self.styles.accent()
        } else {
            self.styles.border()
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .padding(Padding::horizontal(1));
        frame.render_widget(Paragraph::new(lines).block(block), layout.editor);
    }

    pub(crate) fn draw_status(&mut self, frame: &mut Frame<'_>, layout: Layout) {
        if Layout::is_empty(layout.status) {
            return;
        }
        let styles = &self.styles;
        let mode_str = self.config.permission_mode.as_str();
        let mode_label = if mode_str == "yolo" {
            if styles.plain { "YOLO" } else { "YOLO !" }
        } else {
            mode_str
        };
        let mode_style = match mode_str {
            "yolo" => styles.status_alert(),
            "plan" => styles.teal(),
            "auto-edit" => styles.sage(),
            _ => styles.muted(),
        };

        let mut segments: Vec<(Vec<Span<'static>>, String, Option<StatusAction>)> = Vec::new();
        let model_text = truncate(&self.config.model, 28);
        let mut model_spans = vec![Span::styled(model_text.clone(), styles.status_accent())];
        let mut model_plain = model_text;
        if !self.config.reasoning_effort.is_empty() {
            let effort_part = format!(" ({})", self.config.reasoning_effort);
            model_spans.push(Span::styled(effort_part.clone(), styles.amber()));
            model_plain.push_str(&effort_part);
        }
        segments.push((model_spans, model_plain, Some(StatusAction::Model)));
        segments.push((
            vec![Span::styled(mode_label.to_string(), mode_style)],
            mode_label.to_string(),
            Some(StatusAction::Yolo),
        ));
        if self.super_yolo {
            let label = "SUPER YOLO !!".to_string();
            segments.push((
                vec![Span::styled(label.clone(), styles.status_alert())],
                label,
                Some(StatusAction::Yolo),
            ));
        }
        if self.config.max_cost_usd > 0.0 && self.budget_ratio >= self.config.budget_warn_ratio {
            let percent = (self.budget_ratio * 100.0).round() as i64;
            let label = format!("⚠ {percent}% budget");
            let style = if self.budget_ratio >= 1.0 {
                styles.status_alert()
            } else {
                styles.warn()
            };
            segments.push((vec![Span::styled(label.clone(), style)], label, None));
        }
        if let Some(git) = &self.sidebar.git
            && !git.branch.is_empty()
        {
            let branch = truncate(&git.branch, 20);
            segments.push((
                vec![Span::styled(branch.clone(), styles.sage())],
                branch,
                None,
            ));
        }
        if self.sidebar.tokens_per_sec > 0.0 {
            let speed = format_tokens_per_sec(self.sidebar.tokens_per_sec);
            segments.push((
                vec![Span::styled(speed.clone(), styles.amber())],
                speed,
                None,
            ));
        }
        if mode_str != "yolo" {
            let label = "^Y yolo".to_string();
            segments.push((
                vec![Span::styled(label.clone(), styles.info())],
                label,
                Some(StatusAction::Yolo),
            ));
        }
        {
            let label = "^B panel".to_string();
            segments.push((
                vec![Span::styled(label.clone(), styles.info())],
                label,
                Some(StatusAction::Panel),
            ));
        }
        if !self.queued.is_empty() {
            let label = format!("{} queued", self.queued.len());
            segments.push((
                vec![Span::styled(label.clone(), styles.warn())],
                label,
                Some(StatusAction::Queue),
            ));
        }
        let scrolled_up = if self.active_agent_tab.is_some() {
            !self.subagent_follow_tail
        } else {
            !self.follow_tail
        };
        if scrolled_up {
            let label = "↓ scrolled up".to_string();
            segments.push((
                vec![Span::styled(label.clone(), styles.warn())],
                label,
                Some(StatusAction::Bottom),
            ));
        }

        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut used_width = 0usize;
        let mut hits = Vec::new();
        for (index, (seg_spans, plain_text, action)) in segments.into_iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled(" · ".to_string(), styles.dim()));
                used_width += 3;
            }
            let start = layout.status.x as usize + used_width;
            let seg_w = display_width(&plain_text);
            spans.extend(seg_spans);
            used_width += seg_w;
            let end = layout.status.x as usize + used_width;
            if let Some(action) = action {
                hits.push(StatusHit {
                    start: start as u16,
                    end: end as u16,
                    action,
                });
            }
        }
        self.status_hits = hits;
        let pad = (layout.status.width as usize).saturating_sub(used_width);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), styles.status_value()));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), layout.status);
    }

    pub(crate) fn draw_sidebar(&mut self, frame: &mut Frame<'_>, divider: Rect, rect: Rect) {
        if Layout::is_empty(rect) {
            return;
        }
        let styles = &self.styles;
        let divider_lines = sidebar::render_divider(rect.height as usize, styles);
        frame.render_widget(Paragraph::new(divider_lines), divider);
        self.sidebar.running = self.running;
        self.sidebar.using_tools = self.sidebar.using_tools && self.running;
        self.sidebar.agents = self.agents.clone();
        self.sidebar.agent_focus = self.agent_focus;
        self.sidebar.active_agent_id = self.active_agent_tab.clone();
        self.sidebar.active_secs = self
            .turn_started
            .map(|started| started.elapsed().as_secs())
            .unwrap_or(0);
        let (lines, targets) = sidebar::render_with_targets(
            &self.sidebar,
            rect.width as usize,
            rect.height as usize,
            styles,
            self.spinner,
        );
        self.sidebar_hits = targets
            .into_iter()
            .map(|(row, target)| SidebarHit {
                row,
                target,
                start: rect.x,
                end: rect.x + rect.width,
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), rect);
    }

    pub(crate) fn draw_overlays(&mut self, frame: &mut Frame<'_>, area: Rect) {
        // Keep modals centered inside the main workspace pane when the right
        // sidebar is visible so they never half-slice into the sidebar while
        // the full-screen scrim elevates them cleanly above the entire UI.
        let host_area = match self.layout.divider {
            Some(divider) if divider.x > area.x.saturating_add(40) => Rect {
                x: area.x,
                y: area.y,
                width: divider.x.saturating_sub(area.x),
                height: area.height,
            },
            _ => area,
        };
        let inner_w = modal_inner_width(host_area);
        let inner_rows = modal_inner_rows(host_area);
        if let Some(pending) = &mut self.approval {
            let view = pending.card.view(inner_w, &self.styles);
            draw_panel_in(frame, area, host_area, &view, None, &self.styles);
            return;
        }
        if let Some(pending) = &mut self.ask {
            let view = pending.card.view(inner_w, &self.styles);
            draw_panel_in(frame, area, host_area, &view, None, &self.styles);
            return;
        }
        if self.modal.is_some() {
            let (view, scroll) = match self.modal.as_mut() {
                Some(modal) => {
                    let view = modal.view(inner_w, inner_rows, &self.styles);
                    let scroll = match modal {
                        Modal::Changelog(text) | Modal::Diff(text) => text.scroll_info(),
                        Modal::Stats(stats) => stats.scroll_info(),
                        _ => None,
                    };
                    (view, scroll)
                }
                None => return,
            };
            draw_panel_in(frame, area, host_area, &view, scroll, &self.styles);
        }
    }
}
