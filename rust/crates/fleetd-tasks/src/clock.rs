//! Wall-clock time in the spellings gen3 writes and reads: UTC epoch seconds and `YYYY-MM-DDTHH:MM:SSZ` stamps
//! (fleetd/pk.py epoch_ts, parse_ts_epoch), both fleetd_infra::time's; and this duty's own relative grammar,
//! `NNs/NNm/NNh/NNd` durations (fleetd/follow.py parse_duration), which infra leaves to callers.

use fleetd_infra::time::UtcTimestamp;

/// Now, as epoch seconds (0 for a wall clock outside years 0001-9999, as gen3's reader of a broken clock reads it).
pub fn now() -> f64 {
    UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64)
}

/// `NNs/NNm/NNh/NNd`, more than zero, as seconds.
pub fn parse_duration(text: &str) -> Option<u64> {
    let t = text.trim();
    let unit = match t.chars().last()? {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        _ => return None,
    };
    let n = &t[..t.len() - 1];
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(unit))
}

/// An instant: a duration from `now`, or a stamp (gen3 parse_when).
pub fn parse_when(text: &str, now: f64) -> Option<f64> {
    match parse_duration(text) {
        Some(rel) => Some(now + rel as f64),
        None => parse_stamp(text),
    }
}

/// A stamp fleet rows carry (full seconds, omitted seconds, a date alone; a trailing Z optional), read as gen3's
/// parse_ts_epoch reads it (fleetd_infra::time::UtcTimestamp::parse_iso_utc).
pub fn parse_stamp(text: &str) -> Option<f64> {
    UtcTimestamp::parse_iso_utc(text).map(UtcTimestamp::as_unix_f64)
}

/// The stamp gen3 writes for an instant, whole seconds, UTC.
pub fn iso(epoch: f64) -> String {
    if !epoch.is_finite() {
        return String::new();
    }
    UtcTimestamp::from_unix_parts(epoch.floor() as i64, 0)
        .map_or_else(String::new, UtcTimestamp::format_utc_seconds)
}

/// How long ago (positive) or from now (negative), in gen3's one word (fleetd/follow.py `_ago`).
pub fn ago(seconds: f64) -> String {
    let s = seconds.abs() as u64;
    let word = match s {
        0..=119 => format!("{s}s"),
        120..=7199 => format!("{}m", s / 60),
        7200..=172_799 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    };
    format!(
        "{word}{}",
        if seconds >= 0.0 { " ago" } else { " from now" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_round_trip_in_gen3s_spelling() {
        assert_eq!(iso(1_796_000_000.25), "2026-11-30T00:53:20Z");
        assert_eq!(parse_stamp("2026-11-30T00:53:20Z"), Some(1_796_000_000.0));
        assert_eq!(parse_stamp("2026-11-30T00:53"), Some(1_795_999_980.0));
        assert_eq!(parse_stamp("2026-11-30"), Some(1_795_996_800.0));
        assert_eq!(parse_stamp("2026-02-30"), None);
        assert_eq!(iso(951_782_400.0), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn durations_and_ages_read_as_gen3_reads_them() {
        assert_eq!(parse_duration("48h"), Some(172_800));
        assert_eq!(parse_duration("0h"), None);
        assert_eq!(parse_duration("h"), None);
        assert_eq!(ago(-172_799.5), "47h from now");
        assert_eq!(ago(30.0), "30s ago");
        assert_eq!(ago(-200_000.0), "2d from now");
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn iso_rejects_nan_instead_of_fabricating_unix_epoch() {
        assert_eq!(iso(f64::NAN), "");
        assert_eq!(iso(f64::INFINITY), "");
        assert_eq!(iso(f64::NEG_INFINITY), "");
    }
}
