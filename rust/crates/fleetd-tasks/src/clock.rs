
use fleetd_infra::time::UtcTimestamp;

pub use fleetd_infra::time::now_epoch as now;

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

pub fn parse_when(text: &str, now: f64) -> Option<f64> {
    match parse_duration(text) {
        Some(rel) => Some(now + rel as f64),
        None => parse_stamp(text),
    }
}

pub fn parse_stamp(text: &str) -> Option<f64> {
    UtcTimestamp::parse_iso_utc(text).map(UtcTimestamp::as_unix_f64)
}

pub fn iso(epoch: f64) -> String {
    if !epoch.is_finite() {
        return String::new();
    }
    UtcTimestamp::from_unix_parts(epoch.floor() as i64, 0)
        .map_or_else(String::new, UtcTimestamp::format_utc_seconds)
}

pub fn ago(seconds: f64) -> String {
    let s = seconds.abs() as u64;
    format!(
        "{}{}",
        span(s),
        if seconds >= 0.0 { " ago" } else { " from now" }
    )
}

pub fn span(seconds: u64) -> String {
    match seconds {
        0..=119 => format!("{seconds}s"),
        120..=7199 => format!("{}m", seconds / 60),
        7200..=172_799 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86_400),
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
