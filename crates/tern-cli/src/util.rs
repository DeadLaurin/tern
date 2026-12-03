//! Small shared formatting helpers used by the human-readable subcommands.

use std::time::Duration;

use chrono::{DateTime, Local, Utc};

/// Formats an integer with thousands separators (`1234567` → `1,234,567`).
pub fn format_count(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Formats a 0..=1 ratio as a percentage with one decimal place.
pub fn format_rate(rate: f64) -> String {
    if !rate.is_finite() || rate <= 0.0 {
        return "0.0%".to_string();
    }
    format!("{:.1}%", (rate * 100.0).min(100.0))
}

/// Formats tokens per second.
pub fn format_tokens_per_sec(value: f64) -> String {
    if !value.is_finite() || value <= 0.0 {
        return "0.0 tok/s".to_string();
    }
    format!("{value:.1} tok/s")
}

/// Formats a USD amount with four decimal places.
pub fn format_cost(cost: f64) -> String {
    format!("${cost:.4}")
}

/// Formats a duration compactly (`9s`, `2m03s`, `1h04m`).
pub fn format_duration(duration: Duration) -> String {
    if duration.is_zero() {
        return "0s".to_string();
    }
    let total = duration.as_secs_f64();
    if total < 60.0 {
        return format!("{total:.1}s");
    }
    let mut seconds = duration.as_secs();
    let hours = seconds / 3600;
    seconds %= 3600;
    let minutes = seconds / 60;
    seconds %= 60;
    if hours > 0 {
        format!("{hours}h{minutes:02}m")
    } else {
        format!("{minutes}m{seconds:02}s")
    }
}

/// Formats a UTC timestamp in the local timezone (`YYYY-MM-DD HH:MM`).
pub fn format_time(time: Option<DateTime<Utc>>) -> String {
    match time {
        Some(time) => time
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M")
            .to_string(),
        None => "-".to_string(),
    }
}

/// Formats a UTC timestamp with seconds.
pub fn format_time_seconds(time: Option<DateTime<Utc>>) -> String {
    match time {
        Some(time) => time
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
        None => "-".to_string(),
    }
}

/// Truncates `text` to at most `max` characters, adding an ellipsis when cut.
pub fn truncate(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return text.to_string();
    }
    if max <= 3 {
        return chars[..max].iter().collect();
    }
    let mut out: String = chars[..max - 3].iter().collect();
    out.push_str("...");
    out
}

/// Returns `value` or `-` when blank.
pub fn or_dash(value: &str) -> &str {
    if value.trim().is_empty() { "-" } else { value }
}

/// Renders a simple left-aligned table with two-space column gaps.
///
/// The last column is never padded, so trailing whitespace does not appear in
/// captured output.
pub fn render_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let columns = headers.len();
    let mut widths = headers
        .iter()
        .map(|h| h.chars().count())
        .collect::<Vec<_>>();
    for row in rows {
        for (index, cell) in row.iter().take(columns).enumerate() {
            widths[index] = widths[index].max(cell.chars().count());
        }
    }
    let mut out = String::new();
    push_row(&mut out, headers.iter().map(|h| h.to_string()), &widths);
    for row in rows {
        push_row(&mut out, row.iter().cloned(), &widths);
    }
    out
}

fn push_row(out: &mut String, cells: impl Iterator<Item = String>, widths: &[usize]) {
    let cells: Vec<String> = cells.collect();
    for (index, cell) in cells.iter().enumerate() {
        if index + 1 == cells.len() {
            out.push_str(cell);
        } else {
            out.push_str(cell);
            let padding = widths.get(index).copied().unwrap_or(0) + 2;
            let used = cell.chars().count();
            for _ in used..padding {
                out.push(' ');
            }
        }
    }
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_use_thousands_separators() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(1_234_567), "1,234,567");
    }

    #[test]
    fn rates_and_durations_match_the_go_report() {
        assert_eq!(format_rate(0.0), "0.0%");
        assert_eq!(format_rate(0.6), "60.0%");
        assert_eq!(format_tokens_per_sec(5.0), "5.0 tok/s");
        assert_eq!(format_duration(Duration::from_secs(10)), "10.0s");
        assert_eq!(format_duration(Duration::from_secs(81)), "1m21s");
        assert_eq!(format_duration(Duration::from_secs(3900)), "1h05m");
        assert_eq!(format_cost(0.5), "$0.5000");
    }

    #[test]
    fn truncation_respects_char_boundaries() {
        assert_eq!(truncate("héllo", 10), "héllo");
        assert_eq!(truncate("abcdef", 4), "a...");
        assert_eq!(truncate("abcdef", 2), "ab");
    }

    #[test]
    fn table_columns_align_and_do_not_trail() {
        let table = render_table(
            &["NAME", "COUNT"],
            &[
                vec!["a".into(), "1".into()],
                vec!["long".into(), "22".into()],
            ],
        );
        assert_eq!(table, "NAME  COUNT\na     1\nlong  22\n");
    }
}
