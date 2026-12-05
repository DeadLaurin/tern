//! Small formatting and width helpers shared by every renderer.
//!
//! Ported from Go's `internal/tui/util.go` and the width helpers in
//! `markdown.go`. Everything here is pure so it is trivially unit-testable.

use std::time::Duration;

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Tab stop used when measuring text.
pub const TAB_WIDTH: usize = 8;

/// Expands tabs to [`TAB_WIDTH`] stops so measuring is stable across terminals.
pub fn expand_tabs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut col = 0usize;
    for ch in text.chars() {
        match ch {
            '\t' => {
                let spaces = TAB_WIDTH - (col % TAB_WIDTH);
                out.extend(std::iter::repeat_n(' ', spaces));
                col += spaces;
            }
            '\n' | '\r' => {
                out.push(ch);
                col = 0;
            }
            _ => {
                out.push(ch);
                col += ch.width().unwrap_or(0);
            }
        }
    }
    out
}

/// The number of terminal cells occupied by `text`.
pub fn display_width(text: &str) -> usize {
    if text.contains('\t') {
        UnicodeWidthStr::width(expand_tabs(text).as_str())
    } else {
        UnicodeWidthStr::width(text)
    }
}

/// Truncates `text` to at most `width` cells, appending `…` when anything was
/// cut.
pub fn truncate(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if display_width(text) <= width {
        return text.to_string();
    }
    let ellipsis_width = 1;
    if width <= ellipsis_width {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > width - ellipsis_width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

/// Hard-wraps `text` on whitespace to `width` cells. Words longer than the
/// width are split. Returns at least one line.
pub fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    for logical in text.split('\n') {
        if logical.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut current_width = 0usize;
        for word in logical.split_whitespace() {
            let word_width = display_width(word);
            if current.is_empty() {
                if word_width <= width {
                    current.push_str(word);
                    current_width = word_width;
                } else {
                    let mut rest = word.to_string();
                    while display_width(&rest) > width {
                        let (head, tail) = split_at_width(&rest, width);
                        if head.is_empty() {
                            break;
                        }
                        lines.push(head);
                        rest = tail;
                    }
                    current.push_str(&rest);
                    current_width = display_width(&current);
                }
                continue;
            }
            if current_width + 1 + word_width <= width {
                current.push(' ');
                current.push_str(word);
                current_width += 1 + word_width;
            } else {
                lines.push(std::mem::take(&mut current));
                let mut rest = word.to_string();
                while display_width(&rest) > width {
                    let (head, tail) = split_at_width(&rest, width);
                    if head.is_empty() {
                        break;
                    }
                    lines.push(head);
                    rest = tail;
                }
                current.push_str(&rest);
                current_width = display_width(&current);
            }
        }
        if !current.is_empty() || lines.is_empty() {
            lines.push(current);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Splits `text` into a prefix of at most `width` cells and the remainder.
pub fn split_at_width(text: &str, width: usize) -> (String, String) {
    if width == 0 {
        return (String::new(), text.to_string());
    }
    let mut used = 0usize;
    let mut index = 0usize;
    for (offset, ch) in text.char_indices() {
        let w = ch.width().unwrap_or(0);
        if used + w > width {
            break;
        }
        used += w;
        index = offset + ch.len_utf8();
    }
    (text[..index].to_string(), text[index..].to_string())
}

/// Collapses all whitespace runs into single spaces.
pub fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Clamps `value` into `[low, high]`.
pub fn clamp(value: usize, low: usize, high: usize) -> usize {
    value.max(low).min(high)
}

/// Returns the inclusive-exclusive window of `total` items that keeps
/// `selected` visible for `limit` rows.
pub fn window_range(total: usize, selected: usize, limit: usize) -> (usize, usize) {
    if total == 0 || limit == 0 {
        return (0, 0);
    }
    let limit = limit.min(total);
    let selected = selected.min(total - 1);
    let mut start = selected.saturating_sub(limit / 2);
    if start + limit > total {
        start = total - limit;
    }
    (start, start + limit)
}

/// Formats a token count compactly (`1.2k`, `3.4M`).
pub fn compact_tokens(tokens: usize) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 10_000 {
        format!("{:.0}k", tokens as f64 / 1_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

/// Formats a duration for compact UI display.
pub fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Formats an elapsed second count for compact UI display.
pub fn compact_duration_secs(secs: u64) -> String {
    format_duration(Duration::from_secs(secs))
}

/// Formats a throughput value.
pub fn format_tokens_per_sec(value: f64) -> String {
    if !value.is_finite() || value <= 0.0 {
        String::new()
    } else if value >= 100.0 {
        format!("{value:.0} tok/s")
    } else if value >= 10.0 {
        format!("{value:.1} tok/s")
    } else {
        format!("{value:.2} tok/s")
    }
}

/// Replaces the decorative Unicode glyphs used by the UI with ASCII
/// equivalents so plain output stays readable everywhere.
pub fn ascii_only(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let replacement: &str = match ch {
            '▸' | '❯' | '▾' | '→' | '▶' => ">",
            '◂' | '←' | '◀' => "<",
            '│' | '┃' | '┆' => "|",
            '├' => "|",
            '└' => "`",
            '┌' | '┐' | '┘' | '┼' | '┬' | '┴' => "+",
            '─' | '━' => "-",
            '·' => "|",
            '…' => "...",
            '▌' => "|",
            '✓' => "[ok]",
            '✗' => "[x]",
            '✕' => "x",
            '⚠' => "!",
            '⊘' => "[-]",
            '◐' => "[~]",
            '○' => "[ ]",
            '●' | '◌' => "*",
            '↑' => "^",
            '↓' => "v",
            '⠋' | '⠙' | '⠹' | '⠸' | '⠼' | '⠴' | '⠦' | '⠧' | '⠇' | '⠏' => "*",
            _ => {
                out.push(ch);
                continue;
            }
        };
        out.push_str(replacement);
    }
    out
}

/// The spinner frames used while a turn is running.
pub const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Returns the spinner glyph for `frame`.
pub fn spinner(frame: usize) -> &'static str {
    SPINNER_FRAMES[frame % SPINNER_FRAMES.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn width_expands_tabs_and_counts_wide_chars() {
        assert_eq!(display_width("abc"), 3);
        assert_eq!(display_width("a\tb"), 9);
        assert_eq!(display_width("日本語"), 6);
        assert_eq!(expand_tabs("\t"), "        ");
    }

    #[test]
    fn truncate_adds_ellipsis_only_when_needed() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello world", 5), "hell…");
        assert_eq!(truncate("hello", 0), "");
        assert_eq!(truncate("日本語", 4), "日…");
    }

    #[test]
    fn wrap_plain_breaks_on_words_and_hard_splits() {
        assert_eq!(wrap_plain("a b c", 3), vec!["a b", "c"]);
        assert_eq!(wrap_plain("abcdef", 3), vec!["abc", "def"]);
        assert_eq!(wrap_plain("a\n\nb", 10), vec!["a", "", "b"]);
    }

    #[test]
    fn wrap_plain_wide_char_narrower_than_one_cell_terminates() {
        // A wide glyph cannot be split into one cell; the loop must stop
        // instead of spinning forever (or growing memory without bound).
        assert_eq!(wrap_plain("日", 1), vec!["日"]);
    }

    #[test]
    fn window_range_keeps_selection_visible() {
        assert_eq!(window_range(10, 0, 3), (0, 3));
        assert_eq!(window_range(10, 5, 3), (4, 7));
        assert_eq!(window_range(10, 9, 3), (7, 10));
        assert_eq!(window_range(0, 0, 3), (0, 0));
        assert_eq!(window_range(2, 5, 10), (0, 2));
    }

    #[test]
    fn compact_values_and_durations() {
        assert_eq!(compact_tokens(999), "999");
        assert_eq!(compact_tokens(1_500), "1.5k");
        assert_eq!(compact_tokens(20_000), "20k");
        assert_eq!(compact_tokens(2_500_000), "2.5M");
        assert_eq!(format_duration(Duration::from_secs(9)), "9s");
        assert_eq!(format_duration(Duration::from_secs(125)), "2m05s");
        assert_eq!(format_duration(Duration::from_secs(3_725)), "1h02m");
        assert_eq!(compact_duration_secs(65), "1m05s");
        assert_eq!(format_tokens_per_sec(0.0), "");
        assert_eq!(format_tokens_per_sec(12.34), "12.3 tok/s");
        assert_eq!(format_tokens_per_sec(150.0), "150 tok/s");
        assert_eq!(spinner(0), "⠋");
        assert_eq!(spinner(10), "⠋");
    }

    #[test]
    fn ascii_only_replaces_decorative_glyphs() {
        assert_eq!(ascii_only("▸ ok ✓ · x…"), "> ok [ok] | x...");
        assert_eq!(ascii_only("│ a ─ b"), "| a - b");
        assert_eq!(ascii_only("plain"), "plain");
    }

    #[test]
    fn split_at_width_respects_display_cells() {
        let (head, tail) = split_at_width("日本語", 4);
        assert_eq!(head, "日本");
        assert_eq!(tail, "語");
        assert_eq!(split_at_width("abc", 0), (String::new(), "abc".to_string()));
    }
}
