//! Peak/off-peak pricing windows and USD cost estimation.

use chrono::{DateTime, Datelike, Timelike, Utc, Weekday};

use crate::Config;

/// Reports whether `t` falls inside a peak pricing window.
///
/// Peak windows are Monday through Friday, `01:00-04:00` UTC and
/// `06:00-10:00` UTC. Intervals are half-open: `[01:00, 04:00)` and
/// `[06:00, 10:00)`.
pub fn is_peak_utc<Tz: chrono::TimeZone>(t: DateTime<Tz>) -> bool {
    let t = t.with_timezone(&Utc);
    match t.weekday() {
        Weekday::Sat | Weekday::Sun => false,
        Weekday::Mon | Weekday::Tue | Weekday::Wed | Weekday::Thu | Weekday::Fri => {
            let hour = t.hour();
            (1..4).contains(&hour) || (6..10).contains(&hour)
        }
    }
}

impl Config {
    /// Estimates the USD cost of a request using the pricing entry for `model`.
    ///
    /// Unknown models cost `0`; pricing is never hardcoded here. Token counts
    /// are absolute token counts (not millions).
    pub fn estimate_cost<Tz: chrono::TimeZone>(
        &self,
        model: &str,
        cache_hit_tokens: u64,
        cache_miss_tokens: u64,
        completion_tokens: u64,
        now: DateTime<Tz>,
    ) -> f64 {
        let Some(pricing) = self.pricing.get(model) else {
            return 0.0;
        };

        let (hit_rate, miss_rate, output_rate) = if is_peak_utc(now) {
            (
                pricing.peak_cache_hit_per_m,
                pricing.peak_cache_miss_per_m,
                pricing.peak_output_per_m,
            )
        } else {
            (
                pricing.off_peak_cache_hit_per_m,
                pricing.off_peak_cache_miss_per_m,
                pricing.off_peak_output_per_m,
            )
        };

        cache_hit_tokens as f64 / 1_000_000.0 * hit_rate
            + cache_miss_tokens as f64 / 1_000_000.0 * miss_rate
            + completion_tokens as f64 / 1_000_000.0 * output_rate
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModelPricing;
    use chrono::{FixedOffset, TimeZone as _};

    fn monday(hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2024, 1, 1, hour, minute, 0).unwrap()
    }

    #[test]
    fn peak_windows_are_half_open_and_weekday_only() {
        let cases = [
            ("monday 00:00", monday(0, 0), false),
            ("monday 00:59", monday(0, 59), false),
            ("monday 01:00 starts window", monday(1, 0), true),
            ("monday 03:59 in window", monday(3, 59), true),
            ("monday 04:00 half-open end", monday(4, 0), false),
            ("monday 05:59 between windows", monday(5, 59), false),
            ("monday 06:00 starts window", monday(6, 0), true),
            ("monday 09:59 in window", monday(9, 59), true),
            ("monday 10:00 half-open end", monday(10, 0), false),
            (
                "friday 02:00",
                Utc.with_ymd_and_hms(2024, 1, 5, 2, 0, 0).unwrap(),
                true,
            ),
            (
                "friday 07:00",
                Utc.with_ymd_and_hms(2024, 1, 5, 7, 0, 0).unwrap(),
                true,
            ),
            (
                "saturday 02:00",
                Utc.with_ymd_and_hms(2024, 1, 6, 2, 0, 0).unwrap(),
                false,
            ),
            (
                "sunday 07:00",
                Utc.with_ymd_and_hms(2024, 1, 7, 7, 0, 0).unwrap(),
                false,
            ),
        ];
        for (name, time, want) in cases {
            assert_eq!(is_peak_utc(time), want, "{name}");
        }

        let offset = FixedOffset::east_opt(5 * 3600).unwrap();
        assert!(!is_peak_utc(
            offset.with_ymd_and_hms(2024, 1, 1, 2, 0, 0).unwrap()
        ));
        assert!(is_peak_utc(
            offset.with_ymd_and_hms(2024, 1, 1, 8, 0, 0).unwrap()
        ));
    }

    #[test]
    fn estimate_cost_uses_peak_and_off_peak_rates() {
        let config = Config::default();
        let peak = monday(2, 0);
        let off_peak = Utc.with_ymd_and_hms(2024, 1, 6, 2, 0, 0).unwrap();

        let cases = [
            (
                "flash off-peak one million of each",
                "deepseek-flash",
                1_000_000,
                1_000_000,
                1_000_000,
                off_peak,
                0.003 + 0.15 + 0.60,
            ),
            (
                "flash peak one million of each",
                "deepseek-flash",
                1_000_000,
                1_000_000,
                1_000_000,
                peak,
                0.006 + 0.30 + 1.20,
            ),
            (
                "flash peak partial tokens",
                "deepseek-flash",
                500_000,
                250_000,
                100_000,
                peak,
                0.5 * 0.006 + 0.25 * 0.30 + 0.1 * 1.20,
            ),
            (
                "v4-pro peak one million of each",
                "deepseek-v4-pro",
                1_000_000,
                1_000_000,
                1_000_000,
                peak,
                0.044 + 1.32 + 3.96,
            ),
            (
                "v4-pro off-peak one million of each",
                "deepseek-v4-pro",
                1_000_000,
                1_000_000,
                1_000_000,
                off_peak,
                0.022 + 0.66 + 1.98,
            ),
            (
                "unknown model",
                "no-such-model",
                1_000_000,
                1_000_000,
                1_000_000,
                peak,
                0.0,
            ),
            ("zero tokens", "deepseek-flash", 0, 0, 0, peak, 0.0),
        ];

        for (name, model, hit, miss, completion, now, want) in cases {
            let got = config.estimate_cost(model, hit, miss, completion, now);
            assert!((got - want).abs() <= 1e-12, "{name}: {got} != {want}");
        }
    }

    #[test]
    fn estimate_cost_uses_overridden_pricing() {
        let mut config = Config::default();
        config.pricing.insert(
            "custom".to_string(),
            ModelPricing {
                off_peak_cache_hit_per_m: 1.0,
                off_peak_cache_miss_per_m: 2.0,
                off_peak_output_per_m: 3.0,
                ..ModelPricing::default()
            },
        );
        let off_peak = Utc.with_ymd_and_hms(2024, 1, 6, 2, 0, 0).unwrap();
        let got = config.estimate_cost("custom", 1_000_000, 1_000_000, 1_000_000, off_peak);
        assert!((got - 6.0).abs() <= 1e-12, "{got}");
    }
}
