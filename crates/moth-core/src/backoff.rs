//! Exponential backoff with full jitter, and `Retry-After` parsing.
//!
//! Full jitter (random in `[0, exp)`) is used rather than plain exponential
//! growth because a fleet of connections that all failed against the same host
//! (or the same 429) will otherwise retry in lockstep and re-create the
//! thundering herd that caused the failure.
//!
//! This module is pure: it computes delays and parses headers. The retry loop
//! itself lives in `moth-engine`, where a timer and an abort signal exist.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

/// Delay before the first retry, in milliseconds.
pub const DEFAULT_BASE_DELAY_MS: u64 = 500;
/// Upper bound on any single delay, in milliseconds.
pub const DEFAULT_MAX_DELAY_MS: u64 = 60_000;
/// Growth factor per attempt.
pub const DEFAULT_FACTOR: f64 = 2.0;
/// `0` = no jitter (tests), `1` = full jitter (production).
pub const DEFAULT_JITTER_RATIO: f64 = 1.0;
/// Hard cap on attempts.
pub const DEFAULT_MAX_ATTEMPTS: u32 = 6;
/// `Retry-After` hints are clamped to five minutes.
pub const MAX_RETRY_AFTER_MS: u64 = 5 * 60_000;

/// Tuning for [`compute_backoff_delay`].
#[derive(Clone, Copy)]
pub struct BackoffOptions {
    /// Delay before the first retry, milliseconds.
    pub base_delay_ms: u64,
    /// Upper bound on any single delay.
    pub max_delay_ms: u64,
    /// Growth factor per attempt.
    pub factor: f64,
    /// `0` = no jitter (tests), `1` = full jitter (production).
    pub jitter_ratio: f64,
    /// Hard cap on attempts; the retry loop uses it, not the delay math.
    pub max_attempts: u32,
    /// Random sample in `[0, 1)`, injected for deterministic tests.
    pub random: Option<fn() -> f64>,
}

impl Default for BackoffOptions {
    fn default() -> Self {
        Self {
            base_delay_ms: DEFAULT_BASE_DELAY_MS,
            max_delay_ms: DEFAULT_MAX_DELAY_MS,
            factor: DEFAULT_FACTOR,
            jitter_ratio: DEFAULT_JITTER_RATIO,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            random: None,
        }
    }
}

/// Computes the delay before attempt number `attempt` (1-based).
///
/// Attempts below 1 are treated as the first attempt, matching the
/// TypeScript `Math.max(0, attempt - 1)` clamp.
pub fn compute_backoff_delay(attempt: u32, options: &BackoffOptions) -> u64 {
    let base = options.base_delay_ms as f64;
    let max = options.max_delay_ms as f64;
    let factor = options.factor;
    let jitter_ratio = options.jitter_ratio;
    let random = options.random.unwrap_or(default_random)();

    let exponent = attempt.saturating_sub(1).min(i32::MAX as u32) as i32;
    let exponential = base * factor.powi(exponent);
    let capped = exponential.min(max);
    if jitter_ratio <= 0.0 {
        return round_delay(capped);
    }
    // Full jitter keeps the expected value at half the ceiling, which
    // empirically converges much faster than a fixed window.
    let jittered = capped * (1.0 - jitter_ratio) + capped * jitter_ratio * random;
    round_delay(jittered.max(0.0))
}

fn round_delay(value: f64) -> u64 {
    if value.is_nan() || value <= 0.0 {
        0
    } else if value >= u64::MAX as f64 {
        u64::MAX
    } else {
        value.round() as u64
    }
}

/// Returns a random sample in `[0, 1)` without a `rand` dependency.
///
/// `RandomState` is seeded from OS entropy, so each instance hashes to a
/// different value.
fn default_random() -> f64 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u8(0);
    (hasher.finish() >> 11) as f64 / (1u64 << 53) as f64
}

/// Converts a `Retry-After` header into milliseconds.
///
/// Handles both the delta-seconds and HTTP-date forms, clamps the result to
/// [`MAX_RETRY_AFTER_MS`] and treats a date in the past as zero. Returns `None`
/// for a missing, empty or unparseable header.
pub fn parse_retry_after(header: Option<&str>, now_ms: i64) -> Option<u64> {
    let trimmed = header?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        // An overflowing delta is effectively "as long as possible".
        let seconds = trimmed.parse::<u64>().unwrap_or(u64::MAX);
        return Some(seconds.saturating_mul(1000).min(MAX_RETRY_AFTER_MS));
    }
    let date = parse_http_date(trimmed)?;
    let delta = date.saturating_sub(now_ms).max(0);
    Some((delta as u64).min(MAX_RETRY_AFTER_MS))
}

/// Parses the three HTTP date forms (IMF-fixdate, RFC 850, asctime) into
/// milliseconds since the Unix epoch.
///
/// A timestamp without a zone is treated as UTC; the HTTP forms always carry
/// `GMT`.
fn parse_http_date(input: &str) -> Option<i64> {
    let input = input.trim();
    // Drop the leading weekday (and its comma) when present.
    let rest = match input.split_once(',') {
        Some((_, rest)) => rest.trim(),
        None => input,
    };
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    let zone_ok = |zone: Option<&&str>| match zone {
        None => true,
        Some(zone) => {
            zone.eq_ignore_ascii_case("GMT") || zone.eq_ignore_ascii_case("UTC")
        }
    };

    // IMF-fixdate: "06 Nov 1994 08:49:37 GMT"
    if (4..=5).contains(&tokens.len()) {
        let parsed = (
            tokens[0].parse::<u32>().ok(),
            month_number(tokens[1]),
            parse_year(tokens[2]),
            parse_time_of_day(tokens[3]),
        );
        if let (Some(day), Some(month), Some(year), Some(seconds)) = parsed {
            if zone_ok(tokens.get(4)) {
                return build_epoch_ms(day, month, year, seconds);
            }
        }
    }

    // RFC 850: "06-Nov-94 08:49:37 GMT"
    if (2..=3).contains(&tokens.len()) {
        let mut date = tokens[0].split('-');
        if let (Some(day), Some(month), Some(year), None) =
            (date.next(), date.next(), date.next(), date.next())
        {
            let parsed = (
                day.parse::<u32>().ok(),
                month_number(month),
                parse_year(year),
                parse_time_of_day(tokens[1]),
            );
            if let (Some(day), Some(month), Some(year), Some(seconds)) = parsed {
                if zone_ok(tokens.get(2)) {
                    return build_epoch_ms(day, month, year, seconds);
                }
            }
        }
    }

    // asctime: "Sun Nov  6 08:49:37 1994"
    if tokens.len() == 5 {
        let parsed = (
            month_number(tokens[1]),
            tokens[2].parse::<u32>().ok(),
            parse_time_of_day(tokens[3]),
            parse_year(tokens[4]),
        );
        if let (Some(month), Some(day), Some(seconds), Some(year)) = parsed {
            return build_epoch_ms(day, month, year, seconds);
        }
    }

    None
}

fn build_epoch_ms(day: u32, month: u32, year: i64, seconds_of_day: i64) -> Option<i64> {
    if day == 0 || day > 31 || month == 0 || month > 12 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    days.checked_mul(86_400)?
        .checked_add(seconds_of_day)?
        .checked_mul(1000)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's
/// algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (i64::from(month) + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn month_number(name: &str) -> Option<u32> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    MONTHS
        .iter()
        .position(|month| month.eq_ignore_ascii_case(name))
        .map(|index| index as u32 + 1)
}

fn parse_year(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let year: i64 = text.parse().ok()?;
    if text.len() == 2 {
        // RFC 850 two-digit year: 94 -> 1994, 24 -> 2024.
        Some(if year < 50 { 2000 + year } else { 1900 + year })
    } else {
        Some(year)
    }
}

/// Parses "HH:MM:SS" into seconds since midnight.
fn parse_time_of_day(text: &str) -> Option<i64> {
    let mut parts = text.split(':');
    let hour = parse_clock_field(parts.next()?)?;
    let minute = parse_clock_field(parts.next()?)?;
    let second = parse_clock_field(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some(hour * 3600 + minute * 60 + second)
}

fn parse_clock_field(text: &str) -> Option<i64> {
    if text.is_empty() || text.len() > 2 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> BackoffOptions {
        BackoffOptions::default()
    }

    #[test]
    fn grows_exponentially_with_jitter_disabled() {
        let opts = BackoffOptions {
            base_delay_ms: 500,
            factor: 2.0,
            jitter_ratio: 0.0,
            ..options()
        };
        assert_eq!(compute_backoff_delay(1, &opts), 500);
        assert_eq!(compute_backoff_delay(2, &opts), 1000);
        assert_eq!(compute_backoff_delay(3, &opts), 2000);
        assert_eq!(compute_backoff_delay(4, &opts), 4000);
    }

    #[test]
    fn treats_attempt_zero_like_the_first_attempt() {
        let opts = BackoffOptions {
            base_delay_ms: 500,
            factor: 2.0,
            jitter_ratio: 0.0,
            ..options()
        };
        assert_eq!(compute_backoff_delay(0, &opts), 500);
    }

    #[test]
    fn caps_the_delay_at_max_delay_ms() {
        let opts = BackoffOptions {
            base_delay_ms: 500,
            factor: 2.0,
            max_delay_ms: 1500,
            jitter_ratio: 0.0,
            ..options()
        };
        assert_eq!(compute_backoff_delay(10, &opts), 1500);
    }

    #[test]
    fn returns_the_cap_for_random_one_and_zero_for_random_zero() {
        let base = BackoffOptions {
            base_delay_ms: 1000,
            factor: 2.0,
            max_delay_ms: 1000,
            jitter_ratio: 1.0,
            ..options()
        };
        assert_eq!(
            compute_backoff_delay(
                5,
                &BackoffOptions {
                    random: Some(|| 1.0),
                    ..base
                }
            ),
            1000
        );
        assert_eq!(
            compute_backoff_delay(
                5,
                &BackoffOptions {
                    random: Some(|| 0.0),
                    ..base
                }
            ),
            0
        );
        assert_eq!(
            compute_backoff_delay(
                1,
                &BackoffOptions {
                    random: Some(|| 0.5),
                    ..base
                }
            ),
            500
        );
    }

    #[test]
    fn interpolates_partial_jitter() {
        let opts = BackoffOptions {
            base_delay_ms: 1000,
            max_delay_ms: 1000,
            factor: 2.0,
            jitter_ratio: 0.5,
            random: Some(|| 0.0),
            ..options()
        };
        // Half fixed, half random: with random()=0 the delay is half the cap.
        assert_eq!(compute_backoff_delay(1, &opts), 500);
    }

    #[test]
    fn keeps_full_jitter_delays_within_the_cap() {
        for attempt in 1..=8 {
            let delay = compute_backoff_delay(
                attempt,
                &BackoffOptions {
                    base_delay_ms: 500,
                    max_delay_ms: 2000,
                    jitter_ratio: 1.0,
                    random: Some(|| 0.9999),
                    ..options()
                },
            );
            assert!(delay <= 2000);
        }
    }

    #[test]
    fn the_default_random_sample_is_a_fraction() {
        for _ in 0..16 {
            let sample = default_random();
            assert!((0.0..1.0).contains(&sample));
        }
    }

    #[test]
    fn parses_the_delta_seconds_form_into_milliseconds() {
        assert_eq!(parse_retry_after(Some("120"), 0), Some(120_000));
        assert_eq!(parse_retry_after(Some("  90 "), 0), Some(90_000));
        assert_eq!(parse_retry_after(Some("0"), 0), Some(0));
    }

    #[test]
    fn clamps_delta_seconds_to_five_minutes() {
        assert_eq!(parse_retry_after(Some("1000"), 0), Some(MAX_RETRY_AFTER_MS));
        assert_eq!(
            parse_retry_after(Some("99999999999999999999999999"), 0),
            Some(MAX_RETRY_AFTER_MS)
        );
    }

    /// 1994-11-06T08:49:37Z in milliseconds.
    const SAMPLE_NOW_MS: i64 = 784_111_777_000;

    #[test]
    fn parses_the_http_date_form_relative_to_now() {
        assert_eq!(
            parse_retry_after(Some("Sun, 06 Nov 1994 08:49:37 GMT"), SAMPLE_NOW_MS),
            Some(0)
        );
        assert_eq!(
            parse_retry_after(Some("Sun, 06 Nov 1994 08:50:37 GMT"), SAMPLE_NOW_MS),
            Some(60_000)
        );
    }

    #[test]
    fn accepts_the_obsolete_http_date_forms() {
        // RFC 850 and asctime denote the same instant as the IMF-fixdate above.
        assert_eq!(
            parse_retry_after(Some("Sunday, 06-Nov-94 08:49:37 GMT"), SAMPLE_NOW_MS),
            Some(0)
        );
        assert_eq!(
            parse_retry_after(Some("Sun Nov  6 08:49:37 1994"), SAMPLE_NOW_MS),
            Some(0)
        );
    }

    #[test]
    fn clamps_past_http_dates_to_zero_and_far_future_dates_to_five_minutes() {
        assert_eq!(
            parse_retry_after(Some("Sun, 06 Nov 1994 08:49:37 GMT"), SAMPLE_NOW_MS + 60_000),
            Some(0)
        );
        assert_eq!(
            parse_retry_after(Some("Sun, 06 Nov 1994 09:49:37 GMT"), SAMPLE_NOW_MS),
            Some(MAX_RETRY_AFTER_MS)
        );
    }

    #[test]
    fn returns_none_for_garbage_empty_and_missing_headers() {
        assert_eq!(parse_retry_after(Some("soon"), 0), None);
        assert_eq!(parse_retry_after(Some(""), 0), None);
        assert_eq!(parse_retry_after(Some("   "), 0), None);
        assert_eq!(parse_retry_after(None, 0), None);
        assert_eq!(parse_retry_after(Some("-5"), 0), None);
        assert_eq!(parse_retry_after(Some("Sun, 32 Nov 1994 08:49:37 GMT"), 0), None);
    }
}
