//! Duration parsing and formatting helpers.
//!
//! Durations in configuration files may be written as Go-style strings
//! (`"5s"`, `"250ms"`, `"1m30s"`) or as numeric seconds.

use std::time::Duration;

use serde::{Deserialize, Deserializer, Serializer, de};

/// Parses a non-negative Go-style duration string such as `"5s"`, `"1.5s"` or
/// `"1m30s"`.
pub fn parse_duration(input: &str) -> Option<Duration> {
    let text = input.trim();
    if text.is_empty() || text.starts_with('-') || text.starts_with('+') {
        return None;
    }
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut total_nanos = 0.0_f64;
    let mut segments = 0_u32;
    while index < bytes.len() {
        let number_start = index;
        while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'.') {
            index += 1;
        }
        if index == number_start {
            return None;
        }
        let number: f64 = text.get(number_start..index)?.parse().ok()?;
        let unit_start = index;
        while index < bytes.len() && !bytes[index].is_ascii_digit() && bytes[index] != b'.' {
            index += 1;
        }
        let unit = text.get(unit_start..index)?;
        let unit_nanos = match unit {
            "ns" => 1.0,
            "us" | "µs" | "μs" => 1_000.0,
            "ms" => 1_000_000.0,
            "s" => 1_000_000_000.0,
            "m" => 60_000_000_000.0,
            "h" => 3_600_000_000_000.0,
            _ => return None,
        };
        total_nanos += number * unit_nanos;
        segments += 1;
    }
    if segments == 0 || !total_nanos.is_finite() || total_nanos < 0.0 {
        return None;
    }
    Some(Duration::from_nanos(total_nanos.round() as u64))
}

/// Formats a duration compactly, close to Go's `time.Duration.String()`.
pub fn format_duration(duration: Duration) -> String {
    let nanos = duration.as_nanos();
    if nanos == 0 {
        return "0s".to_string();
    }
    if nanos < 1_000 {
        return format!("{nanos}ns");
    }
    if nanos < 1_000_000 {
        return format_fractional(nanos as f64 / 1_000.0, "µs");
    }
    if nanos < 1_000_000_000 {
        return format_fractional(nanos as f64 / 1_000_000.0, "ms");
    }
    let secs = duration.as_secs();
    if secs < 60 {
        return format_fractional(duration.as_secs_f64(), "s");
    }
    let total_secs = duration.as_secs();
    let hours = total_secs / 3_600;
    let minutes = (total_secs % 3_600) / 60;
    let seconds = total_secs % 60;
    if hours > 0 {
        format!("{hours}h{minutes}m{seconds}s")
    } else {
        format!("{minutes}m{seconds}s")
    }
}

fn format_fractional(value: f64, unit: &str) -> String {
    let mut text = format!("{value:.3}");
    while text.contains('.') && text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    format!("{text}{unit}")
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawDuration {
    Str(String),
    Int(i64),
    Float(f64),
}

/// Deserializes an optional duration from a string or numeric seconds.
pub(crate) fn de_opt_duration<'de, D>(deserializer: D) -> Result<Option<Duration>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<RawDuration>::deserialize(deserializer)?;
    match raw {
        None => Ok(None),
        Some(RawDuration::Str(text)) => parse_duration(&text)
            .map(Some)
            .ok_or_else(|| de::Error::custom(format!("invalid duration {text:?}"))),
        Some(RawDuration::Int(seconds)) => Ok(Some(Duration::from_secs(seconds.max(0) as u64))),
        Some(RawDuration::Float(seconds)) => {
            let seconds = if seconds.is_finite() {
                seconds.max(0.0)
            } else {
                0.0
            };
            Ok(Some(Duration::from_secs_f64(seconds)))
        }
    }
}

/// Serializes an optional duration as a human-readable string.
pub(crate) fn ser_opt_duration<S>(
    value: &Option<Duration>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match value {
        Some(duration) => serializer.serialize_str(&format_duration(*duration)),
        None => serializer.serialize_none(),
    }
}

/// Serializes a duration as whole milliseconds.
pub(crate) fn ser_duration_millis<S>(value: &Duration, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_u64(value.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_go_style_durations() {
        assert_eq!(parse_duration("5s"), Some(Duration::from_secs(5)));
        assert_eq!(parse_duration("250ms"), Some(Duration::from_millis(250)));
        assert_eq!(parse_duration("1.5s"), Some(Duration::from_millis(1_500)));
        assert_eq!(parse_duration("1m30s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration("100us"), Some(Duration::from_micros(100)));
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("5"), None);
        assert_eq!(parse_duration("-5s"), None);
        assert_eq!(parse_duration("nope"), None);
    }

    #[test]
    fn formats_durations_compactly() {
        assert_eq!(format_duration(Duration::ZERO), "0s");
        assert_eq!(format_duration(Duration::from_millis(200)), "200ms");
        assert_eq!(format_duration(Duration::from_secs(10)), "10s");
        assert_eq!(format_duration(Duration::from_millis(1_500)), "1.5s");
        assert_eq!(format_duration(Duration::from_secs(90)), "1m30s");
    }
}
