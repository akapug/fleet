//! The Claude plan readings the seats' own status lines keep (`fleetc statusline`, go/client/cmd/fleet/statusline.go),
//! beside the pane host's (orcaread.rs). IN SHADOW: both numbers are shown and the pane host's still decides.
//!
//! A reading is given to an account by what the PROCESS reports, its weekly reset instant, never by the home's login or
//! the seat's record: a process keeps its login across a switch. A reading whose reset matches no account, or two, is
//! counted and named, never guessed. A reading through a proxy (ANTHROPIC_BASE_URL) is not one of these accounts'.

use crate::orcaread::{self, num};
use crate::settings::Settings;
use fleetd_infra::time::age_hm;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// How far apart two weekly reset instants may be and still be one account's meter (orcaread's ONE_METER_S).
const ONE_METER_S: f64 = 300.0;
/// The most one seat's newest reading may weigh, and the most seats read.
const MAX_BYTES: u64 = 16 << 10;
const MAX_FILES: usize = 512;

pub fn dir(root: &Path, s: &Settings) -> PathBuf {
    PathBuf::from(s.text("statusline.dir").replace("{global}", &root.to_string_lossy()))
}

/// Each seat's newest reading. A folder or file that does not read gives none.
pub fn load(dir: &Path) -> Vec<Value> {
    // A folder no seat has written yet holds no reading; the lines are shown only, nothing decides on them.
    let mut paths = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) { // fail-open-allow: no folder, no reading
        paths.extend(entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")));
    }
    paths.sort();
    paths.iter().take(MAX_FILES)
        .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.len() <= MAX_BYTES)) // fail-open-allow: gone since the listing
        .filter_map(|p| fleetd_infra::json::decode::<Value>(&std::fs::read(p).ok()?).ok()) // fail-open-allow: one seat's file, shown only
        .collect()
}

/// A window's percent used in a reading, while its reset is ahead.
fn used(reading: &Value, window: &str, now: f64) -> Option<f64> {
    let w = &reading[window];
    num(w.get("used_pct")).filter(|_| num(w.get("reset_at")).is_none_or(|reset| reset > now))
}

/// The weekly reset the pane host's record holds for an account, however old its reading: it names the meter.
fn weekly_reset(account: &Value) -> Option<f64> {
    account["windows"].as_array()?.iter().find(|w| w["label"] == "7d").and_then(|w| num(w.get("reset_at")))
}

/// The lines `fleet creds` prints: per account the freshest status-line reading beside the pane host's, then what could
/// not be given to an account. Empty when no seat has written one.
pub fn shadow(readings: &[Value], pane: Option<&Value>, s: &Settings, now: f64) -> Vec<String> {
    if readings.is_empty() {
        return Vec::new();
    }
    let max_age = s.number("statusline.reading_max_age_s").unwrap_or(3600.0);
    let differ = s.number("statusline.differ_pct").unwrap_or(3.0);
    let accounts: Vec<(&String, f64)> = pane.and_then(|p| p["accounts"].as_object()).into_iter().flatten()
        .filter(|(name, _)| name.starts_with("claude:"))
        .filter_map(|(name, a)| Some((name, weekly_reset(a)?))).collect();
    let pane_read = orcaread::account_readings(pane, s, now);
    let mut best: std::collections::BTreeMap<&str, &Value> = Default::default();
    let (mut proxied, mut silent, mut old, mut unmatched) = (0, 0, 0, 0);
    for r in readings {
        let Some(at) = num(r.get("at")) else { continue };
        if now - at > max_age {
            old += 1;
        } else if r["proxied"] == true {
            proxied += 1;
        } else if let Some(reset) = num(r["seven_day"].get("reset_at")) {
            let mine: Vec<&str> = accounts.iter().filter(|(_, at)| (at - reset).abs() <= ONE_METER_S).map(|(n, _)| n.as_str()).collect();
            match mine[..] {
                [one] if best.get(one).is_none_or(|b| num(b.get("at")) < Some(at)) => { best.insert(one, r); }
                [_] => {}
                _ => unmatched += 1,
            }
        } else {
            silent += 1;
        }
    }
    let pct = |v: Option<f64>| v.map_or_else(|| "?".to_owned(), |v| format!("{}%", orcaread::pct_g(v)));
    let mut out = vec!["claude status line (shadow: the pane host's reading still decides):".to_owned()];
    for (name, r) in &best {
        let held = &pane_read.get(*name).cloned().unwrap_or(Value::Null);
        let of_pane = |label: &str| held["windows"].as_array().into_iter().flatten().find(|w| w["label"] == label).and_then(|w| num(w.get("used_pct")));
        let age = now - num(r.get("at")).unwrap_or(now);
        let pane_age = num(held.get("age_s"));
        let mut line = format!("  {} status line 5h {} 7d {} used ({} old, seat {})", name.trim_start_matches("claude:"),
            pct(used(r, "five_hour", now)), pct(used(r, "seven_day", now)), age_hm(age),
            r["seat"].as_str().filter(|x| !x.is_empty()).unwrap_or("?"));
        line += &format!(" | pane host 5h {} 7d {} ({})", pct(of_pane("5h")), pct(of_pane("7d")),
            pane_age.map_or_else(|| "no reading".to_owned(), |a| format!("{} old", age_hm(a))));
        let apart = [("5h", "five_hour"), ("7d", "seven_day")].iter()
            .any(|(label, window)| of_pane(label).zip(used(r, window, now)).is_some_and(|(a, b)| (a - b).abs() > differ));
        if apart {
            line += &format!("; DIFFER by more than {} points", orcaread::pct_g(differ));
        }
        out.push(line);
    }
    out.push(format!("  not placed: {old} older than {}, {proxied} through a proxy, {silent} with no limits, {unmatched} whose weekly reset names no one account",
        age_hm(max_age)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reading(seat: &str, at: f64, five: f64, week_reset: f64) -> Value {
        json!({"at": at, "seat": seat, "five_hour": {"used_pct": five, "reset_at": 20_000.0},
               "seven_day": {"used_pct": 39.0, "reset_at": week_reset}})
    }

    #[test]
    fn the_freshest_reading_of_an_account_stands_beside_the_pane_hosts() {
        let s = Settings::from_doc(Default::default());
        let window = |label: &str, used: f64, reset: f64| json!({"label": label, "used_pct": used, "reset_at": reset});
        let account = |week_reset: f64| json!({"status": "ok", "updated_at": 9_800.0,
            "windows": [window("5h", 30.0, 20_000.0), window("7d", 39.0, week_reset)]});
        let pane = json!({"at": 9_900.0, "accounts": {"claude:a…@x.com": account(500_000.0), "claude:b…@x.com": account(600_000.0)}});
        let mut proxied = reading("qwen", 9_990.0, 80.0, 500_000.0);
        proxied["proxied"] = json!(true);
        let rows = [reading("old", 9_000.0, 31.0, 500_100.0), reading("new", 9_990.0, 34.0, 500_000.0),
            reading("stale", 10.0, 99.0, 600_000.0), reading("stranger", 9_990.0, 50.0, 900_000.0), proxied,
            json!({"at": 9_990.0, "seat": "silent"})];
        let out = shadow(&rows, Some(&pane), &s, 10_000.0).join("\n");
        assert!(out.contains("a…@x.com status line 5h 34% 7d 39% used"), "{out}");
        assert!(out.contains("seat new") && out.contains("pane host 5h 30% 7d 39%") && out.contains("DIFFER by more than 3 points"), "{out}");
        assert!(!out.contains("b…@x.com"), "{out}");
        assert!(out.contains("1 older than 1h00m, 1 through a proxy, 1 with no limits, 1 whose weekly reset"), "{out}");
        assert!(shadow(&[], Some(&pane), &s, 10_000.0).is_empty());
    }
}
