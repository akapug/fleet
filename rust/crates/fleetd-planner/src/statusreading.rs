//! The Claude plan readings the seats' own status lines keep (`fleetc statusline`, go/client/cmd/fleet/statusline.go),
//! beside the pane host's (orcaread.rs). The pane host's decides while it is inside its age limit (orcaread::MAX_AGE_S).
//! Past it, orcaread::account_readings takes that account's freshest status-line reading inside the same limit, unless the
//! host says the sign-in ended.
//!
//! A reading is given to an account by what the PROCESS reports, its weekly reset instant, never by the home's login or
//! the seat's record: a process keeps its login across a switch. A reading whose reset matches no account, or two, is
//! counted and named, never guessed. A reading through a proxy (ANTHROPIC_BASE_URL) is not one of these accounts'.
//! LIMIT: the reset to match is the one in the pane host's last record, so an account with no record stays unknown.

use crate::orcaread::{self, num};
use fleetd_infra::time::age_hm;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// The source a reading taken from a status line carries, down to the account rows.
pub const SOURCE: &str = "agent's status line";

/// What a reader says beside a number taken from a status line.
pub(crate) fn said(age_s: f64) -> String {
    format!("from an agent's status line, {} min old", (age_s.max(0.0) / 60.0) as i64)
}

/// How far apart two weekly reset instants may be and still be one account's meter (orcaread's ONE_METER_S).
const ONE_METER_S: f64 = 300.0;
const WEEK_S: f64 = 7.0 * 86_400.0;

/// Two weekly resets belong to the same weekly meter schedule (exact or same phase modulo one week).
fn same_weekly_meter(a: f64, b: f64) -> bool {
    let apart = (a - b).abs() % WEEK_S;
    apart.min(WEEK_S - apart) <= ONE_METER_S
}

/// A window's percent used in a reading, in 0..=100 while its reset is ahead.
fn used(reading: &Value, window: &str, now: f64) -> Option<f64> {
    let w = &reading[window];
    num(w.get("used_pct"))
        .filter(|u| (0.0..=100.0).contains(u))
        .filter(|_| num(w.get("reset_at")).is_none_or(|reset| reset > now))
}

/// Weekly reset instants the pane host's record holds for an entry (`windows` and any `last_good.windows`).
fn weekly_resets(entry: &Value) -> Vec<f64> {
    let mut out = Vec::new();
    for src in [Some(entry), entry.get("last_good")] {
        if let Some(at) = src
            .and_then(|e| e["windows"].as_array())
            .and_then(|ws| ws.iter().find(|w| w["label"] == "7d"))
            .and_then(|w| num(w.get("reset_at")))
        {
            out.push(at);
        }
    }
    out
}

/// Each Claude account's freshest reading among `lines` no older than `max_age`, and the counts of those given to none.
#[derive(Default)]
pub(crate) struct Placed<'a> {
    pub(crate) best: BTreeMap<&'a str, &'a Value>,
    old: u32,
    proxied: u32,
    silent: u32,
    unmatched: u32,
}

/// `pane` is the pane host's record (carrying `accounts` and `held_out`). Pure.
pub(crate) fn place<'a>(lines: &'a [Value], pane: &'a Value, max_age: f64, now: f64) -> Placed<'a> {
    let accounts: Vec<(&str, Vec<f64>, bool)> = pane["accounts"].as_object().into_iter().flatten()
        .filter(|(name, _)| name.starts_with("claude:"))
        .filter_map(|(name, a)| {
            let resets = weekly_resets(a);
            if resets.is_empty() {
                return None;
            }
            // Explicit null/empty identity_key marks an ambiguous or unproven account: it still collides with other
            // accounts sharing its reset, but can never receive a status line itself.
            let ambiguous = a.get("identity_key").is_some_and(|v| !orcaread::truthy(Some(v)));
            Some((name.as_str(), resets, ambiguous))
        }).collect();
    let held_out_resets: Vec<f64> = pane["held_out"].as_array().into_iter().flatten()
        .filter(|r| r.is_object() && r["provider"] == "claude")
        .flat_map(weekly_resets)
        .collect();
    let mut out = Placed::default();
    for r in lines {
        let Some(at) = num(r.get("at")) else { continue };
        if !(0.0..=max_age).contains(&(now - at)) {
            out.old += 1;
        } else if r["proxied"] == true {
            out.proxied += 1;
        } else if let Some(reset) = num(r["seven_day"].get("reset_at")).filter(|_| used(r, "seven_day", now).is_some()) {
            if held_out_resets.iter().any(|&h| same_weekly_meter(h, reset)) {
                out.unmatched += 1;
                continue;
            }
            let mine: Vec<(&str, &[f64], bool)> = accounts.iter()
                .filter(|(_, resets, _)| resets.iter().any(|&r_at| same_weekly_meter(r_at, reset)))
                .map(|(n, resets, ambig)| (*n, resets.as_slice(), *ambig))
                .collect();
            match mine[..] {
                [(one, resets, false)] if resets.iter().any(|&r_at| (r_at - reset).abs() <= ONE_METER_S) => {
                    if out.best.get(one).is_none_or(|b| num(b.get("at")) < Some(at)) {
                        out.best.insert(one, r);
                    }
                }
                _ => out.unmatched += 1,
            }
        } else {
            out.silent += 1;
        }
    }
    out
}

/// The pane host's entry for an account as a status-line reading says it, or None when the reading has no current week.
/// A window the reading does not carry is left out, never 0.
pub(crate) fn stand_in(line: &Value, host: &Value, now: f64) -> Option<Value> {
    used(line, "seven_day", now)?;
    let windows: Vec<Value> = [("5h", "five_hour", 300.0), ("7d", "seven_day", 10_080.0)].into_iter().filter_map(|(label, key, minutes)| {
        let used = used(line, key, now)?;
        Some(json!({"label": label, "used_pct": used, "window_min": minutes, "reset_at": num(line[key].get("reset_at")), "reset_text": null}))
    }).collect();
    Some(json!({"provider": host["provider"], "status": "ok", "updated_at": line["at"], "windows": windows, "buckets": [],
                "identity_key": host["identity_key"], "expires_at": host["expires_at"], "active": host["active"]}))
}

/// The lines `fleet creds` prints: per account the freshest status-line reading beside the pane host's last one, then
/// what could not be given to an account. Empty when no seat has written one.
pub fn shadow(readings: &[Value], pane: Option<&Value>, now: f64) -> Vec<String> {
    if readings.is_empty() {
        return Vec::new();
    }
    const READING_MAX_AGE_S: f64 = 3600.0;
    const DIFFER_PCT: f64 = 3.0;
    let max_age = READING_MAX_AGE_S;
    let differ = DIFFER_PCT;
    let null = Value::Null;
    let pane = pane.unwrap_or(&null);
    let placed = place(readings, pane, max_age, now);
    let pct = |v: Option<f64>| v.map_or_else(|| "?".to_owned(), |v| format!("{}%", orcaread::pct_g(v)));
    let mut out = vec![format!("claude status line (counts only where the pane host's reading is past {}):", age_hm(orcaread::MAX_AGE_S))];
    for (name, r) in &placed.best {
        let held = &pane["accounts"][*name];
        let of_pane = |label: &str| held["windows"].as_array().into_iter().flatten().find(|w| w["label"] == label).and_then(|w| num(w.get("used_pct")));
        let age = now - num(r.get("at")).unwrap_or(now);
        let pane_age = orcaread::reading_age(Some(held), num(pane.get("at")), now);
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
    out.push(format!("  not placed: {} older than {}, {} through a proxy, {} with no limits, {} whose weekly reset names no one account",
        placed.old, age_hm(max_age), placed.proxied, placed.silent, placed.unmatched));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;
    use serde_json::json;

    fn reading(seat: &str, at: f64, five: f64, week_reset: f64) -> Value {
        json!({"at": at, "seat": seat, "five_hour": {"used_pct": five, "reset_at": 20_000.0},
               "seven_day": {"used_pct": 39.0, "reset_at": week_reset}})
    }

    #[test]
    fn the_freshest_reading_of_an_account_stands_beside_the_pane_hosts() {
        let window = |label: &str, used: f64, reset: f64| json!({"label": label, "used_pct": used, "reset_at": reset});
        let account = |week_reset: f64| json!({"status": "ok", "updated_at": 9_800.0,
            "windows": [window("5h", 30.0, 20_000.0), window("7d", 39.0, week_reset)]});
        let pane = json!({"at": 9_900.0, "accounts": {"claude:a…@x.com": account(500_000.0), "claude:b…@x.com": account(600_000.0)}});
        let mut proxied = reading("qwen", 9_990.0, 80.0, 500_000.0);
        proxied["proxied"] = json!(true);
        let rows = [reading("old", 9_000.0, 31.0, 500_100.0), reading("new", 9_990.0, 34.0, 500_000.0),
            reading("stale", 10.0, 99.0, 600_000.0), reading("stranger", 9_990.0, 50.0, 900_000.0), proxied,
            json!({"at": 9_990.0, "seat": "silent"})];
        let out = shadow(&rows, Some(&pane), 10_000.0).join("\n");
        assert!(out.contains("a…@x.com status line 5h 34% 7d 39% used"), "{out}");
        assert!(out.contains("seat new") && out.contains("pane host 5h 30% 7d 39%") && out.contains("DIFFER by more than 3 points"), "{out}");
        assert!(!out.contains("b…@x.com"), "{out}");
        assert!(out.contains("1 older than 1h00m, 1 through a proxy, 1 with no limits, 1 whose weekly reset"), "{out}");
        assert!(shadow(&[], Some(&pane), 10_000.0).is_empty());
    }
    /// danger: money: a status line taken for the wrong account, or over a fresh reading, shows plan room that is not there.
    #[test]
    fn past_its_limit_an_account_reads_the_status_line_and_no_other_case_does() {
        let s = Settings::from_doc(Default::default());
        let window = |label: &str, used: f64, reset: f64| json!({"label": label, "used_pct": used, "reset_at": reset, "window_min": 10_080.0});
        let account = |age: f64, week_reset: f64| json!({"status": "ok", "updated_at": 10_000.0 - age, "identity_key": "k",
            "windows": [window("5h", 30.0, 20_000.0), window("7d", 39.0, week_reset)]});
        let read = |accounts: Value, lines: &[Value]| {
            orcaread::account_readings(Some(&json!({"at": 10_000.0, "accounts": accounts})), lines, &s, 10_000.0)
        };
        let line = [reading("seat", 9_820.0, 34.0, 500_100.0)];

        // Fresh pane host: it stays, whatever the line says.
        let got = read(json!({"claude:a": account(60.0, 500_000.0)}), &line);
        assert_eq!((got["claude:a"]["used_pct"].as_f64(), got["claude:a"]["source"].as_str()), (Some(39.0), Some(orcaread::SOURCE)), "{got:?}");

        // Past its limit, with a line: the line's numbers, age and name.
        let got = read(json!({"claude:a": account(2400.0, 500_000.0)}), &line);
        let a = &got["claude:a"];
        assert_eq!((a["source"].as_str(), a["age_s"].as_f64(), a["observed_at"].as_f64()), (Some(SOURCE), Some(180.0), Some(9_820.0)), "{a}");
        assert!(a["why"].is_null() && a["identity_key"] == "k", "{a}");
        assert_eq!(a["windows"][0]["used_pct"].as_f64(), Some(34.0), "{a}");
        assert_eq!(a["windows"][1]["used_pct"].as_f64(), Some(39.0), "{a}");

        // Past its limit with no line that counts (none, one through a proxy, one past the limit itself): unknown, never 0.
        let mut proxied = reading("qwen", 9_990.0, 80.0, 500_000.0);
        proxied["proxied"] = json!(true);
        for lines in [vec![], vec![proxied], vec![reading("idle", 8_000.0, 34.0, 500_000.0)]] {
            let got = read(json!({"claude:a": account(2400.0, 500_000.0)}), &lines);
            let a = &got["claude:a"];
            assert!(a["used_pct"].is_null() && a["windows"] == json!([]) && a["source"] == orcaread::SOURCE, "{lines:?} {a}");
            assert!(a["why"].as_str().is_some_and(|w| w.starts_with("pane host reading stale")), "{a}");
        }

        // A line whose weekly reset two accounts share goes to neither.
        let got = read(json!({"claude:a": account(2400.0, 500_000.0), "claude:b": account(2400.0, 500_200.0)}), &line);
        assert!(got.values().all(|r| r["used_pct"].is_null() && r["source"] == orcaread::SOURCE), "{got:?}");

        // A sign-in the host says ended stays ended; with no record of the account there is nothing to match.
        let mut ended = account(2400.0, 500_000.0);
        ended["error"] = json!("Sign in again to use this account.");
        let got = read(json!({"claude:a": ended}), &line);
        assert!(got["claude:a"]["used_pct"].is_null() && got["claude:a"]["source"] == orcaread::SOURCE, "{got:?}");
        assert!(orcaread::account_readings(None, &line, &s, 10_000.0).is_empty());
    }

    #[test]
    fn collision_in_last_good_or_held_out_and_ambiguous_identity_key_never_misattribute() {
        let s = Settings::from_doc(Default::default());
        let window = |label: &str, used: f64, reset: f64| json!({"label": label, "used_pct": used, "reset_at": reset, "window_min": 10_080.0});
        let stale = |id: Value, week_reset: f64| json!({"status": "ok", "updated_at": 7_600.0, "identity_key": id,
            "windows": [window("5h", 30.0, 20_000.0), window("7d", 39.0, week_reset)]});
        let line = [reading("seat", 9_820.0, 34.0, 500_050.0)];

        // 2a: Account B has empty windows (errored) and its weekly reset only in last_good; status line must go to neither.
        let acct_b = json!({"status": "error", "error": "rate limited", "updated_at": 7_600.0, "identity_key": "kb",
            "windows": [], "last_good": {"updated_at": 7_000.0, "windows": [window("7d", 50.0, 500_100.0)]}});
        let rec = json!({"at": 10_000.0, "accounts": {"claude:a": stale(json!("ka"), 500_000.0), "claude:b": acct_b}});
        let got = orcaread::account_readings(Some(&rec), &line, &s, 10_000.0);
        assert!(got["claude:a"]["used_pct"].is_null() && got["claude:a"]["source"] == orcaread::SOURCE, "last_good collision leaked to a: {got:?}");
        assert!(got["claude:b"]["used_pct"].is_null() && got["claude:b"]["source"] == orcaread::SOURCE, "last_good collision leaked to b: {got:?}");

        // 2b: A held_out Claude login shares the weekly reset; status line must not be misattributed to claude:a.
        let rec = json!({"at": 10_000.0, "accounts": {"claude:a": stale(json!("ka"), 500_000.0)},
            "held_out": [{"provider": "claude", "login": "deadbeef", "updated_at": 9_900.0, "windows": [window("7d", 60.0, 500_100.0)]}]});
        let got = orcaread::account_readings(Some(&rec), &line, &s, 10_000.0);
        assert!(got["claude:a"]["used_pct"].is_null() && got["claude:a"]["source"] == orcaread::SOURCE, "held_out collision leaked to a: {got:?}");

        // 2c: An ambiguous identity_key: null entry (as orcaread::parse emits) must never be overwritten to why: null.
        let mut ambig = stale(Value::Null, 500_000.0);
        ambig["error"] = json!(format!("masked account identity ambiguous; {}", orcaread::REFRESH));
        let rec = json!({"at": 10_000.0, "accounts": {"claude:a": ambig.clone()}});
        let got = orcaread::account_readings(Some(&rec), &line, &s, 10_000.0);
        assert!(got["claude:a"]["used_pct"].is_null() && got["claude:a"]["source"] == orcaread::SOURCE, "ambiguous entry took status line: {got:?}");
        assert!(got["claude:a"]["why"].as_str().is_some_and(|w| w.contains("masked account identity ambiguous")), "ambiguous why lost: {got:?}");

        // 2d: An ambiguous identity_key: null entry still blocks collision against another account sharing its reset.
        let rec = json!({"at": 10_000.0, "accounts": {"claude:a": ambig, "claude:b": stale(json!("kb"), 500_100.0)}});
        let got = orcaread::account_readings(Some(&rec), &line, &s, 10_000.0);
        assert!(got["claude:a"]["used_pct"].is_null() && got["claude:b"]["used_pct"].is_null(), "ambiguous entry failed to block collision: {got:?}");
    }

    #[test]
    fn future_clock_skew_or_missing_updated_at_never_clobbers_fresh_wall_or_error() {
        let s = Settings::from_doc(Default::default());
        let window = |label: &str, used: f64, reset: f64| json!({"label": label, "used_pct": used, "reset_at": reset, "window_min": 10_080.0});
        // 19m-old status line showing room (39% used)
        let line = [reading("seat", 10_000.0 - 1140.0, 34.0, 500_000.0)];

        // 3a: 1ms future clock skew on updated_at on a fresh 100% wall.
        let skewed_wall = json!({"status": "ok", "updated_at": 10_000.001, "identity_key": "k",
            "windows": [window("7d", 100.0, 500_000.0)]});
        let got = orcaread::account_readings(Some(&json!({"at": 10_000.0, "accounts": {"claude:a": skewed_wall}})), &line, &s, 10_000.0);
        assert!(got["claude:a"]["used_pct"].is_null() && got["claude:a"]["source"] == orcaread::SOURCE && !got["claude:a"]["why"].is_null(),
            "future updated_at skew let 19m status line overwrite fresh wall: {got:?}");

        // 3b: 1ms future clock skew on rec["at"] on a fresh 100% wall.
        let fresh_wall = json!({"status": "ok", "updated_at": 9_990.0, "identity_key": "k",
            "windows": [window("7d", 100.0, 500_000.0)]});
        let got = orcaread::account_readings(Some(&json!({"at": 10_000.001, "accounts": {"claude:a": fresh_wall}})), &line, &s, 10_000.0);
        assert!(got["claude:a"]["used_pct"].is_null() && got["claude:a"]["source"] == orcaread::SOURCE && !got["claude:a"]["why"].is_null(),
            "future collected skew let 19m status line overwrite fresh wall: {got:?}");

        // 3c: Live error reading with updated_at: null must keep its error, never be replaced by a 19m status line.
        let err_null_at = json!({"status": "error", "error": "rate limited (http_429)", "updated_at": null, "identity_key": "k",
            "windows": [window("7d", 100.0, 500_000.0)]});
        let got = orcaread::account_readings(Some(&json!({"at": 10_000.0, "accounts": {"claude:a": err_null_at}})), &line, &s, 10_000.0);
        assert!(got["claude:a"]["used_pct"].is_null() && got["claude:a"]["source"] == orcaread::SOURCE,
            "updated_at: null error was overwritten by status line: {got:?}");
        assert!(got["claude:a"]["why"].as_str().is_some_and(|w| w.contains("rate limited")), "error why lost: {got:?}");
    }

    #[test]
    fn out_of_range_used_pct_is_rejected_never_phantom_room() {
        let s = Settings::from_doc(Default::default());
        let window = |label: &str, used: f64, reset: f64| json!({"label": label, "used_pct": used, "reset_at": reset, "window_min": 10_080.0});
        let stale = json!({"status": "ok", "updated_at": 7_600.0, "identity_key": "k",
            "windows": [window("7d", 39.0, 500_000.0)]});
        let rec = json!({"at": 10_000.0, "accounts": {"claude:a": stale}});

        for bad in [-50.0, -0.1, 100.1, 150.0] {
            let line = [json!({"at": 9_900.0, "seat": "s", "five_hour": {"used_pct": 10.0, "reset_at": 20_000.0},
                "seven_day": {"used_pct": bad, "reset_at": 500_000.0}})];
            let got = orcaread::account_readings(Some(&rec), &line, &s, 10_000.0);
            assert!(got["claude:a"]["used_pct"].is_null() && got["claude:a"]["left_pct"].is_null() && got["claude:a"]["source"] == orcaread::SOURCE,
                "out-of-range 7d used_pct={bad} must be rejected: {got:?}");
        }

        // Out-of-range 5h window is dropped while valid 7d remains.
        let bad_5h = [json!({"at": 9_900.0, "seat": "s", "five_hour": {"used_pct": -20.0, "reset_at": 20_000.0},
            "seven_day": {"used_pct": 40.0, "reset_at": 500_000.0}})];
        let got = orcaread::account_readings(Some(&rec), &bad_5h, &s, 10_000.0);
        assert_eq!(got["claude:a"]["source"], SOURCE, "{got:?}");
        assert_eq!(got["claude:a"]["windows"].as_array().unwrap().len(), 1, "bad 5h must be omitted: {got:?}");
        assert_eq!(got["claude:a"]["windows"][0]["label"], "7d", "{got:?}");
    }

    #[test]
    fn newer_unusable_statusline_does_not_shadow_older_valid_one() {
        let s = Settings::from_doc(Default::default());
        let window = |label: &str, used: f64, reset: f64| json!({"label": label, "used_pct": used, "reset_at": reset, "window_min": 10_080.0});
        let stale = |week_reset: f64| json!({"status": "ok", "updated_at": 7_600.0, "identity_key": "k",
            "windows": [window("7d", 39.0, week_reset)]});

        // 5a: newer line has used_pct: null -> older valid line wins.
        let older = json!({"at": 9_700.0, "seat": "s1", "seven_day": {"used_pct": 42.0, "reset_at": 500_000.0}});
        let newer_null = json!({"at": 9_950.0, "seat": "s2", "seven_day": {"used_pct": null, "reset_at": 500_000.0}});
        let got = orcaread::account_readings(Some(&json!({"at": 10_000.0, "accounts": {"claude:a": stale(500_000.0)}})), &[older.clone(), newer_null], &s, 10_000.0);
        assert_eq!((got["claude:a"]["source"].as_str(), got["claude:a"]["used_pct"].as_f64(), got["claude:a"]["observed_at"].as_f64()),
            (Some(SOURCE), Some(42.0), Some(9_700.0)), "newer null used_pct shadowed valid older line: {got:?}");

        // 5b: newer line has reset_at in the past -> older valid line with future reset_at wins.
        let older_future = json!({"at": 9_700.0, "seat": "s1", "seven_day": {"used_pct": 42.0, "reset_at": 10_100.0}});
        let newer_past = json!({"at": 9_950.0, "seat": "s2", "seven_day": {"used_pct": 80.0, "reset_at": 9_990.0}});
        let got = orcaread::account_readings(Some(&json!({"at": 10_000.0, "accounts": {"claude:a": stale(10_050.0)}})), &[older_future, newer_past], &s, 10_000.0);
        assert_eq!((got["claude:a"]["source"].as_str(), got["claude:a"]["used_pct"].as_f64(), got["claude:a"]["observed_at"].as_f64()),
            (Some(SOURCE), Some(42.0), Some(9_700.0)), "newer past reset_at shadowed valid older line: {got:?}");

        // 5c: newer line has out-of-range used_pct -> older valid line wins.
        let newer_oob = json!({"at": 9_950.0, "seat": "s2", "seven_day": {"used_pct": -10.0, "reset_at": 500_000.0}});
        let got = orcaread::account_readings(Some(&json!({"at": 10_000.0, "accounts": {"claude:a": stale(500_000.0)}})), &[older, newer_oob], &s, 10_000.0);
        assert_eq!((got["claude:a"]["source"].as_str(), got["claude:a"]["used_pct"].as_f64(), got["claude:a"]["observed_at"].as_f64()),
            (Some(SOURCE), Some(42.0), Some(9_700.0)), "newer out-of-range used_pct shadowed valid older line: {got:?}");
    }
}
