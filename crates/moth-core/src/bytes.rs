//! Byte / duration / throughput formatting and parsing.
//!
//! These helpers are shared by the UI and the engine logs, so they keep the
//! exact text the TypeScript renderer expects (including the em dash used for
//! unknown values).

const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
const EM_DASH: &str = "—";
/// Beyond ~100 years an ETA is meaningless.
const MAX_ETA_SECONDS: f64 = 3.15e9;

/// Human-readable byte size, e.g. `1.5 MB`. Uses 1024-based units.
///
/// Non-finite or negative sizes render as an em dash.
pub fn format_bytes(bytes: f64, precision: usize) -> String {
    if !bytes.is_finite() || bytes < 0.0 {
        return EM_DASH.to_string();
    }
    if bytes < 1024.0 {
        return format!("{} B", bytes.round());
    }
    let mut value = bytes;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{:.*} {}", precision, value, UNITS[unit])
}

/// Transfer rate, e.g. `12.4 MB/s`. Zero, negative or non-finite rates render
/// as an em dash.
pub fn format_rate(bytes_per_second: f64) -> String {
    if !bytes_per_second.is_finite() || bytes_per_second <= 0.0 {
        return EM_DASH.to_string();
    }
    let precision = if bytes_per_second < 1024.0 * 100.0 {
        0
    } else {
        1
    };
    format!("{}/s", format_bytes(bytes_per_second, precision))
}

/// Compact duration: `3d 4h`, `12m 30s`, `45s`, `just now`.
///
/// Negative or non-finite durations render as an em dash.
pub fn format_duration(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return EM_DASH.to_string();
    }
    if seconds < 1.0 {
        return "just now".to_string();
    }
    let total = seconds.floor() as u64;
    let days = total / 86_400;
    let hours = (total % 86_400) / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m {secs}s")
    } else {
        format!("{secs}s")
    }
}

/// Parses `1.5MB`, `512 kbps`, `2GB` into bytes (or bytes/second for rates).
///
/// The grammar requires the trailing `b`; a prefix (`k`, `m`, `g`, `t`, `p`)
/// implies 1024-based units, while a bare `b` is 1000-based. Returns `None` for
/// anything unparseable or for a value that does not fit in `u64`.
pub fn parse_byte_size(input: &str) -> Option<u64> {
    let cleaned: String = input
        .trim()
        .to_lowercase()
        .chars()
        .filter(|character| !character.is_whitespace() && *character != ',')
        .collect();
    let bytes = cleaned.as_bytes();

    let mut cursor = 0;
    while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
        cursor += 1;
    }
    if cursor == 0 {
        return None;
    }
    if cursor < bytes.len() && bytes[cursor] == b'.' {
        cursor += 1;
        let fraction_start = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
            cursor += 1;
        }
        if cursor == fraction_start {
            return None;
        }
    }
    let value: f64 = cleaned.get(..cursor)?.parse().ok()?;

    let mut exponent = 0u32;
    let mut has_prefix = false;
    if let Some(prefix) = bytes.get(cursor) {
        exponent = match prefix {
            b'k' => 1,
            b'm' => 2,
            b'g' => 3,
            b't' => 4,
            b'p' => 5,
            _ => 0,
        };
        if exponent > 0 {
            has_prefix = true;
            cursor += 1;
        }
    }
    let has_i = bytes.get(cursor) == Some(&b'i');
    if has_i {
        cursor += 1;
    }
    if bytes.get(cursor) != Some(&b'b') {
        return None;
    }
    cursor += 1;
    let suffix = cleaned.get(cursor..)?;
    if !matches!(suffix, "" | "ps" | "its" | "/s") {
        return None;
    }

    let base: f64 = if has_i || has_prefix { 1024.0 } else { 1000.0 };
    let scaled = value * base.powi(exponent as i32);
    if !scaled.is_finite() || scaled < 0.0 {
        return None;
    }
    let rounded = scaled.round();
    if rounded > u64::MAX as f64 {
        return None;
    }
    Some(rounded as u64)
}

/// `0.42` -> `42%`. Non-finite fractions render as an em dash.
pub fn format_percent(fraction: f64, digits: usize) -> String {
    if !fraction.is_finite() {
        return EM_DASH.to_string();
    }
    format!("{:.*}%", digits, fraction * 100.0)
}

/// Remaining seconds from a rate, guarding against a stalled transfer.
///
/// Returns `None` when there is nothing left, the rate is not positive/finite,
/// or the estimate exceeds ~100 years.
pub fn estimate_eta(remaining_bytes: f64, bytes_per_second: f64) -> Option<f64> {
    if bytes_per_second <= 0.0 || remaining_bytes <= 0.0 {
        return None;
    }
    if !bytes_per_second.is_finite() {
        return None;
    }
    let eta = remaining_bytes / bytes_per_second;
    if eta > MAX_ETA_SECONDS { None } else { Some(eta) }
}

/// Clamps `value` into `[min, max]`, mirroring the TypeScript ternary exactly
/// (including its behaviour for NaN, which passes through).
pub fn clamp(value: f64, min: f64, max: f64) -> f64 {
    if value < min {
        min
    } else if value > max {
        max
    } else {
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_zero_bytes() {
        assert_eq!(format_bytes(0.0, 1), "0 B");
    }

    #[test]
    fn formats_sub_kb_values_without_decimals() {
        assert_eq!(format_bytes(512.0, 1), "512 B");
        assert_eq!(format_bytes(1023.0, 1), "1023 B");
        assert_eq!(format_bytes(1023.6, 1), "1024 B");
    }

    #[test]
    fn walks_the_unit_ladder_with_1024_based_units() {
        assert_eq!(format_bytes(1024.0, 1), "1.0 KB");
        assert_eq!(format_bytes(1536.0, 1), "1.5 KB");
        assert_eq!(format_bytes(5.0 * 1024f64.powi(2), 1), "5.0 MB");
        assert_eq!(format_bytes(2.0 * 1024f64.powi(3), 1), "2.0 GB");
        assert_eq!(format_bytes(3.0 * 1024f64.powi(4), 1), "3.0 TB");
        assert_eq!(format_bytes(1024f64.powi(5), 1), "1.0 PB");
        // PB is the last unit: larger values keep counting in PB.
        assert_eq!(format_bytes(1024f64.powi(6), 1), "1024.0 PB");
    }

    #[test]
    fn honours_the_precision_argument() {
        assert_eq!(format_bytes(1536.0, 2), "1.50 KB");
        assert_eq!(format_bytes(1536.0, 0), "2 KB");
    }

    #[test]
    fn formats_negative_and_non_finite_sizes_as_an_em_dash() {
        // Deliberate guard: unknown sizes render as '—' in the UI.
        assert_eq!(format_bytes(-1.0, 1), EM_DASH);
        assert_eq!(format_bytes(f64::NAN, 1), EM_DASH);
        assert_eq!(format_bytes(f64::INFINITY, 1), EM_DASH);
        assert_eq!(format_bytes(f64::NEG_INFINITY, 1), EM_DASH);
    }

    #[test]
    fn formats_zero_negative_or_non_finite_rates_as_an_em_dash() {
        assert_eq!(format_rate(0.0), EM_DASH);
        assert_eq!(format_rate(-100.0), EM_DASH);
        assert_eq!(format_rate(f64::NAN), EM_DASH);
        assert_eq!(format_rate(f64::INFINITY), EM_DASH);
    }

    #[test]
    fn appends_per_second_to_a_byte_size() {
        assert_eq!(format_rate(512.0), "512 B/s");
        assert_eq!(format_rate(1024.0 * 1024.0), "1.0 MB/s");
    }

    #[test]
    fn uses_zero_decimals_below_100_kb_per_second_and_one_above() {
        assert_eq!(format_rate(50.0 * 1024.0), "50 KB/s");
        assert_eq!(format_rate(150.0 * 1024.0), "150.0 KB/s");
    }

    #[test]
    fn says_just_now_for_sub_second_durations() {
        assert_eq!(format_duration(0.0), "just now");
        assert_eq!(format_duration(0.5), "just now");
    }

    #[test]
    fn formats_seconds_minutes_and_hours_compactly() {
        assert_eq!(format_duration(45.0), "45s");
        assert_eq!(format_duration(90.0), "1m 30s");
        assert_eq!(format_duration(3661.0), "1h 1m");
        assert_eq!(format_duration(3600.0), "1h 0m");
        assert_eq!(format_duration(59.9), "59s");
    }

    #[test]
    fn formats_days_as_days_and_hours() {
        assert_eq!(format_duration(90_000.0), "1d 1h");
        assert_eq!(format_duration(86_400.0), "1d 0h");
    }

    #[test]
    fn formats_negative_or_non_finite_durations_as_an_em_dash() {
        assert_eq!(format_duration(-5.0), EM_DASH);
        assert_eq!(format_duration(f64::NAN), EM_DASH);
        assert_eq!(format_duration(f64::INFINITY), EM_DASH);
    }

    #[test]
    fn parses_decimal_megabytes() {
        assert_eq!(parse_byte_size("1.5MB"), Some((1.5 * 1024f64.powi(2)).round() as u64));
    }

    #[test]
    fn parses_kilobit_per_second_rates_into_bytes() {
        // A prefix implies 1024-based units even without the `i`.
        assert_eq!(parse_byte_size("512kbps"), Some(512 * 1024));
    }

    #[test]
    fn parses_gigabytes_with_an_explicit_b_suffix() {
        assert_eq!(parse_byte_size("2GB"), Some(2 * 1024 * 1024 * 1024));
    }

    #[test]
    fn is_case_insensitive_and_tolerates_whitespace() {
        assert_eq!(parse_byte_size("1.5 MB"), parse_byte_size("1.5MB"));
        assert_eq!(parse_byte_size("1mb"), parse_byte_size("1MB"));
        assert_eq!(parse_byte_size("1,024KB"), Some(1024 * 1024));
    }

    #[test]
    fn parses_plain_bytes_without_a_prefix() {
        assert_eq!(parse_byte_size("1b"), Some(1));
        // No prefix means exponent 0, so the value is rounded to whole bytes.
        assert_eq!(parse_byte_size("1.5b"), Some(2));
        assert_eq!(parse_byte_size("1bps"), Some(1));
        assert_eq!(parse_byte_size("1b/s"), Some(1));
    }

    #[test]
    fn parses_binary_suffixes() {
        assert_eq!(parse_byte_size("1kib"), Some(1024));
        assert_eq!(parse_byte_size("1kb"), Some(1024));
        assert_eq!(parse_byte_size("1mbits"), Some(1024 * 1024));
        assert_eq!(parse_byte_size("1mb/s"), Some(1024 * 1024));
        // No prefix and no `i`: 1000-based, exponent 0.
        assert_eq!(parse_byte_size("512ib"), Some(512));
    }

    #[test]
    fn returns_none_when_the_mandatory_b_suffix_is_missing() {
        // The grammar requires a trailing B, so a bare "2G" is garbage by design.
        assert_eq!(parse_byte_size("2G"), None);
        assert_eq!(parse_byte_size("1m"), None);
    }

    #[test]
    fn returns_none_for_garbage_empty_or_unitless_input() {
        assert_eq!(parse_byte_size("hello"), None);
        assert_eq!(parse_byte_size(""), None);
        assert_eq!(parse_byte_size("   "), None);
        assert_eq!(parse_byte_size("10"), None);
        assert_eq!(parse_byte_size("1.5.5MB"), None);
        assert_eq!(parse_byte_size(".5MB"), None);
        assert_eq!(parse_byte_size("1.5MBx"), None);
    }

    #[test]
    fn returns_none_for_values_that_do_not_fit_in_u64() {
        assert_eq!(parse_byte_size("99999999999999999999999999PB"), None);
    }

    #[test]
    fn converts_a_fraction_to_percent() {
        assert_eq!(format_percent(0.42, 0), "42%");
        assert_eq!(format_percent(1.0, 0), "100%");
        assert_eq!(format_percent(0.0, 0), "0%");
    }

    #[test]
    fn honours_the_digits_argument_for_percent() {
        assert_eq!(format_percent(0.1234, 1), "12.3%");
        assert_eq!(format_percent(0.1234, 2), "12.34%");
    }

    #[test]
    fn formats_non_finite_percentages_as_an_em_dash() {
        assert_eq!(format_percent(f64::NAN, 0), EM_DASH);
        assert_eq!(format_percent(f64::INFINITY, 0), EM_DASH);
    }

    #[test]
    fn divides_remaining_bytes_by_the_rate() {
        assert_eq!(estimate_eta(1000.0, 100.0), Some(10.0));
    }

    #[test]
    fn returns_none_for_a_zero_or_stalled_rate() {
        assert_eq!(estimate_eta(100.0, 0.0), None);
        assert_eq!(estimate_eta(100.0, -5.0), None);
    }

    #[test]
    fn returns_none_for_a_non_finite_rate() {
        assert_eq!(estimate_eta(100.0, f64::NAN), None);
        assert_eq!(estimate_eta(100.0, f64::INFINITY), None);
    }

    #[test]
    fn returns_none_when_there_is_nothing_left() {
        assert_eq!(estimate_eta(0.0, 100.0), None);
        assert_eq!(estimate_eta(-10.0, 100.0), None);
    }

    #[test]
    fn returns_none_when_the_estimate_exceeds_a_century() {
        assert_eq!(estimate_eta(1e12, 1.0), None);
        // Exactly at the cap is still reported.
        assert_eq!(estimate_eta(MAX_ETA_SECONDS, 1.0), Some(MAX_ETA_SECONDS));
        assert_eq!(estimate_eta(MAX_ETA_SECONDS + 1.0, 1.0), None);
    }

    #[test]
    fn passes_through_values_inside_the_clamp_range() {
        assert_eq!(clamp(5.0, 0.0, 10.0), 5.0);
    }

    #[test]
    fn clamps_to_min_and_max() {
        assert_eq!(clamp(-3.0, 0.0, 10.0), 0.0);
        assert_eq!(clamp(99.0, 0.0, 10.0), 10.0);
    }

    #[test]
    fn clamp_mirrors_the_ternary_for_nan_and_inverted_bounds() {
        assert!(clamp(f64::NAN, 0.0, 10.0).is_nan());
        // min > max: the first branch wins, exactly like the TS ternary.
        assert_eq!(clamp(5.0, 10.0, 0.0), 10.0);
    }
}
