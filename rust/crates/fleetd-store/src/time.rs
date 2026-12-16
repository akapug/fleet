//! Duty 11's wall-clock and timestamp compatibility over the shared UTC calendar.
//!
//! Event and change ledgers, note timestamps, entry metadata, and settings expiry
//! persist whole UTC seconds. Entry/notes expiry text is stored by the caller;
//! this adapter preserves its old read grammar and f64 comparisons for expiry,
//! JIT cache horizons, recency, lint, and backup freshness.

use fleetd_infra::time::UtcTimestamp;

// One Gregorian cycle lets the adapter reuse the checked calendar even for the
// old API's expanded years and its finite f64-to-i64 saturation semantics.
const CYCLE_YEARS: i64 = 400;
const CYCLE_SECONDS: i64 = 146_097 * 86_400;

/// Current UTC Unix timestamp in seconds.
pub fn now() -> f64 {
    UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64)
}

/// Persist the containing UTC second (floor, not truncation, before 1970).
pub fn iso_utc(epoch: f64) -> Option<String> {
    if !epoch.is_finite() {
        return None;
    }
    let seconds = epoch.floor() as i64;
    if let Some(stamp) = UtcTimestamp::from_unix_parts(seconds, 0) {
        return Some(stamp.format_utc_seconds());
    }
    let cycle = seconds.div_euclid(CYCLE_SECONDS);
    let stamp =
        UtcTimestamp::from_unix_parts(seconds.rem_euclid(CYCLE_SECONDS), 0)?.format_utc_seconds();
    let (year, suffix) = stamp.split_at(4);
    let year = year.parse::<i64>().ok()? + cycle * CYCLE_YEARS;
    Some(format!("{year:04}{suffix}"))
}

/// Read the original Duty 11 ISO subset. In particular it requires seconds
/// when a clock is present, carries `:60`, and rounds decimal fractions as
/// f64 rather than first quantizing them to nanoseconds.
pub fn iso_epoch(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.len() < 10 || !s.is_ascii() {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let midnight = legacy_midnight(&s[..10])?;
    if s.len() == 10 {
        return Some(midnight as f64);
    }
    let sep = b[10];
    if sep != b'T' && sep != b't' && sep != b' ' {
        return None;
    }
    let rest = &s[11..];
    if rest.len() < 8 || rest.as_bytes()[2] != b':' || rest.as_bytes()[5] != b':' {
        return None;
    }
    let hour: i64 = rest[0..2].parse().ok()?;
    let minute: i64 = rest[3..5].parse().ok()?;
    let second: i64 = rest[6..8].parse().ok()?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }
    let mut tail = &rest[8..];
    let mut frac = 0.0_f64;
    if let Some(after_dot) = tail.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len == 0 {
            return None;
        }
        let frac_str = &after_dot[..digits_len];
        let val: f64 = format!("0.{frac_str}").parse().ok()?;
        frac = val;
        tail = &after_dot[digits_len..];
    }
    let offset_secs: i64 = if tail.is_empty() || tail == "Z" || tail == "z" {
        0
    } else {
        let tb = tail.as_bytes();
        let sign = match tb[0] {
            b'+' => 1_i64,
            b'-' => -1_i64,
            _ => return None,
        };
        let off = &tail[1..];
        let (oh, om) = if off.len() == 5 && off.as_bytes()[2] == b':' {
            (
                off[0..2].parse::<i64>().ok()?,
                off[3..5].parse::<i64>().ok()?,
            )
        } else if off.len() == 4 {
            (
                off[0..2].parse::<i64>().ok()?,
                off[2..4].parse::<i64>().ok()?,
            )
        } else {
            return None;
        };
        if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
            return None;
        }
        sign * (oh * 3600 + om * 60)
    };
    let total = midnight + hour * 3600 + minute * 60 + second - offset_secs;
    Some(total as f64 + frac)
}

/// Parse a relative duration (`30s`, `15m`, `2h`, `7d`, `1w`) into seconds.
pub fn parse_duration_secs(spec: &str) -> Option<f64> {
    let s = spec.trim();
    if s.len() < 2 || !s.is_ascii() {
        return None;
    }
    let (num, unit) = s.split_at(s.len() - 1);
    let n: f64 = num.parse().ok()?;
    if !n.is_finite() || n <= 0.0 {
        return None;
    }
    let mult = match unit {
        "s" | "S" => 1.0,
        "m" | "M" => 60.0,
        "h" | "H" => 3600.0,
        "d" | "D" => 86_400.0,
        "w" | "W" => 604_800.0,
        _ => return None,
    };
    Some(n * mult)
}

/// Parse an `--until` argument as either an absolute ISO-8601 timestamp or a relative duration from `now`.
pub fn parse_until_epoch(spec: &str, now_secs: f64) -> Option<f64> {
    if let Some(ts) = iso_epoch(spec) {
        return Some(ts);
    }
    parse_duration_secs(spec).map(|delta| now_secs + delta)
}

// The caller has checked the ten ASCII bytes and separators. Preserve fields
// that Rust's integer parser historically admitted (e.g. +970 or +1) and
// carry whole cycles back after letting the shared calendar validate the date.
fn legacy_midnight(date: &str) -> Option<i64> {
    if let Some(stamp) = UtcTimestamp::parse_iso_utc(date) {
        return Some(stamp.unix_parts().0);
    }
    let year: i64 = date[..4].parse().ok()?;
    let month: u32 = date[5..7].parse().ok()?;
    let day: u32 = date[8..].parse().ok()?;
    let mapped = year.rem_euclid(CYCLE_YEARS) + CYCLE_YEARS;
    let stamp = UtcTimestamp::parse_iso_utc(&format!("{mapped:04}-{month:02}-{day:02}"))?;
    Some(stamp.unix_parts().0 + (year - mapped) / CYCLE_YEARS * CYCLE_SECONDS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_round_trip_and_offsets() {
        let epoch = iso_epoch("2026-12-03T09:25:38Z").unwrap();
        assert_eq!(iso_utc(epoch).unwrap(), "2026-12-03T09:25:38Z");
        let with_offset = iso_epoch("2026-12-03T01:25:38-08:00").unwrap();
        assert!((epoch - with_offset).abs() < 1e-6);
        let date_only = iso_epoch("2026-12-03").unwrap();
        assert_eq!(iso_utc(date_only).unwrap(), "2026-12-03T00:00:00Z");
    }

    // These synthetic cases run unchanged against the landed Duty 11 implementation.
    #[test]
    fn duty11_wire_timestamp_parity() {
        for (epoch, stamp) in [
            (42.75, "1970-01-01T00:00:42Z"),
            (-0.25, "1969-12-31T23:59:59Z"),
            (-86_400.25, "1969-12-30T23:59:59Z"),
            (-62_135_596_801.0, "0000-12-31T23:59:59Z"),
            (253_402_300_800.0, "10000-01-01T00:00:00Z"),
        ] {
            assert_eq!(iso_utc(epoch).as_deref(), Some(stamp));
        }
        assert_eq!(iso_utc(f64::NAN), None);
        assert_eq!(iso_utc(f64::INFINITY), None);
    }

    #[test]
    fn duty11_input_timestamp_parity() {
        for (stamp, epoch) in [
            (" 1970-01-01 ", 0.0_f64),
            ("1970-01-01t00:00:00.25z", 0.25),
            ("1970-01-01 00:00:00.25", 0.25),
            ("1970-01-01T00:00:00.75+0001", -59.25),
            (
                "1969-12-31T23:59:59.999999999999Z",
                -1.0 + 0.999_999_999_999,
            ),
            ("1969-12-31T23:59:60.125+00:00", 0.125),
            ("+970-+1-+1T+0:+0:+0++0:+0", -31_556_908_800.0),
            ("0000-12-31T23:59:59Z", -62_135_596_801.0),
            ("0001-01-01T00:00:00+00:01", -62_135_596_860.0),
            ("9999-12-31T23:59:59-00:01", 253_402_300_859.0),
        ] {
            assert_eq!(
                iso_epoch(stamp).unwrap().to_bits(),
                epoch.to_bits(),
                "{stamp}"
            );
        }
        for stamp in [
            "19700101",
            "1970-01-01Z",
            "1970-01-01T00:00Z",
            "1970-01-01T24:00:00Z",
            "1970-01-01T00:00:00+01",
            "1970-01-01T00:00:00+01:00:00",
            "1900-02-29",
        ] {
            assert_eq!(iso_epoch(stamp), None, "{stamp}");
        }
        let expiry = parse_until_epoch("0.5s", -0.75).unwrap();
        assert_eq!(iso_utc(expiry).as_deref(), Some("1969-12-31T23:59:59Z"));
    }

    #[test]
    fn gen3_offset_iso8601_round_trip() {
        // 2026-12-03T09:25:38Z == 1_796_289_938 UTC epoch seconds.
        const TARGET_SECS: i64 = 1_796_289_938;
        const TARGET_ISO: &str = "2026-12-03T09:25:38Z";

        for (raw, expected_nanos, expected_frac) in [
            ("2026-12-03T09:25:38Z", 0_u32, 0.0_f64),
            ("2026-12-03T09:25:38+00:00", 0, 0.0),
            ("2026-12-03T01:25:38-08:00", 0, 0.0),
            ("2026-12-03T14:55:38+05:30", 0, 0.0),
            ("2026-12-03T09:25:38.250000+00:00", 250_000_000, 0.25),
            ("2026-12-03T01:25:38.123456-08:00", 123_456_000, 0.123_456),
            ("2026-12-03T14:55:38.500+05:30", 500_000_000, 0.5),
            ("2026-12-03T09:25:38.75Z", 750_000_000, 0.75),
        ] {
            let epoch = iso_epoch(raw).unwrap_or_else(|| panic!("store failed to parse {raw}"));
            assert_eq!(
                epoch.floor() as i64,
                TARGET_SECS,
                "store epoch sec for {raw}"
            );
            assert!(
                (epoch - (TARGET_SECS as f64 + expected_frac)).abs() < 1e-6,
                "store fractional epoch for {raw}: got {epoch}"
            );
            assert_eq!(
                iso_utc(epoch).as_deref(),
                Some(TARGET_ISO),
                "store round-trip for {raw}"
            );

            let infra_rfc = UtcTimestamp::parse_rfc3339(raw)
                .unwrap_or_else(|| panic!("infra parse_rfc3339 failed for {raw}"));
            let infra_iso = UtcTimestamp::parse_iso_utc(raw)
                .unwrap_or_else(|| panic!("infra parse_iso_utc failed for {raw}"));
            assert_eq!(infra_rfc, infra_iso, "infra parsers diverged for {raw}");
            assert_eq!(
                infra_rfc.unix_parts(),
                (TARGET_SECS, expected_nanos),
                "infra unix_parts for {raw}"
            );
            assert_eq!(
                infra_rfc.format_utc_seconds(),
                TARGET_ISO,
                "infra round-trip for {raw}"
            );
        }

        // Date-boundary crossings via timezone offsets must land on the exact UTC second.
        for (raw, expected_secs, expected_iso) in [
            (
                "2026-12-02T22:00:00-08:00",
                1_796_277_600_i64,
                "2026-12-03T06:00:00Z",
            ),
            (
                "2026-12-04T01:30:00+05:30",
                1_796_328_000_i64,
                "2026-12-03T20:00:00Z",
            ),
        ] {
            let epoch = iso_epoch(raw).unwrap();
            assert_eq!(epoch as i64, expected_secs, "store rollover for {raw}");
            assert_eq!(iso_utc(epoch).as_deref(), Some(expected_iso));
            let infra = UtcTimestamp::parse_rfc3339(raw).unwrap();
            assert_eq!(
                infra.unix_parts(),
                (expected_secs, 0),
                "infra rollover for {raw}"
            );
            assert_eq!(infra.format_utc_seconds(), expected_iso);
        }
    }

    #[test]
    fn corrupt_timestamps_never_fall_back_to_now() {
        let now_secs = 1_796_289_938.0_f64;
        for corrupt in [
            "",
            "   ",
            "not-a-timestamp",
            "2026-13-45T99:99:99Z",
            "2026-02-29T12:00:00Z",
            "2026-12-03T09:25:38+25:00",
            "2026-12-03T09:25:38-00:60",
            "2026-12-03T09:25:38.Z",
            "2026-12-03T09:25:38+00:00garbage",
            "0s",
            "-5m",
            "NaNs",
            "infs",
        ] {
            assert_eq!(
                iso_epoch(corrupt),
                None,
                "iso_epoch({corrupt:?}) must stay None"
            );
            assert_eq!(
                parse_until_epoch(corrupt, now_secs),
                None,
                "parse_until_epoch({corrupt:?}) must stay None, never now"
            );
            assert_eq!(
                UtcTimestamp::parse_rfc3339(corrupt),
                None,
                "parse_rfc3339({corrupt:?}) must stay None"
            );
            assert_eq!(
                UtcTimestamp::parse_iso_utc(corrupt),
                None,
                "parse_iso_utc({corrupt:?}) must stay None"
            );
        }
    }

    #[test]
    fn duration_parsing() {
        assert_eq!(parse_duration_secs("30s"), Some(30.0));
        assert_eq!(parse_duration_secs("2h"), Some(7200.0));
        assert_eq!(parse_duration_secs("7d"), Some(604_800.0));
        assert_eq!(parse_duration_secs("bad"), None);
    }

    #[test]
    fn prod_panic_audit_duration_rejects_multibyte_utf8() {
        assert_eq!(parse_duration_secs("10é"), None);
        assert_eq!(parse_duration_secs("€"), None);
        assert_eq!(parse_until_epoch("10é", 1_700_000_000.0), None);
    }
}
