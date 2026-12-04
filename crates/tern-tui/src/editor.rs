//! The multiline prompt editor.
//!
//! A small, terminal-state-free text buffer with soft wrapping, history,
//! reverse history search, kill/yank, slash-command completion and mouse
//! positioning. Every key handling path is an explicit method so the widget
//! stays trivially testable and can never block the event loop.
//!
//! Ported from Go's `internal/tui/editor.go`.

use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

use crate::styles::Styles;
use crate::util::display_width;

/// Maximum number of editor rows rendered before the buffer scrolls.
pub const MAX_EDITOR_ROWS: usize = 8;

/// One rendered visual row of the editor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RowSpan {
    start: usize,
    end: usize,
    has_cursor: bool,
    cursor_col: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct HistorySearch {
    query: String,
    origin: Vec<char>,
    index: usize,
}

/// The prompt editor.
#[derive(Debug, Clone, Default)]
pub struct Editor {
    text: Vec<char>,
    cursor: usize,

    history: Vec<String>,
    hist_index: usize,
    draft: Vec<char>,
    browsing: bool,
    cursor_moved: bool,
    kill_buffer: String,

    search: Option<HistorySearch>,

    selection: Option<(usize, usize)>,

    suggestions: Vec<String>,
    suggestion_descriptions: Vec<String>,
    suggestion_index: usize,
    suggestion_token: String,
    ghost: String,

    // Layout metadata recorded by the last render, used for mouse hit-testing.
    rows: Vec<RowSpan>,
    top_offset: usize,
    prefix_width: usize,
    wrap_width: usize,
    truncated_top: bool,
}

impl Editor {
    /// Creates an empty editor.
    pub fn new() -> Self {
        Self {
            hist_index: 0,
            wrap_width: 80,
            ..Self::default()
        }
    }

    // ------------------------------------------------------------------
    // Buffer
    // ------------------------------------------------------------------

    /// The current buffer.
    pub fn value(&self) -> String {
        self.text.iter().collect()
    }

    /// Replaces the buffer and places the cursor at the end.
    pub fn set_value(&mut self, value: &str) {
        self.text = value.chars().collect();
        self.cursor = self.text.len();
        self.clear_suggestions();
        self.ghost.clear();
        self.clear_selection();
        self.reset_history_nav();
    }

    /// Clears the buffer, selection and completion state.
    pub fn reset(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.kill_buffer.clear();
        self.clear_suggestions();
        self.ghost.clear();
        self.clear_selection();
        self.search = None;
        self.reset_history_nav();
    }

    /// Whether the buffer only contains whitespace.
    pub fn is_empty(&self) -> bool {
        self.value().trim().is_empty()
    }

    /// The number of characters in the buffer.
    pub fn len(&self) -> usize {
        self.text.len()
    }

    /// Whether the buffer has no characters.
    pub fn is_blank(&self) -> bool {
        self.text.is_empty()
    }

    /// The cursor offset in characters.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Moves the cursor to `position`, clamped to the buffer bounds.
    pub fn set_cursor(&mut self, position: usize) {
        self.cursor = position.min(self.text.len());
        self.note_cursor_move();
    }

    /// The number of logical lines.
    pub fn line_count(&self) -> usize {
        self.text.iter().filter(|ch| **ch == '\n').count() + 1
    }

    /// The zero-based logical line containing the cursor.
    pub fn cursor_line(&self) -> usize {
        self.text[..self.cursor.min(self.text.len())]
            .iter()
            .filter(|ch| **ch == '\n')
            .count()
    }

    /// Inserts `text` at the cursor.
    pub fn insert_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.delete_selection();
        let normalized = text.replace("\r\n", "\n");
        let chars: Vec<char> = normalized.chars().collect();
        let tail = self.text.split_off(self.cursor);
        self.text.extend(chars.iter().copied());
        self.cursor += chars.len();
        self.text.extend(tail);
        self.reset_history_nav();
        self.clear_suggestions();
    }

    /// Inserts a newline at the cursor.
    pub fn insert_newline(&mut self) {
        self.insert_str("\n");
    }

    fn delete_range(&mut self, start: usize, end: usize) -> String {
        let start = start.min(self.text.len());
        let end = end.min(self.text.len()).max(start);
        let removed: String = self.text[start..end].iter().collect();
        self.text.drain(start..end);
        self.cursor = start;
        removed
    }

    /// Deletes the active selection, if any. Reports whether anything changed.
    pub fn delete_selection(&mut self) -> bool {
        let Some((lo, hi)) = self.selection_bounds() else {
            return false;
        };
        self.delete_range(lo, hi);
        self.clear_selection();
        self.reset_history_nav();
        self.clear_suggestions();
        true
    }

    /// Deletes the character before the cursor (or the selection).
    pub fn backspace(&mut self) {
        if self.delete_selection() {
            return;
        }
        if self.cursor == 0 {
            return;
        }
        self.delete_range(self.cursor - 1, self.cursor);
        self.reset_history_nav();
        self.clear_suggestions();
    }

    /// Deletes the character under the cursor (or the selection).
    pub fn delete_forward(&mut self) {
        if self.delete_selection() {
            return;
        }
        if self.cursor >= self.text.len() {
            return;
        }
        self.delete_range(self.cursor, self.cursor + 1);
        self.reset_history_nav();
        self.clear_suggestions();
    }

    // ------------------------------------------------------------------
    // Selection
    // ------------------------------------------------------------------

    /// The active selection as `(start, end)`.
    pub fn selection(&self) -> Option<(usize, usize)> {
        self.selection_bounds()
    }

    /// Starts or replaces the selection.
    pub fn set_selection(&mut self, anchor: usize, head: usize) {
        let anchor = anchor.min(self.text.len());
        let head = head.min(self.text.len());
        self.selection = if anchor == head {
            None
        } else {
            Some((anchor, head))
        };
    }

    /// Clears the selection.
    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    /// Selects the whole buffer.
    pub fn select_all(&mut self) {
        self.set_selection(0, self.text.len());
        self.cursor = self.text.len();
    }

    /// The selected substring, if any.
    pub fn selected_text(&self) -> String {
        match self.selection_bounds() {
            Some((lo, hi)) => self.text[lo..hi].iter().collect(),
            None => String::new(),
        }
    }

    fn selection_bounds(&self) -> Option<(usize, usize)> {
        let (anchor, head) = self.selection?;
        let lo = anchor.min(head).min(self.text.len());
        let hi = anchor.max(head).min(self.text.len());
        if lo >= hi { None } else { Some((lo, hi)) }
    }

    // ------------------------------------------------------------------
    // Movement
    // ------------------------------------------------------------------

    fn note_cursor_move(&mut self) {
        if self.browsing {
            self.cursor_moved = true;
        }
    }

    /// Moves one character left.
    pub fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
        self.note_cursor_move();
    }

    /// Moves one character right.
    pub fn move_right(&mut self) {
        if self.cursor < self.text.len() {
            self.cursor += 1;
        }
        self.note_cursor_move();
    }

    /// Moves to the previous word boundary.
    pub fn move_word_left(&mut self) {
        let mut index = self.cursor;
        while index > 0 && self.text[index - 1].is_whitespace() {
            index -= 1;
        }
        while index > 0 && is_word_char(self.text[index - 1]) {
            index -= 1;
        }
        self.cursor = index;
        self.note_cursor_move();
    }

    /// Moves to the next word boundary.
    pub fn move_word_right(&mut self) {
        let mut index = self.cursor;
        while index < self.text.len() && is_word_char(self.text[index]) {
            index += 1;
        }
        while index < self.text.len() && self.text[index].is_whitespace() {
            index += 1;
        }
        self.cursor = index;
        self.note_cursor_move();
    }

    /// Moves to the start of the current line.
    pub fn move_line_start(&mut self) {
        self.cursor = self.line_start();
        self.note_cursor_move();
    }

    /// Moves to the end of the current line.
    pub fn move_line_end(&mut self) {
        self.cursor = self.line_end();
        self.note_cursor_move();
    }

    /// Moves to the start of the buffer.
    pub fn move_buffer_start(&mut self) {
        self.cursor = 0;
        self.note_cursor_move();
    }

    /// Moves to the end of the buffer.
    pub fn move_buffer_end(&mut self) {
        self.cursor = self.text.len();
        self.note_cursor_move();
    }

    /// Moves up one visual row, falling back to history on the first row.
    /// Returns `true` when history handled the key.
    pub fn move_up(&mut self) -> bool {
        if self.browsing && !self.cursor_moved {
            return self.history_prev();
        }
        let rows = self.visual_rows();
        if rows.is_empty() {
            return self.history_prev();
        }
        let row = self.current_row(&rows);
        if row > 0 {
            let column = self.cursor.saturating_sub(rows[row].0);
            let (start, end) = rows[row - 1];
            self.cursor = (start + column).min(end);
            self.note_cursor_move();
            return false;
        }
        self.history_prev()
    }

    /// Moves down one visual row, falling back to history on the last row.
    pub fn move_down(&mut self) -> bool {
        if self.browsing && !self.cursor_moved {
            return self.history_next();
        }
        let rows = self.visual_rows();
        if rows.is_empty() {
            return self.history_next();
        }
        let row = self.current_row(&rows);
        if row + 1 < rows.len() {
            let column = self.cursor.saturating_sub(rows[row].0);
            let (start, end) = rows[row + 1];
            self.cursor = (start + column).min(end);
            self.note_cursor_move();
            return false;
        }
        self.history_next()
    }

    // ------------------------------------------------------------------
    // Deletion and kill/yank
    // ------------------------------------------------------------------

    /// Deletes the previous word, saving it to the kill buffer.
    pub fn delete_word_backward(&mut self) {
        let mut start = self.cursor;
        while start > 0 && self.text[start - 1].is_whitespace() {
            start -= 1;
        }
        while start > 0 && is_word_char(self.text[start - 1]) {
            start -= 1;
        }
        if start == self.cursor {
            return;
        }
        self.kill_buffer = self.delete_range(start, self.cursor);
        self.reset_history_nav();
    }

    /// Deletes the next word, saving it to the kill buffer.
    pub fn delete_word_forward(&mut self) {
        let mut end = self.cursor;
        while end < self.text.len() && is_word_char(self.text[end]) {
            end += 1;
        }
        while end < self.text.len() && self.text[end].is_whitespace() {
            end += 1;
        }
        if end == self.cursor {
            return;
        }
        self.kill_buffer = self.delete_range(self.cursor, end);
        self.reset_history_nav();
    }

    /// Deletes from the cursor to the start of the line (kill).
    pub fn delete_to_line_start(&mut self) {
        let start = self.line_start();
        if start == self.cursor {
            return;
        }
        self.kill_buffer = self.delete_range(start, self.cursor);
        self.reset_history_nav();
    }

    /// Deletes from the cursor to the end of the line (kill).
    pub fn delete_to_line_end(&mut self) {
        let end = self.line_end();
        if end == self.cursor {
            return;
        }
        self.kill_buffer = self.delete_range(self.cursor, end);
        self.reset_history_nav();
    }

    /// The current kill buffer.
    pub fn kill_buffer(&self) -> &str {
        &self.kill_buffer
    }

    /// Inserts the kill buffer at the cursor.
    pub fn yank(&mut self) {
        if self.kill_buffer.is_empty() {
            return;
        }
        let buffer = self.kill_buffer.clone();
        self.insert_str(&buffer);
    }

    fn line_start(&self) -> usize {
        let mut index = self.cursor;
        while index > 0 && self.text[index - 1] != '\n' {
            index -= 1;
        }
        index
    }

    fn line_end(&self) -> usize {
        let mut index = self.cursor;
        while index < self.text.len() && self.text[index] != '\n' {
            index += 1;
        }
        index
    }

    // ------------------------------------------------------------------
    // History
    // ------------------------------------------------------------------

    /// Records a submitted prompt. Consecutive duplicates are ignored.
    pub fn add_history(&mut self, entry: &str) -> bool {
        let entry = entry.trim();
        if entry.is_empty() {
            return false;
        }
        let mut added = false;
        if self.history.last().map(String::as_str) != Some(entry) {
            self.history.push(entry.to_string());
            if self.history.len() > 500 {
                self.history.remove(0);
            }
            added = true;
        }
        self.reset_history_nav();
        added
    }

    /// Replaces the in-memory history.
    pub fn set_history(&mut self, items: Vec<String>) {
        self.history.clear();
        for item in items {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            if self.history.last().map(String::as_str) == Some(item) {
                continue;
            }
            self.history.push(item.to_string());
        }
        if self.history.len() > 500 {
            let excess = self.history.len() - 500;
            self.history.drain(..excess);
        }
        self.reset_history_nav();
    }

    /// The recorded prompts.
    pub fn history(&self) -> &[String] {
        &self.history
    }

    fn reset_history_nav(&mut self) {
        self.hist_index = self.history.len();
        self.draft.clear();
        self.browsing = false;
        self.cursor_moved = false;
    }

    /// Recalls the previous history entry.
    pub fn history_prev(&mut self) -> bool {
        if self.history.is_empty() {
            return false;
        }
        if self.hist_index == self.history.len() {
            self.draft = self.text.clone();
        }
        if self.hist_index > 0 {
            self.hist_index -= 1;
        }
        let entry = self.history[self.hist_index].clone();
        self.set_text_from_history(&entry);
        self.browsing = true;
        self.cursor_moved = false;
        true
    }

    /// Recalls the next history entry or restores the draft.
    pub fn history_next(&mut self) -> bool {
        if self.history.is_empty() || self.hist_index >= self.history.len() {
            return false;
        }
        self.hist_index += 1;
        if self.hist_index == self.history.len() {
            let draft = self.draft.clone();
            self.text = draft;
            self.cursor = self.text.len();
            self.browsing = false;
            self.cursor_moved = false;
        } else {
            let entry = self.history[self.hist_index].clone();
            self.set_text_from_history(&entry);
            self.browsing = true;
            self.cursor_moved = false;
        }
        true
    }

    fn set_text_from_history(&mut self, value: &str) {
        self.text = value.chars().collect();
        self.cursor = self.text.len();
        self.clear_suggestions();
    }

    // ------------------------------------------------------------------
    // Reverse history search (Ctrl+R)
    // ------------------------------------------------------------------

    /// Starts (or advances) incremental reverse history search.
    pub fn start_search(&mut self) {
        if self.search.is_some() {
            self.next_search();
            return;
        }
        self.search = Some(HistorySearch {
            query: String::new(),
            origin: self.text.clone(),
            index: self.history.len(),
        });
    }

    /// Whether reverse search is active.
    pub fn search_active(&self) -> bool {
        self.search.is_some()
    }

    /// The current reverse-search query.
    pub fn search_query(&self) -> &str {
        self.search.as_ref().map(|s| s.query.as_str()).unwrap_or("")
    }

    /// Appends to the search query and selects the newest match.
    pub fn update_search(&mut self, change: &str) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        search.query.push_str(change);
        search.index = self.history.len();
        self.find_search_match();
    }

    /// Removes the last query character.
    pub fn search_backspace(&mut self) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        if search.query.pop().is_none() {
            return;
        }
        search.index = self.history.len();
        self.find_search_match();
    }

    /// Selects the next older match.
    pub fn next_search(&mut self) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        if search.index == 0 {
            return;
        }
        search.index -= 1;
        self.find_search_match();
    }

    fn find_search_match(&mut self) {
        let Some(search) = self.search.as_ref() else {
            return;
        };
        let query = search.query.to_lowercase();
        let mut index = search.index.min(self.history.len());
        let found = loop {
            if index == 0 {
                break None;
            }
            index -= 1;
            if query.is_empty() || self.history[index].to_lowercase().contains(&query) {
                break Some(index);
            }
        };
        if let Some(index) = found {
            if let Some(search) = self.search.as_mut() {
                search.index = index;
            }
            let entry = self.history[index].clone();
            self.set_text_from_history(&entry);
        }
    }

    /// Accepts the selected entry and closes the search.
    pub fn accept_search(&mut self) {
        self.search = None;
        self.reset_history_nav();
    }

    /// Restores the pre-search buffer and closes the search.
    pub fn cancel_search(&mut self) {
        if let Some(search) = self.search.take() {
            self.text = search.origin;
            self.cursor = self.text.len();
        }
        self.reset_history_nav();
    }

    // ------------------------------------------------------------------
    // Tokens and completion
    // ------------------------------------------------------------------

    /// The whitespace-delimited token around the cursor.
    pub fn token_at_cursor(&self) -> (usize, usize, String) {
        let mut start = self.cursor;
        while start > 0 && !self.text[start - 1].is_whitespace() {
            start -= 1;
        }
        let mut end = self.cursor;
        while end < self.text.len() && !self.text[end].is_whitespace() {
            end += 1;
        }
        (start, end, self.text[start..end].iter().collect())
    }

    /// Replaces `[start, end)` with `replacement` and places the cursor after it.
    pub fn replace_range(&mut self, start: usize, end: usize, replacement: &str) {
        let start = start.min(self.text.len());
        let end = end.min(self.text.len()).max(start);
        self.text.drain(start..end);
        let chars: Vec<char> = replacement.chars().collect();
        let tail = self.text.split_off(start);
        self.text.extend(chars.iter().copied());
        self.cursor = self.text.len();
        self.text.extend(tail);
        self.clear_suggestions();
        self.reset_history_nav();
    }

    /// Stores completion candidates.
    pub fn set_suggestions(&mut self, token: &str, items: Vec<String>, index: usize) {
        self.suggestion_token = token.to_string();
        self.suggestion_index = index.min(items.len().saturating_sub(1));
        self.suggestions = items;
        self.suggestion_descriptions.clear();
    }

    /// Stores optional descriptions parallel to [`Self::suggestions`].
    pub fn set_suggestion_descriptions(&mut self, descriptions: Vec<String>) {
        self.suggestion_descriptions = descriptions;
    }

    /// The current completion candidates.
    pub fn suggestions(&self) -> &[String] {
        &self.suggestions
    }

    /// The selected completion index.
    pub fn suggestion_index(&self) -> usize {
        self.suggestion_index
    }

    /// Selects a completion candidate.
    pub fn set_suggestion_index(&mut self, index: usize) {
        if self.suggestions.is_empty() {
            self.suggestion_index = 0;
        } else {
            self.suggestion_index = index % self.suggestions.len();
        }
    }

    /// The token the candidates were computed for.
    pub fn suggestion_token(&self) -> &str {
        &self.suggestion_token
    }

    /// Clears the completion candidates.
    pub fn clear_suggestions(&mut self) {
        self.suggestions.clear();
        self.suggestion_descriptions.clear();
        self.suggestion_index = 0;
        self.suggestion_token.clear();
    }

    /// Sets the inline completion suffix.
    pub fn set_ghost(&mut self, ghost: &str) {
        self.ghost = ghost.to_string();
    }

    /// The inline completion suffix.
    pub fn ghost(&self) -> &str {
        &self.ghost
    }

    // ------------------------------------------------------------------
    // Layout
    // ------------------------------------------------------------------

    /// Maps a `(row, column)` inside the rendered editor to the closest buffer
    /// offset. Returns 0 when the editor has not been rendered yet.
    pub fn offset_at(&self, local_row: usize, local_column: usize) -> usize {
        if self.text.is_empty() || self.rows.is_empty() {
            return 0;
        }
        if local_row < self.top_offset {
            return self.rows[0].start;
        }
        let row_index = local_row - self.top_offset;
        if row_index >= self.rows.len() {
            return self.rows.last().map(|row| row.end).unwrap_or(0);
        }
        let row = self.rows[row_index];
        let column = local_column.saturating_sub(self.prefix_width);
        if column == 0 {
            return row.start;
        }
        let mut width = 0usize;
        for (offset, ch) in self.text[row.start..row.end].iter().enumerate() {
            let ch_width = ch.width().unwrap_or(1).max(1);
            if column < width + ch_width {
                return row.start + offset;
            }
            width += ch_width;
        }
        row.end
    }

    fn visual_rows(&self) -> Vec<(usize, usize)> {
        let width = self.wrap_width.max(4);
        let mut rows = Vec::new();
        let mut line_start = 0usize;
        let mut index = 0usize;
        while index <= self.text.len() {
            let at_end = index == self.text.len();
            if at_end || self.text[index] == '\n' {
                for (start, end) in soft_wrap(&self.text[line_start..index], width) {
                    rows.push((line_start + start, line_start + end));
                }
                if at_end {
                    break;
                }
                line_start = index + 1;
            }
            index += 1;
        }
        rows
    }

    fn current_row(&self, rows: &[(usize, usize)]) -> usize {
        let last = rows.len().saturating_sub(1);
        for (index, (start, end)) in rows.iter().enumerate() {
            let at_line_end =
                self.cursor == *end && (index == last || self.text.get(*end) == Some(&'\n'));
            if self.cursor >= *start && (self.cursor < *end || at_line_end) {
                return index;
            }
        }
        last
    }

    /// Renders the editor to `width` cells and records hit-testing metadata.
    pub fn render(&mut self, width: usize, styles: &Styles) -> Vec<Line<'static>> {
        self.render_with_placeholder(width, styles, None)
    }

    /// Renders the editor with an optional custom empty-state placeholder.
    pub fn render_with_placeholder(
        &mut self,
        width: usize,
        styles: &Styles,
        custom_placeholder: Option<&str>,
    ) -> Vec<Line<'static>> {
        let width = width.max(8);
        let prefix = if styles.plain { "> " } else { "❯ " };
        self.prefix_width = display_width(prefix);
        self.wrap_width = width.saturating_sub(self.prefix_width).max(4);
        self.rows.clear();
        let mut lines: Vec<Line<'static>> = Vec::new();

        if let Some(search) = &self.search {
            let label = format!("(reverse-i-search)`{}`: ", search.query);
            lines.push(Line::from(vec![
                Span::styled(label, styles.info()),
                Span::styled(self.value(), styles.text()),
            ]));
        }

        let prompt_style = if styles.plain {
            ratatui::style::Style::default()
        } else {
            styles.prompt()
        };

        if self.text.is_empty() {
            self.top_offset = lines.len();
            let placeholder = custom_placeholder.unwrap_or(if styles.plain {
                "Ask tern anything... (/help for commands)"
            } else {
                "Ask tern anything… (/help for commands)"
            });
            lines.push(Line::from(vec![
                Span::styled(prefix, prompt_style),
                Span::styled(placeholder.to_string(), styles.placeholder()),
            ]));
            return lines;
        }

        let rows = self.visual_rows();
        let cursor_row = self.current_row(&rows);
        let (window_start, window_end) = if rows.len() > MAX_EDITOR_ROWS {
            let half = MAX_EDITOR_ROWS / 2;
            let start = cursor_row.saturating_sub(half);
            let start = start.min(rows.len() - MAX_EDITOR_ROWS);
            (start, start + MAX_EDITOR_ROWS)
        } else {
            (0, rows.len())
        };
        self.truncated_top = window_start > 0;
        if self.truncated_top {
            lines.push(Line::from(Span::styled("  …", styles.dim())));
        }
        self.top_offset = lines.len();

        let selection = self.selection_bounds();

        for (index, (start, end)) in rows
            .iter()
            .enumerate()
            .skip(window_start)
            .take(window_end - window_start)
        {
            let (start, end) = (*start, *end);
            let is_first_row = index == 0;
            let has_cursor = index == cursor_row;
            let cursor_column = self.cursor.saturating_sub(start);
            self.rows.push(RowSpan {
                start,
                end,
                has_cursor,
                cursor_col: cursor_column,
            });

            let mut spans: Vec<Span<'static>> = Vec::new();
            let row_prefix = if is_first_row { prefix } else { "  " };
            spans.push(Span::styled(
                row_prefix.to_string(),
                if styles.plain {
                    ratatui::style::Style::default()
                } else {
                    prompt_style
                },
            ));

            let mut column = 0usize;
            let mut cursor_drawn = false;
            for (offset, ch) in self
                .text
                .iter()
                .enumerate()
                .take(end)
                .skip(start)
                .map(|(offset, ch)| (offset, *ch))
            {
                let selected = selection
                    .map(|(lo, hi)| offset >= lo && offset < hi)
                    .unwrap_or(false);
                let is_cursor = has_cursor && column == cursor_column;
                let mut style = if selected {
                    styles.selection()
                } else {
                    ratatui::style::Style::default()
                };
                if is_cursor {
                    style = style.patch(styles.cursor());
                    cursor_drawn = true;
                }
                if styles.plain && is_cursor {
                    spans.push(Span::styled("|", style));
                }
                let text = if styles.plain && selected {
                    format!("[{ch}]")
                } else {
                    ch.to_string()
                };
                spans.push(Span::styled(text, style));
                column += ch.width().unwrap_or(1).max(1);
            }
            if has_cursor && !cursor_drawn {
                if styles.plain {
                    spans.push(Span::styled("|", ratatui::style::Style::default()));
                } else {
                    spans.push(Span::styled(" ", styles.cursor()));
                }
            }

            // Ghost completion is shown only at the cursor's line end.
            if has_cursor && !self.ghost.is_empty() && !styles.plain {
                let used: usize = spans.iter().map(|s| display_width(&s.content)).sum();
                let remaining = width.saturating_sub(used);
                if remaining > 0 {
                    let ghost = crate::util::truncate(&self.ghost, remaining);
                    spans.push(Span::styled(ghost, styles.placeholder()));
                }
            }

            lines.push(Line::from(spans));
        }

        lines
    }

    /// Renders the completion popup (`max` visible rows), keeping the selected
    /// item centered inside a sliding window so scrolling never goes out of frame.
    pub fn render_suggestions(&self, max: usize, styles: &Styles) -> Vec<Line<'static>> {
        if self.suggestions.is_empty() {
            return Vec::new();
        }
        let max = max.max(1);
        let total = self.suggestions.len();
        let selected_idx = self.suggestion_index.min(total.saturating_sub(1));
        let (start, end) = crate::util::window_range(total, selected_idx, max);
        let has_desc = !self.suggestion_descriptions.is_empty();
        let mut lines = Vec::new();
        for (index, item) in self.suggestions.iter().enumerate().take(end).skip(start) {
            let selected = index == selected_idx;
            let marker = if selected {
                if styles.plain { "> " } else { "▸ " }
            } else {
                "  "
            };
            let style = if selected {
                styles.selected()
            } else {
                styles.dim()
            };
            if has_desc {
                let desc = self
                    .suggestion_descriptions
                    .get(index)
                    .map(String::as_str)
                    .unwrap_or("");
                let name = format!("/{item}");
                let pad = 14usize.saturating_sub(display_width(&name)).max(2);
                let mut spans = vec![
                    Span::styled(format!("{marker}{name}"), style),
                    Span::styled(" ".repeat(pad), styles.dim()),
                ];
                if !desc.is_empty() {
                    let desc_style = if selected {
                        styles.muted()
                    } else {
                        styles.dim()
                    };
                    spans.push(Span::styled(desc.to_string(), desc_style));
                }
                lines.push(Line::from(spans));
            } else {
                lines.push(Line::from(Span::styled(format!("{marker}{item}"), style)));
            }
        }
        if total > max {
            let up_hint = if start > 0 { "↑ " } else { "" };
            let down_hint = if end < total { " ↓" } else { "" };
            let footer = format!(
                "  {up_hint}{}–{} of {total}{down_hint} · ↑↓ scroll · Tab complete",
                start + 1,
                end
            );
            lines.push(Line::from(Span::styled(footer, styles.dim())));
        }
        lines
    }

    /// Whether the last render scrolled the buffer.
    pub fn is_scrolled(&self) -> bool {
        self.truncated_top
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Soft-wraps `chars` into character ranges of at most `width` cells,
/// preferring word boundaries.
fn soft_wrap(chars: &[char], width: usize) -> Vec<(usize, usize)> {
    if chars.is_empty() {
        return vec![(0, 0)];
    }
    let width = width.max(2);
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        let mut column = 0usize;
        let mut last_space: Option<usize> = None;
        let mut end = start;
        while end < chars.len() {
            let ch = chars[end];
            let ch_width = ch.width().unwrap_or(1).max(1);
            if column + ch_width > width && end > start {
                break;
            }
            if ch == ' ' || ch == '\t' {
                last_space = Some(end);
            }
            column += ch_width;
            end += 1;
        }
        if end < chars.len()
            && let Some(space) = last_space
            && space > start
        {
            end = space + 1;
        }
        out.push((start, end));
        start = end;
    }
    if out.is_empty() {
        out.push((0, 0));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::styles::Styles;

    #[test]
    fn inserts_and_deletes_text() {
        let mut editor = Editor::new();
        editor.insert_str("hello");
        assert_eq!(editor.value(), "hello");
        assert_eq!(editor.cursor(), 5);
        editor.backspace();
        assert_eq!(editor.value(), "hell");
        editor.move_left();
        editor.delete_forward();
        assert_eq!(editor.value(), "hel");
        editor.insert_str("p\nworld");
        assert_eq!(editor.value(), "help\nworld");
        assert_eq!(editor.line_count(), 2);
        assert_eq!(editor.cursor_line(), 1);
    }

    #[test]
    fn word_and_line_movement() {
        let mut editor = Editor::new();
        editor.set_value("alpha beta\ngamma");
        editor.move_buffer_start();
        editor.move_word_right();
        assert_eq!(editor.cursor(), 6);
        editor.move_word_left();
        assert_eq!(editor.cursor(), 0);
        editor.move_line_end();
        assert_eq!(editor.cursor(), 10);
        editor.move_line_start();
        assert_eq!(editor.cursor(), 0);
        editor.move_down();
        assert_eq!(editor.cursor(), 11);
    }

    #[test]
    fn kill_and_yank_round_trip() {
        let mut editor = Editor::new();
        editor.set_value("hello world");
        editor.delete_word_backward();
        assert_eq!(editor.value(), "hello ");
        assert_eq!(editor.kill_buffer(), "world");
        editor.yank();
        assert_eq!(editor.value(), "hello world");

        editor.set_value("one\ntwo");
        editor.move_line_start();
        editor.delete_to_line_end();
        assert_eq!(editor.value(), "one\n");
        editor.yank();
        assert_eq!(editor.value(), "one\ntwo");
    }

    #[test]
    fn history_navigation_restores_draft() {
        let mut editor = Editor::new();
        editor.add_history("first");
        editor.add_history("second");
        editor.add_history("second");
        assert_eq!(editor.history(), ["first", "second"]);

        editor.set_value("draft");
        assert!(editor.history_prev());
        assert_eq!(editor.value(), "second");
        assert!(editor.history_prev());
        assert_eq!(editor.value(), "first");
        assert!(editor.history_next());
        assert_eq!(editor.value(), "second");
        assert!(editor.history_next());
        assert_eq!(editor.value(), "draft");
        assert!(!editor.history_next());
    }

    #[test]
    fn move_up_on_first_row_steps_into_history() {
        let mut editor = Editor::new();
        editor.add_history("older");
        editor.set_value("current");
        let handled = editor.move_up();
        assert!(handled);
        assert_eq!(editor.value(), "older");
    }

    #[test]
    fn multiline_up_down_navigates_rows_first() {
        let mut editor = Editor::new();
        editor.add_history("history");
        editor.set_value("line1\nline2");
        editor.render(40, &Styles::plain());
        editor.move_buffer_start();
        assert!(!editor.move_down());
        assert_eq!(editor.cursor(), 6);
        assert!(!editor.move_up());
        assert_eq!(editor.cursor(), 0);
        // On the first row, up now falls back to history.
        assert!(editor.move_up());
        assert_eq!(editor.value(), "history");
    }

    #[test]
    fn reverse_search_selects_matching_history() {
        let mut editor = Editor::new();
        editor.set_history(vec!["alpha".into(), "beta".into(), "gamma".into()]);
        editor.set_value("draft");
        editor.start_search();
        editor.update_search("a");
        assert!(editor.search_active());
        assert_eq!(editor.search_query(), "a");
        assert_eq!(editor.value(), "gamma");
        editor.next_search();
        assert_eq!(editor.value(), "alpha");
        editor.accept_search();
        assert!(!editor.search_active());
        assert_eq!(editor.value(), "alpha");

        editor.start_search();
        editor.update_search("zzz");
        editor.cancel_search();
        assert_eq!(editor.value(), "alpha");
    }

    #[test]
    fn suggestions_and_ghost_are_tracked() {
        let mut editor = Editor::new();
        editor.set_suggestions("/m", vec!["model".into(), "mcp".into()], 0);
        assert_eq!(editor.suggestions().len(), 2);
        editor.set_suggestion_index(5);
        assert_eq!(editor.suggestion_index(), 1);
        editor.set_ghost("odel");
        assert_eq!(editor.ghost(), "odel");
        editor.clear_suggestions();
        assert!(editor.suggestions().is_empty());
    }

    #[test]
    fn token_at_cursor_and_replace_range() {
        let mut editor = Editor::new();
        editor.set_value("hello /mod world");
        editor.set_cursor(10);
        let (start, end, token) = editor.token_at_cursor();
        assert_eq!(token, "/mod");
        assert_eq!((start, end), (6, 10));
        editor.replace_range(start, end, "/model ");
        assert_eq!(editor.value(), "hello /model  world");
    }

    #[test]
    fn selection_deletes_as_a_unit() {
        let mut editor = Editor::new();
        editor.set_value("hello world");
        editor.set_selection(0, 5);
        assert_eq!(editor.selected_text(), "hello");
        assert!(editor.delete_selection());
        assert_eq!(editor.value(), " world");
        assert!(editor.selection().is_none());
    }

    #[test]
    fn render_inserts_prompt_and_cursor() {
        let mut editor = Editor::new();
        editor.set_value("hi");
        let lines = editor.render(40, &Styles::dark());
        assert_eq!(lines.len(), 1);
        let text: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.starts_with("❯ hi"));
        // The cursor is drawn at the end as a reversed space.
        assert_eq!(
            lines[0].spans.last().unwrap().style,
            Styles::dark().cursor()
        );
    }

    #[test]
    fn render_wraps_and_limits_rows() {
        let mut editor = Editor::new();
        editor.set_value(&"word ".repeat(60));
        let lines = editor.render(20, &Styles::dark());
        assert!(lines.len() <= MAX_EDITOR_ROWS + 1);
        assert!(editor.is_scrolled());
    }

    #[test]
    fn offset_at_maps_clicks_to_buffer_offsets() {
        let mut editor = Editor::new();
        editor.set_value("abcdef\nghij");
        editor.render(40, &Styles::dark());
        // Row 0, column 0 is the prompt prefix; column 2 is the first char.
        assert_eq!(editor.offset_at(0, 0), 0);
        assert_eq!(editor.offset_at(0, 4), 2);
        assert_eq!(editor.offset_at(1, 4), 9);
        // Clicking far past the last row clamps to the buffer end.
        assert_eq!(editor.offset_at(9, 0), 11);
    }

    #[test]
    fn offset_at_maps_soft_wrapped_rows() {
        let mut editor = Editor::new();
        editor.set_value(&"x".repeat(30));
        // Width 12 with a 2-cell prompt wraps into rows of 10 cells.
        editor.render(12, &Styles::plain());
        assert_eq!(editor.offset_at(0, 2), 0);
        assert_eq!(editor.offset_at(0, 7), 5);
        assert_eq!(editor.offset_at(1, 2), 10);
        assert_eq!(editor.offset_at(2, 4), 22);
        // Beyond the last wrapped row clamps to the buffer end.
        assert_eq!(editor.offset_at(7, 0), 30);
    }

    #[test]
    fn placeholder_is_rendered_for_empty_buffer() {
        let mut editor = Editor::new();
        let lines = editor.render(60, &Styles::dark());
        let text: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("Ask tern anything"));
        assert!(editor.is_empty());
    }

    #[test]
    fn render_suggestions_marks_selection() {
        let mut editor = Editor::new();
        editor.set_suggestions("/", vec!["help".into(), "model".into()], 1);
        let lines = editor.render_suggestions(6, &Styles::dark());
        assert_eq!(lines.len(), 2);
        let second: String = lines[1].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(second.starts_with("▸ model"));
    }

    #[test]
    fn render_suggestions_windows_when_scrolling_past_max_rows() {
        let mut editor = Editor::new();
        let items: Vec<String> = (0..20).map(|i| format!("cmd{i:02}")).collect();
        let descs: Vec<String> = (0..20).map(|i| format!("Desc {i}")).collect();
        editor.set_suggestions("/", items, 12);
        editor.set_suggestion_descriptions(descs);
        let lines = editor.render_suggestions(6, &Styles::dark());
        // 6 visible items + 1 scroll-range footer line.
        assert_eq!(lines.len(), 7);
        let rendered: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(
            rendered.iter().any(|row| row.starts_with("▸ /cmd12")),
            "expected selected cmd12 inside visible window: {rendered:?}"
        );
        assert!(rendered[6].contains("of 20"));
    }
}
