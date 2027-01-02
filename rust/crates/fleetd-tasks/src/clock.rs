
use fleetd_infra::time::{civil_from_days, days_from_civil, parse_date, Zone, UtcTimestamp};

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

pub fn parse_when_zone(text: &str, now: f64, zone: &Zone) -> Option<f64> {
    if let Some(rel) = parse_duration(text) {
        return Some(now + rel as f64);
    }
    if let Some((y, m, d)) = parse_date(text.trim()) {
        return zone.day_end(y, m, d).map(|t| t as f64);
    }
    parse_stamp(text)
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

pub fn year_ahead(epoch: f64) -> f64 {
    let seconds = epoch.floor() as i64;
    let (y, m, d) = civil_from_days(seconds.div_euclid(86_400));
    let d = if (m, d) == (2, 29) { 28 } else { d };
    (days_from_civil(y + 1, m, d) * 86_400 + seconds.rem_euclid(86_400)) as f64
}

pub fn named_in_zone(epoch: f64, zone: &Zone) -> String {
    let Some(seconds) = (epoch.is_finite() && epoch.floor().is_finite()).then(|| epoch.floor() as i64) else {
        return iso(epoch);
    };
    let today = zone.date_at(now().floor() as i64);
    let abbr = zone.abbr_at(seconds);
    let clock = zone.day_clock(seconds, today);
    let utc = iso(epoch);
    if abbr.is_empty() {
        format!("{clock} / {utc}")
    } else {
        format!("{clock} {abbr} / {utc}")
    }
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

    #[test]
    fn a_date_alone_reads_as_the_end_of_that_day_in_the_owners_zone() {
        let zone = Zone::load(std::path::Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").expect("zoneinfo");
        let now = fleetd_infra::time::parse_ts_epoch("2026-12-29T06:26:00Z").expect("stamp");
        let got = parse_when_zone("2026-12-28", now, &zone).expect("a date alone reads");
        let want = fleetd_infra::time::parse_ts_epoch("2026-12-29T08:00:00Z").expect("stamp");
        assert_eq!(got, want, "2026-12-28 read as {} , want 2026-12-29T08:00:00Z", iso(got));
        // The cure: the old reading is past (refused), the new one is not.
        let old = parse_when("2026-12-28", now).expect("old reader reads a date alone");
        assert!(old <= now, "the old reader would NOT have refused the bare date: {old} <= {now}? no");
        assert!(got > now, "the cured reading is still past: {got} <= {now}");
        // A stamp with a time, a duration and a trailing-Z date keep the reading parse_stamp gives them.
        assert_eq!(parse_when_zone("2026-12-29T06:30:00Z", now, &zone), Some(fleetd_infra::time::parse_ts_epoch("2026-12-29T06:30:00Z").expect("stamp")));
        assert_eq!(parse_when_zone("2h", now, &zone), Some(now + 2.0 * 3600.0));
        assert_eq!(parse_when_zone("2026-12-30", now, &zone).expect("the next day"), want + 172_800.0);
    }
}
