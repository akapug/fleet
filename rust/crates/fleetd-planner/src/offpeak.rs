//! `fleetd tick offpeak` (gen3 fleetd/offpeakverb.py). A paid provider spends only outside its vendor's peak.
//!
//! `--apply` writes `disabled: true  # fleet offpeak gate` into each gated provider block while the window is closed
//! and removes only that line when it opens. A block already right is not rewritten. An operator's own unmarked
//! `disabled:` line is never removed or doubled. A close needs no clock proof. An open does: a vendor clock that
//! cannot be proved leaves the block CLOSED and the pass exits 2.
//!
//! The vendor's HTTPS Date read (gen3 `_vendor_date`: one bounded HEAD of the vendor's clock URL, its `Date` header
//! read as an RFC 2822 instant) is here: `curl -q` under the bound `offpeak.clock_timeout_s`, the vendor→URL map from
//! `offpeak.clock_urls`. An open with no proved clock — unreachable, an error status with no `Date`, or a `Date` that
//! does not parse — takes gen3's own answer and stays closed, exit 2. A test can also pass the vendor's epoch.

use fleetd_infra::fs::{read_no_follow, replace_atomic, ReplaceOptions};
use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const MARK: &str = "# fleet offpeak gate";
const PRESERVED: &str = "    # fleet offpeak preserved: ";
const USAGE: &str = "\
usage: fleet offpeak [--json] | --apply [--json] | --install-timer
  Each gated seat provider's OPEN or CLOSED state now, the next change in UTC, and whether its proxy config agrees.
  --apply writes or removes the marked `disabled:` line in each seat proxy's config.yaml (a close needs no clock
  proof; an open does). The vendor windows live in offpeak.vendors and the gated block names in offpeak.providers.";
const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
/// CPython `email._parseaddr._monthnames`: the abbreviations, then the full names.
const MONTHS: [&str; 24] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    "january", "february", "march", "april", "may", "june", "july", "august", "september",
    "october", "november", "december",
];
/// A vendor clock's headers are a few hundred bytes; past this the reply is not a HEAD's headers and is refused.
const CLOCK_MAX_BYTES: usize = 64 << 10;
const REQUIRED: [&str; 6] = [
    "vendor",
    "peak_days",
    "peak",
    "guard_lead_s",
    "guard_lag_s",
    "clock_max_skew_s",
];
const CATALOG: &str = include_str!("../../fleetd-housekeeping/src/settings/proxy-address.json");

/// `fleet offpeak ...` on `cli.run` (gen3 fleetd/seats/ops.py:1158-1164, `offpeakverb.serve(home, args)` over this
/// duty's estate), under cli.run's `as_help` (ops.py:1242, verbs.py:110-122): a help word turns the refusal it earns into
/// its lines on stdout, exit 0, each cut to its `usage:` where it carries one. The timer's pass is the same body.
pub fn verb(root: &Path, words: &[String]) -> fleetd_infra::duty::CliAnswer {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as f64)
        .unwrap_or(0.0);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let rc = serve(root, words, now, None, &mut out, &mut err);
    let split = |b: &[u8]| -> Vec<String> { String::from_utf8_lossy(b).lines().map(str::to_owned).collect() };
    fleetd_infra::duty::CliAnswer { lines: split(&out), notes: split(&err), rc }.as_help(words)
}

/// The timer's pass. `args` are the words after `tick offpeak`, the shipped argv's own tail.
pub fn tick(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut state_root: Option<PathBuf> = None;
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(word) = it.next() {
        if word == "--state-root" {
            match it.next() {
                Some(v) if !v.starts_with('-') => state_root = Some(PathBuf::from(v)),
                _ => {
                    let _ = writeln!(
                        err,
                        "{USAGE}\nfleet offpeak: --state-root wants a directory"
                    );
                    return 2;
                }
            }
        } else if word == "-h" || word == "--help" {
            let _ = writeln!(out, "{USAGE}");
            return 0;
        } else {
            rest.push(word.clone());
        }
    }
    let Some(root) = state_root else {
        let _ = writeln!(
            err,
            "{USAGE}\nfleet offpeak: --state-root <fleet home>/_global is required outside fleetd"
        );
        return 2;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as f64)
        .unwrap_or(0.0);
    serve(&root, &rest, now, None, out, err)
}

fn serve(
    root: &Path,
    words: &[String],
    now: f64,
    prove: Option<&std::collections::BTreeMap<String, f64>>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let flags = ["--json", "--apply", "--install-timer"];
    if let Some(bad) = words.iter().find(|w| !flags.contains(&w.as_str())) {
        let _ = writeln!(
            err,
            "fleet offpeak: {} is not a word it takes\n{USAGE}",
            fleetd_infra::text::repr(bad)
        );
        return 2;
    }
    if words
        .first()
        .is_some_and(|w| w == "-h" || w == "--help" || w == "help")
    {
        let _ = writeln!(out, "{USAGE}");
        return 0;
    }
    let as_json = words.iter().any(|w| w == "--json");
    if words.iter().any(|w| w == "--install-timer") {
        let _ = writeln!(out, "fleet offpeak --install-timer: the release door renders fleet-offpeak-gate.timer from routes.json's timers.offpeak row (offpeak.argv, offpeak.every); there is no timer to install here");
        return 0;
    }
    let settings = match crate::settings::Settings::load(root) {
        Ok(s) => s,
        Err(why) => {
            let _ = writeln!(err, "fleet offpeak: settings unread ({why})");
            return 1;
        }
    };
    let seats = root.join("seats");
    if words.iter().any(|w| w == "--apply") {
        let result = apply_pass(&settings, &seats, now, prove);
        return emit(&result, now, as_json, true, out);
    }
    let table = rows(&settings, &seats, now, prove, &Clock::from_settings(&settings));
    emit(&table, now, as_json, false, out)
}

fn emit(rows: &[Value], now: f64, as_json: bool, applied: bool, out: &mut dyn Write) -> i32 {
    let unknown = rows
        .iter()
        .flat_map(|r| r["gates"].as_array().into_iter().flatten())
        .filter(|g| g["unknown"] == true)
        .count();
    if as_json {
        let doc = json!({"now": iso(now), "rows": rows, "unknown": unknown});
        let _ = writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&doc).unwrap_or_default()
        );
        return if unknown > 0 { 2 } else { 0 };
    }
    if rows.is_empty() {
        let _ = writeln!(
            out,
            "fleet offpeak: no seat config carries a gated provider"
        );
        return 0;
    }
    for row in rows {
        let seat = row["seat"].as_str().unwrap_or("");
        for gate in row["gates"].as_array().into_iter().flatten() {
            let provider = gate["provider"].as_str().unwrap_or("");
            let state = if gate["closed"] == true {
                "CLOSED"
            } else {
                "OPEN"
            };
            let until = gate["until"].as_str().unwrap_or("UNKNOWN");
            if applied {
                let _ = writeln!(out, "{seat:<24} {provider:<9} {state:<9} {until}");
            } else {
                let reason = gate["clock_error"]
                    .as_str()
                    .map(|e| format!("  clock {e}"))
                    .unwrap_or_default();
                let config = row["config_state"]
                    .as_str()
                    .or_else(|| row["error"].as_str())
                    .unwrap_or("");
                let window = gate["window"].as_str().unwrap_or("");
                let _ = writeln!(out, "{seat:<24} {provider:<16} {state:<6} until {until}  config {config}{reason}\n           {window}");
            }
        }
    }
    if applied {
        for row in rows {
            let state = row["state"].as_str().unwrap_or("");
            if state != "unchanged" && state != "applied" {
                if let Some(detail) = row["detail"].as_str() {
                    let _ = writeln!(out, "fleet offpeak: {detail}");
                }
            }
        }
    }
    if unknown > 0 {
        2
    } else {
        0
    }
}

fn apply_pass(
    settings: &crate::settings::Settings,
    seats: &Path,
    now: f64,
    prove: Option<&std::collections::BTreeMap<String, f64>>,
) -> Vec<Value> {
    let clock = Clock::from_settings(settings);
    let mut out = Vec::new();
    for row in rows(settings, seats, now, prove, &clock) {
        let state = row.get("config_state").and_then(Value::as_str);
        let Some(state) = state else {
            let mut skipped = row;
            skipped["state"] = json!("SKIPPED");
            skipped["detail"] = skipped.get("error").cloned().unwrap_or(Value::Null);
            out.push(skipped);
            continue;
        };
        if state == "agrees" {
            let mut same = row;
            let detail = state_text(&same);
            same["state"] = json!("unchanged");
            same["detail"] = json!(format!("already {detail}"));
            out.push(same);
            continue;
        }
        let path = PathBuf::from(row["config"].as_str().unwrap_or(""));
        let text = match read_no_follow(&path, 1 << 20, false) {
            Ok((bytes, _)) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) => {
                let mut failed = row;
                failed["state"] = json!("FAILED");
                failed["detail"] = json!(e.kind().to_string());
                out.push(failed);
                continue;
            }
        };
        let names: std::collections::BTreeSet<String> = row["gates"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|g| g["provider"].as_str().map(str::to_owned))
            .collect();
        let closed: std::collections::BTreeSet<String> = row["gates"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|g| g["closed"] == true)
            .filter_map(|g| g["provider"].as_str().map(str::to_owned))
            .collect();
        let desired = match gated_text(&text, &names, &closed) {
            Ok(t) => t,
            Err(why) => {
                let mut failed = row;
                failed["state"] = json!("FAILED");
                failed["detail"] = json!(why);
                out.push(failed);
                continue;
            }
        };
        if let Err(e) = replace_atomic(&path, desired.as_bytes(), ReplaceOptions { mode: 0o644 }) {
            let mut failed = row;
            failed["state"] = json!("FAILED");
            failed["detail"] = json!(e.to_string());
            out.push(failed);
            continue;
        }
        let mut done = row;
        let detail = state_text(&done);
        done["state"] = json!("applied");
        done["detail"] = json!(detail);
        out.push(done);
    }
    out
}

fn state_text(row: &Value) -> String {
    row["gates"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|g| {
            let provider = g["provider"].as_str().unwrap_or("");
            let state = if g["closed"] == true {
                "CLOSED"
            } else {
                "OPEN"
            };
            format!("{provider} {state}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn rows(
    settings: &crate::settings::Settings,
    seats: &Path,
    now: f64,
    prove: Option<&std::collections::BTreeMap<String, f64>>,
    clock: &Clock,
) -> Vec<Value> {
    let table = object_setting(settings, "offpeak.vendors");
    let pairs = providers(settings);
    let mut out = Vec::new();
    for path in seat_configs(seats) {
        let text = match read_no_follow(&path, 1 << 20, false) {
            Ok((bytes, _)) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => {
                out.push(json!({"seat": seat_of(&path), "config": path.display().to_string(), "error": "read", "gates": []}));
                continue;
            }
        };
        let blocks = match blocks_of(&text) {
            Ok((_, b)) => b,
            Err(_) => {
                out.push(json!({"seat": seat_of(&path), "config": path.display().to_string(), "error": "yaml", "gates": []}));
                continue;
            }
        };
        let body = blocks
            .iter()
            .find(|(k, _)| k == "openai-compatibility")
            .map(|(_, b)| b.as_str())
            .unwrap_or("");
        let names: Vec<String> = items_of(body)
            .1
            .into_iter()
            .filter_map(|(n, _)| n)
            .filter(|n| pairs.contains_key(n))
            .collect();
        if names.is_empty() {
            continue;
        }
        let mut gates = Vec::new();
        for name in &names {
            let vendor = pairs[name].as_str();
            let window = table.get(vendor);
            if let Some(err) = window_error(window) {
                gates.push(json!({"provider": name, "vendor": vendor, "closed": true, "unknown": true,
                    "clock_error": format!("offpeak.vendors {vendor}: {err}"), "until": Value::Null, "window": Value::Null}));
                continue;
            }
            let window = window.unwrap();
            let closed = guarded(window, now);
            let clock = if closed {
                None
            } else {
                clock_error(window, now, prove.and_then(|p| p.get(vendor).copied()), clock)
            };
            let until = next_change(window, now).map(|e| iso(e).unwrap_or_default());
            gates.push(json!({"provider": name, "vendor": vendor, "closed": closed || clock.is_some(),
                "unknown": clock.is_some(), "clock_error": clock, "until": until, "window": describe(window)}));
        }
        let wanted: std::collections::BTreeSet<String> = gates
            .iter()
            .filter(|g| g["closed"] == true)
            .filter_map(|g| g["provider"].as_str().map(str::to_owned))
            .collect();
        let name_set: std::collections::BTreeSet<String> = names.iter().cloned().collect();
        match gated_text(&text, &name_set, &wanted) {
            Ok(desired) => {
                let agrees = desired == text;
                out.push(json!({"seat": seat_of(&path), "config": path.display().to_string(), "gates": gates,
                    "config_state": if agrees { "agrees" } else { "DRIFTED" }}));
            }
            Err(_) => {
                out.push(json!({"seat": seat_of(&path), "config": path.display().to_string(), "error": "yaml", "gates": gates}));
            }
        }
    }
    out
}

fn seat_of(path: &Path) -> String {
    let dir = path.parent().unwrap_or(path);
    if dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        == Some("instances")
    {
        return dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_owned();
    }
    dir.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_owned()
}

fn seat_configs(seats: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(names) = std::fs::read_dir(seats) else {
        return out;
    };
    let mut seats: Vec<PathBuf> = names
        .filter_map(|e| {
            let e = e.ok()?;
            e.file_type().ok()?.is_dir().then(|| e.path())
        })
        .collect();
    seats.sort();
    for seat in seats {
        let config = seat.join("config.yaml");
        if std::fs::symlink_metadata(&config).is_ok_and(|m| m.file_type().is_file()) {
            out.push(config);
        }
        let instances = seat.join("instances");
        if !std::fs::symlink_metadata(&instances).is_ok_and(|m| m.file_type().is_dir()) {
            continue;
        }
        let Ok(numbered) = std::fs::read_dir(&instances) else {
            continue;
        };
        let mut kids: Vec<PathBuf> = numbered
            .filter_map(|e| {
                let e = e.ok()?;
                e.file_type().ok()?.is_dir().then(|| e.path())
            })
            .collect();
        kids.sort();
        for kid in kids {
            let config = kid.join("config.yaml");
            if std::fs::symlink_metadata(&config).is_ok_and(|m| m.file_type().is_file()) {
                out.push(config);
            }
        }
    }
    out
}

fn object_setting(settings: &crate::settings::Settings, key: &str) -> Map<String, Value> {
    match settings.get(key) {
        Value::Object(m) => m,
        Value::String(s) if !s.is_empty() => serde_json::from_str(&s).unwrap_or_default(),
        _ => catalog_object(key),
    }
}

fn providers(settings: &crate::settings::Settings) -> std::collections::BTreeMap<String, String> {
    object_setting(settings, "offpeak.providers")
        .into_iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_owned())))
        .collect()
}

fn catalog_object(key: &str) -> Map<String, Value> {
    let doc: Value = serde_json::from_str(CATALOG).unwrap_or(Value::Null);
    let raw = doc["keys"][key]["default"].as_str().unwrap_or("{}");
    serde_json::from_str(raw).unwrap_or_default()
}

/// A scalar key's shipped catalog default, for a reader that holds no `Settings` of its own. The object siblings reach
/// the catalog through `catalog_object`; this is its int twin, so an int setting declared in `proxy-address.json` is
/// load-bearing (a change to its default moves the reader) rather than a compiled literal the catalog can never reach.
fn catalog_int(key: &str) -> Option<i64> {
    let doc: Value = serde_json::from_str(CATALOG).unwrap_or(Value::Null);
    doc["keys"][key]["default"].as_i64()
}

fn window_error(window: Option<&Value>) -> Option<String> {
    let Some(window) = window else {
        return Some("not an object".into());
    };
    let Some(obj) = window.as_object() else {
        return Some("not an object".into());
    };
    let missing: Vec<&str> = REQUIRED
        .iter()
        .copied()
        .filter(|k| !obj.contains_key(*k))
        .collect();
    if !missing.is_empty() {
        return Some(format!("missing {}", missing.join(", ")));
    }
    let days = obj["peak_days"].as_array();
    if days.is_none_or(|d| {
        d.iter()
            .any(|n| n.as_i64().is_none_or(|n| !(0..=6).contains(&n)))
    }) {
        return Some("peak_days must be weekday indexes 0-6".into());
    }
    let spans = obj["peak"].as_array();
    let spans_ok = spans.is_some_and(|spans| {
        spans.iter().all(|s| {
            let pair = s.as_array();
            pair.is_some_and(|p| {
                p.len() == 2
                    && p.iter().all(|w| w.as_str().is_some_and(hhmm))
                    && minutes(p[0].as_str().unwrap_or("")) < minutes(p[1].as_str().unwrap_or(""))
            })
        })
    });
    if !spans_ok {
        return Some("peak must be [[start, end], ...] as HH:MM with start < end".into());
    }
    for key in ["guard_lead_s", "guard_lag_s", "clock_max_skew_s"] {
        if obj[key].as_i64().is_none_or(|n| n < 0) {
            return Some(format!(
                "{key} must be a nonnegative whole number of seconds"
            ));
        }
    }
    for key in ["offpeak_dates", "peak_dates"] {
        let dates = obj.get(key).cloned().unwrap_or_else(|| json!([]));
        let ok = dates
            .as_array()
            .is_some_and(|d| d.iter().all(|x| x.as_str().is_some_and(is_date)));
        if !ok {
            return Some(format!("{key} must be a list of YYYY-MM-DD UTC dates"));
        }
    }
    None
}

fn hhmm(text: &str) -> bool {
    let b = text.as_bytes();
    if b.len() != 5
        || b[2] != b':'
        || !b
            .iter()
            .enumerate()
            .all(|(i, c)| i == 2 || c.is_ascii_digit())
    {
        return false;
    }
    let (h, m) = (
        text[..2].parse::<u32>().unwrap_or(99),
        text[3..].parse::<u32>().unwrap_or(99),
    );
    h <= 23 && m <= 59
}

fn is_date(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    if parts.len() != 3 {
        return false;
    }
    let (Ok(y), Ok(m), Ok(d)) = (
        parts[0].parse::<i32>(),
        parts[1].parse::<u32>(),
        parts[2].parse::<u32>(),
    ) else {
        return false;
    };
    (1..=12).contains(&m) && (1..=31).contains(&d) && y > 0 && parts[0].len() == 4
}

fn minutes(hhmm: &str) -> i64 {
    let (h, m) = hhmm.split_once(':').unwrap_or(("0", "0"));
    h.parse::<i64>().unwrap_or(0) * 60 + m.parse::<i64>().unwrap_or(0)
}

fn peak_day(window: &Value, y: i32, m: u32, d: u32) -> bool {
    let stamp = format!("{y:04}-{m:02}-{d:02}");
    let has = |key: &str| {
        window[key]
            .as_array()
            .into_iter()
            .flatten()
            .any(|x| x.as_str() == Some(stamp.as_str()))
    };
    if has("peak_dates") {
        return true;
    }
    if has("offpeak_dates") {
        return false;
    }
    let wd = weekday(days_from_ymd(y, m, d));
    window["peak_days"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|n| n.as_i64() == Some(wd))
}

fn in_peak(window: &Value, epoch: f64) -> bool {
    let (y, m, d, hour, minute, _) = parts(epoch);
    let minute = hour as i64 * 60 + minute;
    if !peak_day(window, y, m, d) {
        return false;
    }
    window["peak"].as_array().into_iter().flatten().any(|span| {
        let pair = span.as_array().unwrap();
        let a = minutes(pair[0].as_str().unwrap_or(""));
        let b = minutes(pair[1].as_str().unwrap_or(""));
        a <= minute && minute < b
    })
}

fn guarded(window: &Value, epoch: f64) -> bool {
    let lead = window["guard_lead_s"]
        .as_f64()
        .or_else(|| window["guard_lead_s"].as_i64().map(|n| n as f64))
        .unwrap_or(0.0);
    let lag = window["guard_lag_s"]
        .as_f64()
        .or_else(|| window["guard_lag_s"].as_i64().map(|n| n as f64))
        .unwrap_or(0.0);
    in_peak(window, epoch) || in_peak(window, epoch + lead) || in_peak(window, epoch - lag)
}

fn next_change(window: &Value, epoch: f64) -> Option<f64> {
    let state = guarded(window, epoch);
    edges(window, epoch)
        .into_iter()
        .find(|e| *e > epoch && guarded(window, *e) != state)
}

fn edges(window: &Value, epoch: f64) -> Vec<f64> {
    let lead = window["guard_lead_s"].as_f64().unwrap_or(0.0);
    let lag = window["guard_lag_s"].as_f64().unwrap_or(0.0);
    let (y, m, d, _, _, _) = parts(epoch);
    let first = days_from_ymd(y, m, d) - 40;
    let mut out = Vec::new();
    for n in 0..(80 + 1) {
        let day = first + n;
        let (y, m, d, _, _, _) = parts((day * 86400) as f64);
        if !peak_day(window, y, m, d) {
            continue;
        }
        let base = (day * 86400) as f64;
        for span in window["peak"].as_array().into_iter().flatten() {
            let pair = span.as_array().unwrap();
            out.push(base + minutes(pair[0].as_str().unwrap_or("")) as f64 * 60.0 - lead);
            out.push(base + minutes(pair[1].as_str().unwrap_or("")) as f64 * 60.0 + lag);
        }
    }
    out.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    out
}

fn iso(epoch: f64) -> Option<String> {
    Some(fleetd_infra::time::epoch_ts_f64(epoch))
}

fn describe(window: &Value) -> String {
    let days = window["peak_days"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_i64())
        .filter_map(|n| DAYS.get(n as usize))
        .copied()
        .collect::<Vec<_>>()
        .join(",");
    let spans = window["peak"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| {
            let p = s.as_array().unwrap();
            format!(
                "{}-{}",
                p[0].as_str().unwrap_or(""),
                p[1].as_str().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join(" and ");
    let lead = window["guard_lead_s"].as_i64().unwrap_or(0);
    let lag = window["guard_lag_s"].as_i64().unwrap_or(0);
    let skew = window["clock_max_skew_s"].as_i64().unwrap_or(0);
    format!(
        "{} peak {spans} UTC on {days}, guard {lead}s early to {lag}s late, clock skew <={skew}s",
        window["vendor"].as_str().unwrap_or("")
    )
}

/// gen3 `CLOCK_URLS`: the vendor clocks an OPEN gate is proved against. gen3 holds this as a module constant, so the
/// port does too; an `offpeak.clock_urls` override (a JSON object, vendor → URL) replaces it whole, and a deployment
/// that runs no outbound read sets `{}` and then every open stays closed with "no vendor clock URL declared".
const CLOCK_URLS: &[(&str, &str)] = &[("deepseek", "https://api.deepseek.com/user/balance")];
/// gen3 `CLOCK_TIMEOUT_S`: the bound one HEAD runs under, kept as the last-resort fallback for a pass whose catalog
/// cannot be read. The live value is `offpeak.clock_timeout_s` (proxy-address.json, default the same gen3 5), read by
/// `Clock::from_settings` and adjustable as a settings write. `offpeak.timeout_s` is a different number (the whole pass'
/// systemd wall).
const CLOCK_TIMEOUT_S: i64 = 5;

/// The vendor clock's configuration: the vendor→URL map an open is proved against and the bound its HEAD runs under.
#[derive(Clone, Debug)]
struct Clock {
    urls: std::collections::BTreeMap<String, String>,
    timeout_s: i64,
}

impl Clock {
    fn from_settings(settings: &crate::settings::Settings) -> Clock {
        let mut urls = std::collections::BTreeMap::new();
        match settings.get("offpeak.clock_urls") {
            Value::Object(map) => {
                for (k, v) in map {
                    if let Some(url) = v.as_str() {
                        urls.insert(k, url.to_owned());
                    }
                }
            }
            Value::String(text) if !text.is_empty() => {
                if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) {
                    for (k, v) in map {
                        if let Some(url) = v.as_str() {
                            urls.insert(k, url.to_owned());
                        }
                    }
                }
            }
            _ => {
                for (vendor, url) in CLOCK_URLS {
                    urls.insert((*vendor).to_owned(), (*url).to_owned());
                }
            }
        }
        let timeout_s = settings
            .get("offpeak.clock_timeout_s")
            .as_i64()
            .filter(|n| *n > 0)
            .or_else(|| catalog_int("offpeak.clock_timeout_s").filter(|n| *n > 0))
            .unwrap_or(CLOCK_TIMEOUT_S);
        Clock { urls, timeout_s }
    }
}

/// None when `proven` (a test's epoch) or the vendor's own clock proves this host within the window's skew, else why
/// not. A read that fails leaves the block closed: that is the fail-closed arm, not an escape from it.
fn clock_error(window: &Value, now: f64, proven: Option<f64>, clock: &Clock) -> Option<String> {
    let vendor = window["vendor"].as_str().unwrap_or("");
    let theirs = match proven {
        Some(epoch) => epoch,
        None => match vendor_date(vendor, clock) {
            Ok(epoch) => epoch,
            Err(why) => return Some(why),
        },
    };
    let skew = (now - theirs).abs();
    let max = window["clock_max_skew_s"].as_f64().unwrap_or(0.0);
    if !skew.is_finite() || !max.is_finite() || max < 0.0 {
        return Some(format!("{vendor} vendor clock skew is non-finite"));
    }
    if skew > max {
        return Some(format!(
            "host clock differs from {vendor} by {skew:.0}s (max {max:.0}s)"
        ));
    }
    None
}

/// gen3 `_vendor_date`: the vendor's `Date` epoch from one bounded, credentialless HEAD, or why there is none.
fn vendor_date(vendor: &str, clock: &Clock) -> Result<f64, String> {
    vendor_date_with_curl(vendor, clock, "curl")
}

fn vendor_date_with_curl(vendor: &str, clock: &Clock, curl_exe: &str) -> Result<f64, String> {
    let Some(url) = clock.urls.get(vendor) else {
        return Err(format!("{vendor} has no vendor clock URL declared"));
    };
    // `-q` first: no .curlrc adds credentials, headers or a proxy. `--location` follows a redirect as urllib does, and
    // no `--fail`, so an error status still prints its headers (urllib's HTTPError carries them).
    let timeout_s = u64::try_from(clock.timeout_s.max(1)).unwrap_or(1);
    let timeout = timeout_s.to_string();
    let mut cmd = Command::new(curl_exe);
    cmd.args([
        "-q",
        "--silent",
        "--head",
        "--location",
        "--globoff",
        "--proto",
        "=http,https",
        "--proto-redir",
        "=http,https",
        "--max-time",
        &timeout,
        "-H",
        "Cache-Control: no-cache",
        "-H",
        "Accept: application/json",
        "--",
        url,
    ]);
    let got = fleetd_infra::child::capped(
        &mut cmd,
        None,
        Duration::from_secs(timeout_s),
        CLOCK_MAX_BYTES + 1,
    )
    .map_err(|_| format!("{vendor} vendor clock is unreachable"))?;
    if !got.finished() {
        return Err(format!("{vendor} vendor clock is unreachable"));
    }
    if got.out.len() > CLOCK_MAX_BYTES {
        return Err(format!("{vendor} vendor clock exceeds its {CLOCK_MAX_BYTES}-byte bound"));
    }
    if !got.ok() {
        return Err(format!("{vendor} vendor clock is unreachable"));
    }
    let raw = got.out;
    // The last response's block: a redirect's own headers came before it.
    let text = String::from_utf8_lossy(&raw);
    let block = text
        .rsplit("\r\n\r\n")
        .find(|b| b.trim_start().starts_with("HTTP/"))
        .unwrap_or(&text);
    let mut lines = block.lines().map(str::trim_end);
    let status: u16 = lines
        .find(|l| l.starts_with("HTTP/"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let date = block.lines().map(str::trim_end).find_map(|l| {
        let (name, value) = l.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("date")
            .then(|| value.trim().to_string())
    });
    match date {
        None if !(200..300).contains(&status) => {
            Err(format!("{vendor} vendor clock answered {status} with no Date"))
        }
        None => Err(format!("{vendor} vendor clock Date is malformed")),
        Some(header) => parse_http_date(&header)
            .ok_or_else(|| format!("{vendor} vendor clock Date is malformed")),
    }
}

/// CPython `email.utils.parsedate_to_datetime(header).timestamp()` for an HTTP `Date`, as gen3 reads it:
/// `[Day,] DD Mon YYYY HH:MM[:SS] ZONE`. None where Python raises or answers a naive datetime (`-0000`, no zone),
/// which offpeakverb.py reads as malformed.
fn parse_http_date(header: &str) -> Option<f64> {
    let mut words: Vec<&str> = header.split_whitespace().collect();
    if words
        .first()
        .is_some_and(|w| w.ends_with(',') || DAYS.iter().any(|d| w.eq_ignore_ascii_case(d)))
    {
        words.remove(0);
    }
    let [day, mon, year, clock, zone] = words.as_slice() else {
        return None;
    };
    let day: u32 = day.parse().ok()?;
    let month = (MONTHS.iter().position(|m| m.eq_ignore_ascii_case(mon))? % 12) as u32 + 1;
    // CPython treats a year token not starting with a digit as a swapped zone, not a signed year.
    if !year.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut year: i64 = year.parse().ok()?;
    if year < 100 {
        year += if year > 68 { 1900 } else { 2000 };
    }
    if !valid_civil_date(year, month, day) {
        return None;
    }
    let parts: Vec<i64> = clock
        .split(':')
        .map(|p| p.parse().ok())
        .collect::<Option<Vec<i64>>>()?;
    let (h, mi, s) = match parts.as_slice() {
        [h, mi] => (*h, *mi, 0),
        [h, mi, s] => (*h, *mi, *s),
        _ => return None,
    };
    if !(0..24).contains(&h) || !(0..60).contains(&mi) || !(0..60).contains(&s) {
        return None;
    }
    // CPython `email._parseaddr._timezones` plus the signed numeric offset syntax.
    let hhmm: i64 = match zone.to_ascii_uppercase().as_str() {
        "GMT" | "UT" | "UTC" | "Z" => 0,
        "ADT" => -300,
        "AST" | "EDT" => -400,
        "EST" | "CDT" => -500,
        "CST" | "MDT" => -600,
        "MST" | "PDT" => -700,
        "PST" => -800,
        "-0000" => return None,
        z if z.len() == 5
            && (z.starts_with('+') || z.starts_with('-'))
            && z[1..].bytes().all(|b| b.is_ascii_digit()) =>
        {
            z.parse().ok()?
        }
        _ => return None,
    };
    let offset = (hhmm / 100) * 3600 + (hhmm % 100) * 60;
    // datetime.timezone requires a total offset strictly between -24 and +24 hours.
    if offset.abs() >= 86_400 {
        return None;
    }
    Some(
        (days_from_ymd(year as i32, month, day) * 86_400 + h * 3600 + mi * 60 + s - offset) as f64,
    )
}

/// A civil date `datetime.date` accepts: year 1-9999, a real month, and a day that exists in that month.
fn valid_civil_date(y: i64, m: u32, d: u32) -> bool {
    let (m, d) = (i64::from(m), i64::from(d));
    (1..=9999).contains(&y)
        && (1..=12).contains(&m)
        && d >= 1
        && fleetd_infra::time::civil_from_days(fleetd_infra::time::days_from_civil(y, m, d)) == (y, m, d)
}

/// gen3 `_TOP`: a top-level key is `^[A-Za-z0-9][A-Za-z0-9_-]*:` at the start of a line, value or not.
fn top_key(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    if bytes.first().is_none_or(|c| !c.is_ascii_alphanumeric()) {
        return None;
    }
    let mut i = 1;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
    {
        i += 1;
    }
    (i < bytes.len() && bytes[i] == b':').then(|| line[..i].to_owned())
}

fn blocks_of(text: &str) -> Result<(String, Vec<(String, String)>), String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let starts: Vec<(usize, String)> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| top_key(line).map(|key| (i, key)))
        .collect();
    if starts.is_empty() {
        return Err("config has no top-level YAML keys".into());
    }
    let prefix = lines[..starts[0].0].concat();
    let mut out = Vec::new();
    for (n, (start, key)) in starts.iter().enumerate() {
        let end = starts.get(n + 1).map(|(i, _)| *i).unwrap_or(lines.len());
        out.push((key.clone(), lines[*start..end].concat()));
    }
    Ok((prefix, out))
}

fn items_of(block: &str) -> (String, Vec<(Option<String>, String)>) {
    let lines: Vec<&str> = block.split_inclusive('\n').collect();
    let hits: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("  - "))
        .map(|(i, _)| i)
        .collect();
    let head = if hits.is_empty() {
        block.to_owned()
    } else {
        lines[..hits[0]].concat()
    };
    let mut items = Vec::new();
    for (n, start) in hits.iter().enumerate() {
        let end = hits.get(n + 1).copied().unwrap_or(lines.len());
        let body = lines[*start..end].concat();
        let name = body.lines().next().and_then(item_name);
        items.push((name, body));
    }
    (head, items)
}

fn item_name(line: &str) -> Option<String> {
    let rest = line.trim().strip_prefix("- name:")?.trim();
    let rest = rest.trim_matches('"');
    Some(rest.trim().to_owned()).filter(|s| !s.is_empty())
}

fn disabled_of(item: &str) -> bool {
    item.lines().any(|line| {
        let Some(rest) = line.strip_prefix("    disabled") else {
            return false;
        };
        let Some(rest) = rest.trim_start().strip_prefix(':') else {
            return false;
        };
        let raw = rest.split('#').next().unwrap_or("").trim();
        raw.starts_with('"') || raw.starts_with('\'') || !matches!(raw, "false" | "False" | "FALSE")
    })
}

fn set_disabled(item: &str, closed: bool) -> String {
    let mut kept = Vec::new();
    let mut skip_gate = false;
    for line in item.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix(PRESERVED) {
            if let Ok(Value::String(original)) = serde_json::from_str(rest.trim_end()) {
                kept.push(original);
                skip_gate = true;
                continue;
            }
        }
        if line.starts_with("    disabled") && line.contains(MARK) {
            if skip_gate {
                skip_gate = false;
            }
            continue;
        }
        skip_gate = false;
        kept.push(line.to_owned());
    }
    if !closed {
        return kept.concat();
    }
    let restored = kept.concat();
    if disabled_of(&restored) {
        return restored;
    }
    let flag = format!("    disabled: true  {MARK}\n");
    let flags: Vec<usize> = kept
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("    disabled"))
        .map(|(i, _)| i)
        .collect();
    if flags.len() == 1 {
        let at = flags[0];
        let original = serde_json::to_string(&kept[at]).unwrap_or_default();
        kept.splice(at..=at, [format!("{PRESERVED}{original}\n"), flag]);
    } else {
        if let Some(last) = kept.last_mut().filter(|l| !l.ends_with('\n')) {
            last.push('\n');
        }
        kept.push(flag);
    }
    kept.concat()
}

fn gated_text(
    text: &str,
    names: &std::collections::BTreeSet<String>,
    closed: &std::collections::BTreeSet<String>,
) -> Result<String, String> {
    let (prefix, blocks) = blocks_of(text)?;
    let mut out = prefix;
    for (key, body) in blocks {
        if key != "openai-compatibility" {
            out.push_str(&body);
            continue;
        }
        let (head, items) = items_of(&body);
        out.push_str(&head);
        for (name, item) in items {
            if name.as_ref().is_some_and(|n| names.contains(n)) {
                let shut = name.as_ref().is_some_and(|n| closed.contains(n));
                out.push_str(&set_disabled(&item, shut));
            } else {
                out.push_str(&item);
            }
        }
    }
    Ok(out)
}

fn parts(epoch: f64) -> (i32, u32, u32, u32, i64, u32) {
    let whole = epoch.floor() as i64;
    let days = whole.div_euclid(86400);
    let tod = whole.rem_euclid(86400) as u32;
    let (y, m, d) = ymd_from_days(days);
    (y, m, d, tod / 3600, ((tod % 3600) / 60) as i64, tod % 60)
}

fn weekday(days: i64) -> i64 {
    (3 + days).rem_euclid(7)
}

fn days_from_ymd(y: i32, m: u32, d: u32) -> i64 {
    fleetd_infra::time::days_from_civil(y.into(), m.into(), d.into())
}

fn ymd_from_days(days: i64) -> (i32, u32, u32) {
    let (y, m, d) = fleetd_infra::time::civil_from_days(days);
    (y as i32, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PEAK: f64 = 1_794_362_400.0;
    const OFF: f64 = PEAK + 10.0 * 3600.0;

    fn window() -> Value {
        json!({"vendor": "deepseek", "peak_days": [0, 1, 2, 3, 4],
            "peak": [["01:00", "04:00"], ["06:00", "10:00"]],
            "guard_lead_s": 300, "guard_lag_s": 300, "clock_max_skew_s": 30,
            "offpeak_dates": [], "peak_dates": []})
    }

    /// The shipped clock map, or one pointing at `url` for a local stub: the read is the same code either way.
    fn clock_at(url: &str) -> Clock {
        Clock {
            urls: [("deepseek".to_owned(), url.to_owned())].into_iter().collect(),
            timeout_s: 5,
        }
    }

    /// The declared `offpeak.clock_timeout_s` is load-bearing, not decorative. `catalog_int` reads the shipped catalog's
    /// declared default — not the compiled `CLOCK_TIMEOUT_S` literal — so a change to the catalog default moves what this
    /// reader binds. Proven two ways at the time of writing: with the catalog default temporarily set to 7 an unconfigured
    /// `Clock::from_settings` read 7 (and with it restored to 5, read 5), the arm that fails if the read ignored the
    /// catalog and stayed on the literal. An override of the key moves the bound too, so a deployment can widen or
    /// tighten the HEAD bound as a settings write. The concrete 5 is gen3's `CLOCK_TIMEOUT_S` (fleetd/offpeakverb.py:50),
    /// pinned here so a drift from the ported value is named.
    #[test]
    fn the_declared_clock_timeout_is_what_the_reader_uses() {
        let declared = catalog_int("offpeak.clock_timeout_s")
            .expect("the shipped catalog declares offpeak.clock_timeout_s");
        assert_eq!(declared, 5, "the catalog default is gen3's CLOCK_TIMEOUT_S (offpeakverb.py:50)");

        // No override: the reader's bound is exactly what the catalog declares (5 here; 7 under a temporary 7-catalog).
        let bare = Clock::from_settings(&crate::settings::Settings::empty());
        assert_eq!(bare.timeout_s, declared, "an unconfigured pass runs under the catalog's declared bound");

        // An override of the key moves the bound, so a deployment can widen or tighten it as a settings write.
        let mut doc = Map::new();
        doc.insert("offpeak.clock_timeout_s".into(), json!(7));
        let overridden = Clock::from_settings(&crate::settings::Settings::from_doc(doc));
        assert_eq!(overridden.timeout_s, 7, "a settings write of 7 moves the HEAD bound to 7");
    }

    /// One refused TCP port on this host: a read there fails, which is the unreachable arm.
    fn closed_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    }

    #[test]
    fn the_window_is_one_predicate() {
        let w = window();
        assert!(in_peak(&w, PEAK));
        assert!(!in_peak(&w, OFF));
        assert!(guarded(&w, PEAK - 200.0), "the lead closes early");
        assert!(!guarded(&w, OFF));
        assert_eq!(
            iso(next_change(&w, OFF).unwrap()).as_deref(),
            Some("2026-11-12T00:55:00Z")
        );
        assert!(window_error(Some(&w)).is_none());
        assert!(window_error(Some(&json!({"vendor": "x"})))
            .unwrap()
            .contains("missing"));
        let dead = clock_at(&format!("http://127.0.0.1:{}/x", closed_port()));
        assert_eq!(
            clock_error(&w, OFF, None, &dead).as_deref(),
            Some("deepseek vendor clock is unreachable")
        );
        let mut other = w.clone();
        other["vendor"] = json!("other");
        assert!(clock_error(&other, OFF, None, &dead)
            .unwrap()
            .contains("no vendor clock URL"));
        let mut bad = w.clone();
        bad["peak"] = json!([["04:00", "01:00"]]);
        assert!(window_error(Some(&bad)).unwrap().contains("peak must be"));
    }

    /// `email.utils.parsedate_to_datetime(h).timestamp()` for each header, as CPython 3.14 answers it; None where
    /// Python raises or answers a naive datetime, which offpeakverb.py `_vendor_date` calls malformed.
    #[test]
    fn http_date_reads_as_python_reads_it() {
        for (header, want) in [
            ("Tue, 02 Dec 2026 23:17:54 GMT", Some(1_796_253_474.0)),
            ("02 Dec 2026 23:17:54 +0000", Some(1_796_253_474.0)),
            ("02 Dec 2026 23:17:54 +0130", Some(1_796_248_074.0)),
            ("Wed, 1 Jan 2025 00:00:00 -0500", Some(1_735_707_600.0)),
            ("Thu, 29 Feb 2024 12:00 UTC", Some(1_709_208_000.0)),
            ("Tue, 02 Dec 2026 23:17:54 -0000", None),
            ("Tue, 02 Dec 2026 23:17:54", None),
            ("garbage", None),
        ] {
            assert_eq!(parse_http_date(header), want, "{header}");
        }
    }

    #[test]
    fn http_date_rejects_invalid_datetimes() {
        for header in [
            "31 Apr 2026 12:00 GMT",
            "29 Feb 1900 12:00 GMT",
            "29 Feb 2026 12:00 GMT",
            "00 Dec 2026 12:00 GMT",
            "02 Dece 2026 12:00 GMT",
            "02 Deç 2026 12:00 GMT",
            "02 Dec +2026 12:00 GMT",
            "02 Dec 10000 12:00 GMT",
            "02 Dec 2026 24:00 GMT",
            "02 Dec 2026 12:60 GMT",
            "02 Dec 2026 12:00:60 GMT",
            "02 Dec 2026 12:00 +2400",
            "02 Dec 2026 12:00 -2400",
            "02 Dec 2026 12:00 +2360",
            "02 Dec 2026 12:00 A",
        ] {
            assert_eq!(parse_http_date(header), None, "{header}");
        }
    }

    #[test]
    fn apply_closes_at_peak_and_opens_off_peak() {
        let root = std::env::temp_dir().join(format!("offpeak-pred-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let config = global.join("seats").join("ds4direct").join("config.yaml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let before = "\
host: \"127.0.0.1\"
port: 8360
openai-compatibility:
  - name: \"opencode-go\"
    base-url: \"https://opencode.ai/zen/go/v1\"
  - name: \"deepseek-direct\"
    base-url: \"https://api.deepseek.com/v1\"
    models:
      - name: \"deepseek-v4-pro\"
nonstream-keepalive-interval: 15
";
        std::fs::write(&config, before).unwrap();
        let vendors = serde_json::to_string(&json!({"deepseek": window()})).unwrap();
        let doc = json!({"offpeak.vendors": vendors, "offpeak.providers": "{\"deepseek-direct\":\"deepseek\"}"});
        std::fs::write(
            global.join("settings.json"),
            serde_json::to_vec(&doc).unwrap(),
        )
        .unwrap();
        let settings = crate::settings::Settings::load(&global).unwrap();
        let mut prove = std::collections::BTreeMap::new();
        prove.insert("deepseek".into(), PEAK);
        let rows = apply_pass(&settings, &global.join("seats"), PEAK, Some(&prove));
        assert_eq!(rows[0]["state"], "applied");
        let closed = std::fs::read_to_string(&config).unwrap();
        assert!(
            closed.contains("    disabled: true  # fleet offpeak gate\n"),
            "{closed}"
        );
        assert!(closed.contains("  - name: \"opencode-go\""));
        let again = apply_pass(&settings, &global.join("seats"), PEAK, Some(&prove));
        assert_eq!(again[0]["state"], "unchanged");
        prove.insert("deepseek".into(), OFF);
        let opened = apply_pass(&settings, &global.join("seats"), OFF, Some(&prove));
        assert_eq!(opened[0]["state"], "applied");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), before);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A local stub answer to one HEAD: `status` and a `Date` header on a real socket, then the connection closes.
    fn stub_clock(header: Option<&'static str>) -> (u16, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            // A port nothing dials in two seconds is no client: return rather than block the join on a tree (main)
            // whose gate never reads the clock, so the arm fails on its assertion, not on a hang.
            listener.set_nonblocking(true).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            };
            stream.set_nonblocking(false).unwrap();
            let mut buf = [0u8; 4096];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            let date = header.map(|h| format!("Date: {h}\r\n")).unwrap_or_default();
            let reply = format!(
                "HTTP/1.1 200 OK\r\n{date}Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = std::io::Write::write_all(&mut stream, reply.as_bytes());
        });
        (port, handle)
    }

    /// gen3 test_offpeakverb.py `test_a_close_needs_no_clock_and_an_open_does`: the two arms the gate turns on. A clock
    /// that cannot be proved leaves the block CLOSED and says why, exit 2 (already true on main: a regression guard); a
    /// clock the vendor proves opens the block, removes the marked line and reports no UNKNOWN (the arm main never had).
    #[test]
    fn an_unproved_clock_keeps_the_block_closed_and_a_proved_one_opens_it() {
        let root = std::env::temp_dir().join(format!("offpeak-clock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let config = global.join("seats").join("ds4direct").join("config.yaml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let before = "\
host: \"127.0.0.1\"
openai-compatibility:
  - name: \"opencode-go\"
    base-url: \"https://opencode.ai/zen/go/v1\"
  - name: \"deepseek-direct\"
    base-url: \"https://api.deepseek.com/v1\"
";
        std::fs::write(&config, before).unwrap();
        let vendors = serde_json::to_string(&json!({"deepseek": window()})).unwrap();

        // Arm one: the read fails (a closed port). The block stays CLOSED, the clock_error says why, and the UNKNOWN
        // count emits rc 2.
        let dead = format!("http://127.0.0.1:{}/x", closed_port());
        let doc = json!({"offpeak.vendors": vendors, "offpeak.providers": "{\"deepseek-direct\":\"deepseek\"}",
            "offpeak.clock_urls": json!({"deepseek": dead}).to_string()});
        std::fs::write(global.join("settings.json"), serde_json::to_vec(&doc).unwrap()).unwrap();
        let settings = crate::settings::Settings::load(&global).unwrap();
        let closed = apply_pass(&settings, &global.join("seats"), OFF, None);
        assert_eq!(closed[0]["state"], "applied", "{closed:?}");
        assert_eq!(closed[0]["gates"][0]["closed"], true, "{closed:?}");
        assert_eq!(closed[0]["gates"][0]["unknown"], true, "{closed:?}");
        assert!(
            closed[0]["gates"][0]["clock_error"]
                .as_str()
                .unwrap()
                .contains("unreachable"),
            "{closed:?}"
        );
        let still = std::fs::read_to_string(&config).unwrap();
        assert!(
            still.contains("    disabled: true  # fleet offpeak gate\n"),
            "an unproved clock leaves the gate line: {still}"
        );

        // Arm two: a stub clock answers with this host's own Date, so the vendor proves the clock. The block OPENS, the
        // marked line is gone, and nothing reads UNKNOWN. This is the arm main fails: without the read it stays closed.
        let (port, handle) = stub_clock(Some("Wed, 11 Nov 2026 12:00:00 GMT"));
        let live = format!("http://127.0.0.1:{port}/x");
        let doc = json!({"offpeak.vendors": vendors, "offpeak.providers": "{\"deepseek-direct\":\"deepseek\"}",
            "offpeak.clock_urls": json!({"deepseek": live}).to_string()});
        std::fs::write(global.join("settings.json"), serde_json::to_vec(&doc).unwrap()).unwrap();
        let settings = crate::settings::Settings::load(&global).unwrap();
        let opened = apply_pass(&settings, &global.join("seats"), OFF, None);
        handle.join().unwrap();
        assert_eq!(opened[0]["state"], "applied", "{opened:?}");
        assert_eq!(opened[0]["gates"][0]["closed"], false, "{opened:?}");
        assert_eq!(opened[0]["gates"][0]["unknown"], false, "{opened:?}");
        assert!(opened[0]["gates"][0]["clock_error"].is_null(), "{opened:?}");
        let after = std::fs::read_to_string(&config).unwrap();
        assert!(
            !after.contains("# fleet offpeak gate"),
            "a proved clock opens the gate: {after}"
        );
        assert_eq!(after, before, "opening restores the exact bytes");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn vendor_date_enforces_os_timeout_and_kills_stalling_curl_grandchild() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::mpsc;
        use std::time::Instant;

        let dir = std::env::temp_dir().join(format!("offpeak-curl-wave2-sentinel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("curl.pid");
        let argv_file = dir.join("curl.argv");
        let stub = dir.join("fake-curl");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > {}\nsleep 60 & echo $! > {}\nwait\n",
                argv_file.display(),
                pid_file.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub, perms).unwrap();
        let stub_str = stub.to_string_lossy().into_owned();

        let mut urls = std::collections::BTreeMap::new();
        urls.insert("deepseek".into(), "http://127.0.0.1:1/offpeak-curl-wave2-sentinel".into());
        let clock = Clock { urls, timeout_s: 1 };
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(vendor_date_with_curl("deepseek", &clock, &stub_str));
        });
        let res = rx.recv_timeout(Duration::from_secs(2));
        let got = match res {
            Ok(r) => r,
            Err(_) => {
                if let Ok(t) = std::fs::read_to_string(&pid_file) {
                    if let Ok(p) = t.trim().parse::<i32>() {
                        let _ = Command::new("kill").args(["-9", &p.to_string()]).status();
                    }
                }
                let _ = std::fs::remove_dir_all(&dir);
                panic!("offpeak::vendor_date hung >2s on stalling curl ignoring --max-time");
            }
        };
        let until = Instant::now() + Duration::from_secs(1);
        let mut pid = None;
        while Instant::now() < until {
            if let Some(p) = std::fs::read_to_string(&pid_file).ok().and_then(|t| t.trim().parse::<i32>().ok()) {
                pid = Some(p);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let pid = pid.expect("curl stub grandchild pid recorded");
        let until = Instant::now() + Duration::from_secs(1);
        let mut dead = false;
        while Instant::now() < until {
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next()));
            if matches!(state, None | Some('Z') | Some('X')) {
                dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !dead {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        let seen_argv = std::fs::read_to_string(&argv_file).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got.is_err(), "stalling curl must fail, got {got:?}");
        assert!(dead, "stalling curl grandchild {pid} must be killed");
        assert!(seen_argv.contains("--globoff"), "missing --globoff: {seen_argv}");
        assert!(seen_argv.contains("--proto =http,https"), "missing --proto: {seen_argv}");
        assert!(seen_argv.contains("--proto-redir =http,https"), "missing --proto-redir: {seen_argv}");
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn seat_configs_refuses_symlinked_seat_and_instance_dirs() {
        let dir = std::env::temp_dir().join(format!("g5-w3-offpeak-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let seats = dir.join("seats");
        let victim = dir.join("victim");
        std::fs::create_dir_all(&seats).unwrap();
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("config.yaml"), "openai-compatibility:\n  - name: ds\n").unwrap();
        std::os::unix::fs::symlink(&victim, seats.join("evil-seat")).unwrap();
        let real_seat = seats.join("real-seat");
        std::fs::create_dir_all(real_seat.join("instances")).unwrap();
        std::os::unix::fs::symlink(&victim, real_seat.join("instances").join("evil-inst")).unwrap();
        std::os::unix::fs::symlink(victim.join("config.yaml"), real_seat.join("config.yaml")).unwrap();

        let found = seat_configs(&seats);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(found.is_empty(), "seat_configs must never traverse symlinked dirs/configs: {found:?}");
    }

    #[test]
    fn clock_error_fails_closed_on_nan_or_non_finite_clock() {
        let w = json!({
            "vendor": "deepseek",
            "peak_days": [0, 1, 2, 3, 4],
            "peak": [["01:00", "04:00"]],
            "guard_lead_s": 300,
            "guard_lag_s": 300,
            "clock_max_skew_s": 30
        });
        let clock = Clock { urls: std::collections::BTreeMap::new(), timeout_s: 5 };
        assert!(clock_error(&w, f64::NAN, Some(1000.0), &clock).is_some(), "NaN now must fail closed");
        assert!(clock_error(&w, 1000.0, Some(f64::NAN), &clock).is_some(), "NaN vendor clock must fail closed");
        assert!(clock_error(&w, f64::INFINITY, Some(f64::INFINITY), &clock).is_some(), "Inf clocks must fail closed");
    }

    #[test]
    fn set_disabled_keeps_valid_yaml_line_when_item_lacks_trailing_newline() {
        let item = "  - name: ds\n    base-url: https://example.test";
        let closed = set_disabled(item, true);
        assert!(disabled_of(&closed), "closed item without trailing newline must parse as disabled: {closed:?}");
    }
}
