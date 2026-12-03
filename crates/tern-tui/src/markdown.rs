//! Streaming-friendly Markdown rendering into [`ratatui::text::Line`]s.
//!
//! Ported from Go's `internal/tui/markdown.go` and extended with tables. The
//! renderer is safe to call on a partial document: an unterminated fenced code
//! block renders as code until the closing fence arrives, and consecutive blank
//! lines are collapsed so a streaming transcript never jumps.
//!
//! Supported constructs: ATX headings (`#`…`######`), fenced code blocks with a
//! small language-aware highlighter (plus dedicated diff highlighting), inline
//! code, bold, italic, strikethrough, links (`[text](url)`), unordered and
//! ordered lists, blockquotes, horizontal rules, and pipe tables.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::styles::Styles;
use crate::util::{display_width, split_at_width};

/// Controls Markdown rendering.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MarkdownOptions {
    /// Wrapping width in terminal cells. Zero disables wrapping.
    pub width: usize,
}

impl MarkdownOptions {
    /// Builds options for `width`.
    pub fn new(width: usize) -> Self {
        Self { width }
    }

    /// Options that never wrap.
    pub fn unwrapped() -> Self {
        Self { width: 0 }
    }
}

/// Renders `input` as styled lines.
pub fn render(input: &str, styles: &Styles, options: MarkdownOptions) -> Vec<Line<'static>> {
    let mut renderer = Renderer {
        styles,
        width: options.width,
        out: Vec::new(),
    };
    renderer.render(input);
    renderer.out
}

/// Renders `input` as plain strings (no styling), which is convenient for
/// status messages and tests.
pub fn render_text(input: &str, styles: &Styles, options: MarkdownOptions) -> Vec<String> {
    render(input, styles, options)
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect()
}

struct Renderer<'a> {
    styles: &'a Styles,
    width: usize,
    out: Vec<Line<'static>>,
}

impl Renderer<'_> {
    fn render(&mut self, input: &str) {
        let normalized = input.replace("\r\n", "\n");
        let lines: Vec<&str> = normalized.split('\n').collect();
        let mut index = 0usize;
        let mut in_code = false;
        let mut lang = String::new();
        let mut previous_blank = true;

        while index < lines.len() {
            let raw = lines[index];
            let line = raw.trim_end_matches([' ', '\t']);
            let trimmed = line.trim();

            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                if !in_code {
                    in_code = true;
                    lang = trimmed
                        .trim_start_matches(['`', '~'])
                        .trim()
                        .to_ascii_lowercase();
                    self.out.push(self.code_fence_open(&lang));
                } else {
                    in_code = false;
                    lang.clear();
                    self.out.push(self.code_fence_close());
                }
                previous_blank = false;
                index += 1;
                continue;
            }

            if in_code {
                self.push_code_line(&lang, line);
                previous_blank = false;
                index += 1;
                continue;
            }

            if trimmed.is_empty() {
                if !previous_blank {
                    self.out.push(Line::default());
                }
                previous_blank = true;
                index += 1;
                continue;
            }
            previous_blank = false;

            if let Some(next) = lines.get(index + 1)
                && trimmed.contains('|')
                && is_table_separator(next.trim())
            {
                index = self.render_table(&lines, index);
                continue;
            }

            if let Some((level, text)) = heading(trimmed) {
                let style = if level <= 2 {
                    self.paint(self.styles.heading())
                } else if level == 3 {
                    self.paint(self.styles.section_header())
                } else {
                    self.paint(self.styles.bold())
                };
                let spans = self.inline(text, style);
                self.push_wrapped(spans, Vec::new());
                index += 1;
                continue;
            }

            if is_horizontal_rule(trimmed) {
                let rule_width = if self.width == 0 {
                    40
                } else {
                    self.width.min(40)
                };
                let style = self.paint(self.styles.dim());
                let glyph = if self.styles.plain { "-" } else { "─" };
                self.out
                    .push(Line::from(Span::styled(glyph.repeat(rule_width), style)));
                index += 1;
                continue;
            }

            if let Some(text) = trimmed.strip_prefix('>') {
                let marker = if self.styles.plain { "> " } else { "│ " };
                let mut prefix = vec![Span::styled(
                    marker.to_string(),
                    self.paint(self.styles.quote()),
                )];
                let body = self.inline(text.trim(), self.paint(self.styles.quote()));
                prefix.extend(body);
                let cont_width = display_width(marker);
                let continuation =
                    Span::styled(" ".repeat(cont_width), self.paint(self.styles.quote()));
                self.push_wrapped(prefix, vec![continuation]);
                index += 1;
                continue;
            }

            if let Some((marker, text, indent)) = list_item(line) {
                let marker_text = match marker {
                    Marker::Bullet => {
                        if self.styles.plain {
                            "- ".to_string()
                        } else {
                            "• ".to_string()
                        }
                    }
                    Marker::Ordered(value) => value,
                };
                let prefix_text = format!("{}{}", " ".repeat(indent), marker_text);
                let mut spans = vec![Span::styled(
                    prefix_text.clone(),
                    self.paint(self.styles.list()),
                )];
                spans.extend(self.inline(text, Style::default()));
                let continuation =
                    Span::styled(" ".repeat(display_width(&prefix_text)), Style::default());
                self.push_wrapped(spans, vec![continuation]);
                index += 1;
                continue;
            }

            let spans = self.inline(trimmed, Style::default());
            self.push_wrapped(spans, Vec::new());
            index += 1;
        }
    }

    fn code_fence_open(&self, lang: &str) -> Line<'static> {
        let plain = self.styles.plain;
        if plain {
            let label = if lang.is_empty() {
                "```".to_string()
            } else {
                format!("```{lang}")
            };
            return Line::from(label);
        }
        let label = if lang.is_empty() { "code" } else { lang };
        Line::from(Span::styled(
            format!("  ┌─ {label}"),
            self.paint(self.styles.dim()),
        ))
    }

    fn code_fence_close(&self) -> Line<'static> {
        if self.styles.plain {
            Line::from("```")
        } else {
            Line::from(Span::styled("  └─", self.paint(self.styles.dim())))
        }
    }

    fn push_code_line(&mut self, lang: &str, line: &str) {
        if self.styles.plain {
            self.out.push(Line::from(format!("  {line}")));
            return;
        }
        let mut spans = vec![Span::styled("  ", self.paint(self.styles.code_block()))];
        spans.extend(highlight_code(lang, line, self.styles));
        self.out.push(Line::from(spans));
    }

    fn render_table(&mut self, lines: &[&str], start: usize) -> usize {
        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut index = start;
        // Header row.
        rows.push(table_cells(lines[index]));
        index += 1;
        // Separator.
        index += 1;
        while index < lines.len() {
            let line = lines[index].trim();
            if line.is_empty() || !line.contains('|') {
                break;
            }
            rows.push(table_cells(line));
            index += 1;
        }

        let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
        if columns == 0 {
            self.out.push(Line::default());
            return index;
        }
        let mut widths = vec![3usize; columns];
        for row in &rows {
            for (column, cell) in row.iter().enumerate() {
                widths[column] = widths[column].max(display_width(cell));
            }
        }
        let border_overhead = 3 * columns + 1;
        let available = if self.width == 0 {
            usize::MAX
        } else {
            self.width.saturating_sub(border_overhead).max(columns)
        };
        let mut total: usize = widths.iter().sum();
        while total > available {
            let widest = widths.iter().copied().max().unwrap_or(1);
            if widest <= 3 {
                break;
            }
            if let Some(slot) = widths.iter_mut().find(|width| **width == widest) {
                *slot -= 1;
                total -= 1;
            }
        }

        if self.styles.plain {
            let glyph = if self.styles.plain { "|" } else { "│" };
            for (row_index, row) in rows.iter().enumerate() {
                let cells: Vec<String> = widths
                    .iter()
                    .enumerate()
                    .map(|(column, width)| {
                        let empty = String::new();
                        let cell = row.get(column).unwrap_or(&empty);
                        pad_cell(cell, *width)
                    })
                    .collect();
                self.out.push(Line::from(format!(
                    "{glyph} {} {glyph}",
                    cells.join(&format!(" {glyph} "))
                )));
                if row_index == 0 {
                    let rule: Vec<String> = widths.iter().map(|w| "-".repeat(*w + 2)).collect();
                    self.out.push(Line::from(format!("|{}|", rule.join("|"))));
                }
            }
            return index;
        }

        let border = self.paint(self.styles.border());
        let header = self.paint(self.styles.heading());
        let mut top = String::from("┌");
        for (column, width) in widths.iter().enumerate() {
            top.push_str(&"─".repeat(width + 2));
            top.push(if column + 1 == widths.len() {
                '┐'
            } else {
                '┬'
            });
        }
        self.out.push(Line::from(Span::styled(top, border)));

        let mut header_line: Vec<Span<'static>> = vec![Span::styled("│", border)];
        for (column, width) in widths.iter().enumerate() {
            let empty = String::new();
            let cell = rows[0].get(column).unwrap_or(&empty);
            let cell = truncate_cells(cell, *width);
            header_line.push(Span::styled(
                format!(" {} ", pad_cell(&cell, *width)),
                header,
            ));
            header_line.push(Span::styled("│", border));
        }
        self.out.push(Line::from(header_line));

        let mut divider = String::from("├");
        for (column, width) in widths.iter().enumerate() {
            divider.push_str(&"─".repeat(width + 2));
            divider.push(if column + 1 == widths.len() {
                '┤'
            } else {
                '┼'
            });
        }
        self.out.push(Line::from(Span::styled(divider, border)));

        for row in rows.iter().skip(1) {
            let mut spans: Vec<Span<'static>> = vec![Span::styled("│", border)];
            for (column, width) in widths.iter().enumerate() {
                let empty = String::new();
                let cell = row.get(column).unwrap_or(&empty);
                let cell = truncate_cells(cell, *width);
                spans.push(Span::styled(
                    format!(" {} ", pad_cell(&cell, *width)),
                    self.paint(self.styles.text()),
                ));
                spans.push(Span::styled("│", border));
            }
            self.out.push(Line::from(spans));
        }

        let mut bottom = String::from("└");
        for (column, width) in widths.iter().enumerate() {
            bottom.push_str(&"─".repeat(width + 2));
            bottom.push(if column + 1 == widths.len() {
                '┘'
            } else {
                '┴'
            });
        }
        self.out.push(Line::from(Span::styled(bottom, border)));
        index
    }

    /// Wraps `spans` and appends the resulting lines. `continuation` spans are
    /// prepended to every wrapped line after the first one.
    fn push_wrapped(&mut self, spans: Vec<Span<'static>>, continuation: Vec<Span<'static>>) {
        if self.width == 0 {
            self.out.push(Line::from(spans));
            return;
        }
        let cont_width: usize = continuation
            .iter()
            .map(|span| display_width(&span.content))
            .sum();
        let rest_width = self.width.saturating_sub(cont_width).max(1);
        let wrapped = wrap_spans(&spans, self.width, rest_width);
        for (index, line) in wrapped.into_iter().enumerate() {
            if index == 0 || continuation.is_empty() {
                self.out.push(Line::from(line));
            } else {
                let mut combined = continuation.clone();
                combined.extend(line);
                self.out.push(Line::from(combined));
            }
        }
    }

    fn paint(&self, style: Style) -> Style {
        if self.styles.plain {
            Style::default()
        } else {
            style
        }
    }

    /// Renders bold, italic, strikethrough, inline code and links on one line.
    fn inline(&self, text: &str, base: Style) -> Vec<Span<'static>> {
        if text.is_empty() {
            return Vec::new();
        }
        if self.styles.plain {
            return vec![Span::styled(strip_inline_markers(text), Style::default())];
        }
        let chars: Vec<char> = text.chars().collect();
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut buffer = String::new();
        let flush = |buffer: &mut String, spans: &mut Vec<Span<'static>>| {
            if buffer.is_empty() {
                return;
            }
            let style = base;
            spans.push(Span::styled(std::mem::take(buffer), style));
        };
        let mut index = 0usize;
        while index < chars.len() {
            let ch = chars[index];
            match ch {
                '`' => {
                    if let Some(end) = find_char(&chars, index + 1, '`') {
                        flush(&mut buffer, &mut spans);
                        let code: String = chars[index + 1..end].iter().collect();
                        spans.push(Span::styled(code, self.styles.inline_code()));
                        index = end + 1;
                        continue;
                    }
                }
                '*' if index + 1 < chars.len() && chars[index + 1] == '*' => {
                    if let Some(end) = find_pair(&chars, index + 2, '*', '*') {
                        flush(&mut buffer, &mut spans);
                        let inner: String = chars[index + 2..end].iter().collect();
                        for span in self.inline(&inner, self.styles.bold()) {
                            spans.push(span);
                        }
                        index = end + 2;
                        continue;
                    }
                }
                '_' if index + 1 < chars.len() && chars[index + 1] == '_' => {
                    if let Some(end) = find_pair(&chars, index + 2, '_', '_') {
                        flush(&mut buffer, &mut spans);
                        let inner: String = chars[index + 2..end].iter().collect();
                        for span in self.inline(&inner, self.styles.bold()) {
                            spans.push(span);
                        }
                        index = end + 2;
                        continue;
                    }
                }
                '*' => {
                    if let Some(end) = find_char(&chars, index + 1, '*')
                        && end > index + 1
                    {
                        flush(&mut buffer, &mut spans);
                        let inner: String = chars[index + 1..end].iter().collect();
                        for span in self.inline(&inner, self.styles.italic()) {
                            spans.push(span);
                        }
                        index = end + 1;
                        continue;
                    }
                }
                '_' if index == 0 || chars[index - 1].is_whitespace() => {
                    if let Some(end) = find_char(&chars, index + 1, '_')
                        && end > index + 1
                    {
                        flush(&mut buffer, &mut spans);
                        let inner: String = chars[index + 1..end].iter().collect();
                        for span in self.inline(&inner, self.styles.italic()) {
                            spans.push(span);
                        }
                        index = end + 1;
                        continue;
                    }
                }
                '~' if index + 1 < chars.len() && chars[index + 1] == '~' => {
                    if let Some(end) = find_pair(&chars, index + 2, '~', '~') {
                        flush(&mut buffer, &mut spans);
                        let inner: String = chars[index + 2..end].iter().collect();
                        spans.push(Span::styled(
                            inner,
                            base.add_modifier(Modifier::CROSSED_OUT),
                        ));
                        index = end + 2;
                        continue;
                    }
                }
                '[' => {
                    if let Some(close) = find_char(&chars, index + 1, ']')
                        && close + 1 < chars.len()
                        && chars[close + 1] == '('
                        && let Some(end) = find_char(&chars, close + 2, ')')
                    {
                        flush(&mut buffer, &mut spans);
                        let label: String = chars[index + 1..close].iter().collect();
                        let url: String = chars[close + 2..end].iter().collect();
                        for span in self.inline(&label, base) {
                            spans.push(span);
                        }
                        spans.push(Span::styled(format!(" ({url})"), self.styles.dim()));
                        index = end + 1;
                        continue;
                    }
                }
                _ => {}
            }
            buffer.push(ch);
            index += 1;
        }
        flush(&mut buffer, &mut spans);
        if spans.is_empty() {
            spans.push(Span::styled(String::new(), base));
        }
        spans
    }
}

fn find_char(chars: &[char], from: usize, target: char) -> Option<usize> {
    (from..chars.len()).find(|index| chars[*index] == target)
}

fn find_pair(chars: &[char], from: usize, first: char, second: char) -> Option<usize> {
    let mut index = from;
    while index + 1 < chars.len() {
        if chars[index] == first && chars[index + 1] == second {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn strip_inline_markers(text: &str) -> String {
    text.replace("**", "")
        .replace("__", "")
        .replace('`', "")
        .replace("~~", "")
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let level = line.chars().take_while(|ch| *ch == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let rest = &line[level..];
    rest.strip_prefix(' ').map(|text| (level, text.trim()))
}

fn is_horizontal_rule(line: &str) -> bool {
    let mut chars = line.chars().filter(|ch| !ch.is_whitespace());
    let Some(first) = chars.next() else {
        return false;
    };
    if !matches!(first, '-' | '*' | '_') {
        return false;
    }
    let mut count = 1;
    for ch in chars {
        if ch != first {
            return false;
        }
        count += 1;
    }
    count >= 3
}

/// A parsed list marker.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Marker {
    Bullet,
    Ordered(String),
}

fn list_item(line: &str) -> Option<(Marker, &str, usize)> {
    let indent = line
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .count();
    let rest = &line[indent..];
    let mut chars = rest.chars();
    let first = chars.next()?;
    if matches!(first, '-' | '*' | '+') && rest[1..].starts_with(' ') {
        return Some((Marker::Bullet, rest[2..].trim_start(), indent));
    }
    let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    if !digits.is_empty() {
        let after = &rest[digits.len()..];
        if let Some(remainder) = after
            .strip_prefix(". ")
            .or_else(|| after.strip_prefix(") "))
        {
            return Some((
                Marker::Ordered(format!("{digits}. ")),
                remainder.trim_start(),
                indent,
            ));
        }
    }
    None
}

fn is_table_separator(line: &str) -> bool {
    if !line.contains('|') || !line.contains('-') {
        return false;
    }
    let cells = table_cells(line);
    !cells.is_empty()
        && cells.iter().all(|cell| {
            let cell = cell.trim();
            let cell = cell.strip_prefix(':').unwrap_or(cell);
            let cell = cell.strip_suffix(':').unwrap_or(cell);
            cell.len() >= 2 && cell.chars().all(|ch| ch == '-')
        })
}

fn table_cells(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let trimmed = trimmed.strip_suffix('|').unwrap_or(trimmed);
    trimmed
        .split('|')
        .map(|cell| cell.trim().to_string())
        .collect()
}

fn pad_cell(cell: &str, width: usize) -> String {
    let cell = truncate_cells(cell, width);
    let padding = width.saturating_sub(display_width(&cell));
    format!("{cell}{}", " ".repeat(padding))
}

fn truncate_cells(cell: &str, width: usize) -> String {
    if display_width(cell) <= width {
        return cell.to_string();
    }
    let (head, _) = split_at_width(cell, width);
    head
}

fn wrap_spans(
    spans: &[Span<'static>],
    first_width: usize,
    rest_width: usize,
) -> Vec<Vec<Span<'static>>> {
    if first_width == 0 {
        return vec![spans.to_vec()];
    }
    let rest_width = rest_width.max(1);
    let mut tokens: Vec<(String, Style)> = Vec::new();
    for span in spans {
        let mut current = String::new();
        for ch in span.content.chars() {
            current.push(ch);
            if ch == ' ' {
                tokens.push((std::mem::take(&mut current), span.style));
            }
        }
        if !current.is_empty() {
            tokens.push((current, span.style));
        }
    }

    let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;

    for (text, style) in tokens {
        let line_width = if lines.is_empty() {
            first_width
        } else {
            rest_width
        };
        let visible = display_width(text.trim_end_matches(' '));
        if used > 0 && used + visible > line_width {
            lines.push(std::mem::take(&mut current));
            used = 0;
        }
        let mut remaining = if used == 0 && !lines.is_empty() {
            text.trim_start_matches(' ').to_string()
        } else {
            text
        };
        // A single token wider than the line is hard-split.
        loop {
            let active_width = if lines.is_empty() {
                first_width
            } else {
                rest_width
            };
            if remaining.is_empty() || used != 0 || display_width(&remaining) <= active_width {
                break;
            }
            let (head, tail) = split_at_width(&remaining, active_width);
            if head.is_empty() {
                break;
            }
            current.push(Span::styled(head, style));
            lines.push(std::mem::take(&mut current));
            remaining = tail.trim_start_matches(' ').to_string();
        }
        if remaining.is_empty() {
            continue;
        }
        used += display_width(&remaining);
        current.push(Span::styled(remaining, style));
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    for line in &mut lines {
        trim_trailing_spaces(line);
    }
    lines
}

fn trim_trailing_spaces(line: &mut Vec<Span<'static>>) {
    while let Some(last) = line.last_mut() {
        let trimmed = last.content.trim_end_matches(' ').to_string();
        if trimmed.is_empty() {
            line.pop();
            continue;
        }
        if trimmed.len() != last.content.len() {
            last.content = trimmed.into();
        }
        break;
    }
}

static KEYWORDS: &[&str] = &[
    "as",
    "async",
    "await",
    "break",
    "case",
    "chan",
    "class",
    "const",
    "continue",
    "def",
    "defer",
    "elif",
    "else",
    "enum",
    "except",
    "export",
    "false",
    "finally",
    "fn",
    "for",
    "from",
    "func",
    "function",
    "go",
    "if",
    "impl",
    "import",
    "in",
    "interface",
    "lambda",
    "let",
    "loop",
    "map",
    "match",
    "mod",
    "mut",
    "new",
    "nil",
    "none",
    "null",
    "of",
    "package",
    "private",
    "pub",
    "public",
    "raise",
    "range",
    "return",
    "self",
    "select",
    "static",
    "struct",
    "switch",
    "this",
    "trait",
    "true",
    "try",
    "type",
    "undefined",
    "use",
    "var",
    "void",
    "where",
    "while",
    "with",
    "yield",
];

fn is_keyword(word: &str) -> bool {
    KEYWORDS.contains(&word)
}

fn hash_comment_language(lang: &str) -> bool {
    matches!(
        lang,
        "py" | "python"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "ruby"
            | "rb"
            | "yaml"
            | "yml"
            | "toml"
            | "makefile"
            | "dockerfile"
            | "perl"
            | "r"
            | "conf"
    )
}

fn dash_comment_language(lang: &str) -> bool {
    matches!(lang, "sql" | "lua" | "haskell")
}

fn is_diff_language(lang: &str) -> bool {
    matches!(lang, "diff" | "patch" | "udiff")
}

/// Highlights one line of a fenced code block.
pub fn highlight_code(lang: &str, line: &str, styles: &Styles) -> Vec<Span<'static>> {
    if styles.plain || line.is_empty() {
        return vec![Span::styled(line.to_string(), Style::default())];
    }

    if is_diff_language(lang) {
        let style = if line.starts_with("+++") || line.starts_with("---") {
            styles.dim()
        } else if line.starts_with("@@") {
            styles.diff_hunk()
        } else if line.starts_with('+') {
            styles.diff_add()
        } else if line.starts_with('-') {
            styles.diff_del()
        } else {
            styles.code_block()
        };
        return vec![Span::styled(line.to_string(), style)];
    }

    let chars: Vec<char> = line.chars().collect();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        let at_token_start = index == 0 || chars[index - 1].is_whitespace();
        if at_token_start {
            if ch == '#'
                && hash_comment_language(lang)
                && !line[byte_offset(&chars, index)..].starts_with("#!")
            {
                spans.push(Span::styled(
                    chars[index..].iter().collect::<String>(),
                    styles.comment(),
                ));
                break;
            }
            if ch == '/' && chars.get(index + 1) == Some(&'/') {
                spans.push(Span::styled(
                    chars[index..].iter().collect::<String>(),
                    styles.comment(),
                ));
                break;
            }
            if ch == '-' && chars.get(index + 1) == Some(&'-') && dash_comment_language(lang) {
                spans.push(Span::styled(
                    chars[index..].iter().collect::<String>(),
                    styles.comment(),
                ));
                break;
            }
        }

        if matches!(ch, '"' | '\'' | '`') {
            let mut end = index + 1;
            while end < chars.len() {
                if chars[end] == '\\' && end + 1 < chars.len() {
                    end += 2;
                    continue;
                }
                if chars[end] == ch {
                    end += 1;
                    break;
                }
                end += 1;
            }
            spans.push(Span::styled(
                chars[index..end].iter().collect::<String>(),
                styles.string(),
            ));
            index = end;
            continue;
        }

        if ch.is_alphabetic() || ch == '_' {
            let mut end = index + 1;
            while end < chars.len() && (chars[end].is_alphanumeric() || chars[end] == '_') {
                end += 1;
            }
            let word: String = chars[index..end].iter().collect();
            let style = if is_keyword(&word.to_ascii_lowercase()) {
                styles.keyword()
            } else {
                styles.code_block()
            };
            spans.push(Span::styled(word, style));
            index = end;
            continue;
        }

        if ch.is_ascii_digit() {
            let mut end = index + 1;
            while end < chars.len()
                && (chars[end].is_ascii_digit()
                    || chars[end] == '.'
                    || chars[end] == 'x'
                    || chars[end].is_ascii_hexdigit())
            {
                end += 1;
            }
            spans.push(Span::styled(
                chars[index..end].iter().collect::<String>(),
                styles.number(),
            ));
            index = end;
            continue;
        }

        spans.push(Span::styled(ch.to_string(), styles.code_block()));
        index += 1;
    }
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), styles.code_block()));
    }
    spans
}

fn byte_offset(chars: &[char], index: usize) -> usize {
    chars[..index].iter().map(|ch| ch.len_utf8()).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn styled() -> Styles {
        Styles::dark()
    }

    fn plain() -> Styles {
        Styles::plain()
    }

    fn lines_of(input: &str, width: usize) -> Vec<String> {
        render_text(input, &styled(), MarkdownOptions::new(width))
    }

    #[test]
    fn renders_headings_bold_and_inline_code() {
        let lines = lines_of("# Title\n\nText with **bold** and `code`.", 80);
        assert_eq!(lines[0], "Title");
        assert_eq!(lines[1], "");
        assert_eq!(lines[2], "Text with bold and code.");

        let out = render("# Title", &styled(), MarkdownOptions::new(80));
        assert_eq!(out[0].spans[0].style, styled().heading());
    }

    #[test]
    fn unterminated_fence_renders_as_code() {
        let lines = lines_of("```rust\nfn main() {}\n", 80);
        assert_eq!(lines[0], "  ┌─ rust");
        assert!(lines[1].starts_with("  fn main"));
        // No closing fence yet.
        assert!(!lines.iter().any(|line| line.contains("└")));
    }

    #[test]
    fn fenced_code_is_closed_and_plain_uses_ascii() {
        let lines = render_text("```sh\necho hi\n```", &plain(), MarkdownOptions::new(80));
        assert_eq!(lines, vec!["```sh", "  echo hi", "```"]);
    }

    #[test]
    fn diff_code_blocks_are_colorized() {
        let rendered = render(
            "```diff\n+added\n-removed\n@@ hunk\n```",
            &styled(),
            MarkdownOptions::new(80),
        );
        assert_eq!(rendered[1].spans[1].style, styled().diff_add());
        assert_eq!(rendered[2].spans[1].style, styled().diff_del());
        assert_eq!(rendered[3].spans[1].style, styled().diff_hunk());
    }

    #[test]
    fn code_keywords_strings_and_numbers_are_styled() {
        let rendered = render(
            "```rust\nlet x = 42; // note\n```",
            &styled(),
            MarkdownOptions::new(80),
        );
        let line = &rendered[1];
        assert!(
            line.spans
                .iter()
                .any(|s| s.content == "let" && s.style == styled().keyword())
        );
        assert!(
            line.spans
                .iter()
                .any(|s| s.content == "42" && s.style == styled().number())
        );
        assert!(
            line.spans
                .iter()
                .any(|s| s.content.contains("// note") && s.style == styled().comment())
        );
    }

    #[test]
    fn lists_quotes_and_rules() {
        let lines = lines_of("- one\n- two\n\n> quoted\n\n---", 40);
        assert_eq!(lines[0], "• one");
        assert_eq!(lines[1], "• two");
        assert_eq!(lines[2], "");
        assert_eq!(lines[3], "│ quoted");
        assert_eq!(lines[4], "");
        assert!(lines[5].chars().all(|ch| ch == '─'));
    }

    #[test]
    fn ordered_lists_keep_numbers() {
        let lines = lines_of("1. first\n2. second", 40);
        assert_eq!(lines[0], "1. first");
        assert_eq!(lines[1], "2. second");
    }

    #[test]
    fn tables_render_borders_and_cells() {
        let lines = lines_of("| a | b |\n|---|---|\n| 1 | 2 |", 40);
        assert!(lines[0].starts_with('┌'));
        assert!(lines[1].contains("a"));
        assert!(lines[1].contains('│'));
        assert!(lines[2].starts_with('├'));
        assert!(lines[3].contains('1'));
        assert!(lines[4].starts_with('└'));
    }

    #[test]
    fn narrow_tables_truncate_cells() {
        let lines = lines_of("| header | value |\n|---|---|\n| abcdefgh | 12345678 |", 20);
        for line in &lines {
            assert!(display_width(line) <= 20, "line too wide: {line:?}");
        }
    }

    #[test]
    fn wraps_long_paragraphs_and_keeps_prefixes() {
        let lines = lines_of("- alpha beta gamma delta epsilon", 16);
        assert!(lines.len() > 1);
        assert!(lines[0].starts_with("• alpha"));
        assert!(lines[1].starts_with("  "));
        for line in &lines {
            assert!(display_width(line) <= 16, "line too wide: {line:?}");
        }
    }

    #[test]
    fn nested_bullets_preserve_indent_and_never_overflow_width() {
        let md = "- **Top item**: one two three four five six seven eight nine ten\n  - **Nested item**: alpha beta gamma delta epsilon zeta eta theta iota";
        for width in [24, 36, 60] {
            let lines = lines_of(md, width);
            assert!(
                lines.iter().any(|l| l.starts_with("  • Nested")),
                "expected nested bullet indent at width {width}: {lines:?}"
            );
            for line in &lines {
                assert!(
                    display_width(line) <= width,
                    "line exceeded width {width} (got {}): {line:?}",
                    display_width(line)
                );
            }
        }
    }

    #[test]
    fn blank_lines_are_collapsed() {
        let lines = lines_of("a\n\n\n\nb", 20);
        assert_eq!(lines, vec!["a", "", "b"]);
    }

    #[test]
    fn links_and_strikethrough() {
        let lines = lines_of("see [docs](https://example.com) and ~~old~~", 80);
        assert_eq!(lines[0], "see docs (https://example.com) and old");
    }

    #[test]
    fn crlf_input_is_normalized() {
        let lines = lines_of("a\r\nb", 20);
        assert_eq!(lines, vec!["a", "b"]);
    }

    #[test]
    fn empty_input_renders_nothing() {
        assert!(render("", &styled(), MarkdownOptions::new(20)).is_empty());
    }

    #[test]
    fn highlight_code_handles_comment_lines() {
        let spans = highlight_code("python", "# comment", &styled());
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].style, styled().comment());
        let spans = highlight_code("lua", "-- comment", &styled());
        assert_eq!(spans[0].style, styled().comment());
    }
}
