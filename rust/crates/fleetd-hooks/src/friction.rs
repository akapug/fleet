
mod autopilot;
mod dial;
mod outcome;

pub use autopilot::{FrictionSeams, NativeTaskOp, RoomPoster};
pub use dial::read_dial;

use std::collections::BTreeMap;
use std::path::Path;

use fleetd_infra::duty::{CliAnswer, Refusal};
use fleetd_infra::pyjson::dumps_value;
use fleetd_infra::time::{civil_from_days, days_from_civil, epoch_ts_f64, UtcTimestamp};
use serde_json::{json, Value};

const WINDOW_DAYS: i64 = 7;
const RETAIN_DAYS_DEFAULT: i64 = 29;
const BYPASS_PREFIX_DEFAULT: &str = "bypass:";
use fleetd_infra::friction::{category, excluded, generations as ledger_generations, label, read_generations, token_of, DECLARED, NON_REFUSAL_KINDS};
const CHECKS_SHOWN_DEFAULT: i64 = 8;
const WHY_SHOWN_DEFAULT: i64 = 3;
const WHY_MAX_CHARS_DEFAULT: i64 = 240;
const COST_TOP_DEFAULT: i64 = 15;
const BREAKS_EXPECTED_PER_WEEK_DEFAULT: i64 = 5;
const BREAKS_WEEKS_DEFAULT: i64 = 4;

pub const USAGE: &str = "usage: fleet friction [--days N] [--seat] [--json]
       fleet friction report [--days N] [--seat] [--json]
       fleet friction breaks [--weeks N] [--json]
       fleet friction autopilot [--dry-run] [--json] | --tick | --status
       fleet friction receipt-mark [--json]
       fleet friction dial [N] [--json]
       fleet friction record <guard> [--reason TOKEN]
       fleet friction cost [--days N] [--top N|--all] [--json]
       fleet friction outcome REFUSAL-ID wrong-guard|prevented-mistake --proof TASK-NUMBER
  Refusals per guard over the window (default 7 days), read from the friction ledger; --seat adds the per-seat split.
  Skipped-rung bypasses (`bypass:<ENV>`) and declared passes print as their own census, never as refusals.
  Keys this reader does not compute are null and named in `not_computed` (--json), never a zero or an empty set.";

/// The refusal reason for a clock that did not read. `friction::serve` (a belt against any caller) and the duty's
/// caller both raise it, so it is one definition: a test that asserts the reason cannot drift between the two.
pub const CLOCK_UNAVAILABLE: &str = "clock_unavailable";

/// The keys `--json` answers `null` for, and why. Named in the answer's `not_computed`.
const NOT_COMPUTED: [(&str, &str); 5] = [
    ("outcomes", "needs calibrate's labels.jsonl join; not yet computed here"),
    ("command_shapes", "no validated facts.shape on a refused shell call in this window"),
    ("command_shapes_by_rung", "same source as command_shapes"),
    ("seat_hours", "carries Python round(x, 2|3) of a float quotient (ties-to-even); no exact port here"),
    ("guards[].whys", "null only for a guard no refusal row carried a why for; a row's why is screened through crate::friction_record::why_text and capped by friction.why_shown"),
];

/// The settings this verb reads out of the front's effective map.
pub struct Settings {
    pub bypass_prefix: String,
    pub retain_days: i64,
    pub exclude_project_prefixes: Vec<String>,
    pub checks_shown: i64,
    pub why_shown: i64,
    pub why_max_chars: i64,
    pub breaks_weeks: i64,
    pub breaks_expected_per_week: i64,
}

impl Settings {
    pub fn of(map: &BTreeMap<String, Value>) -> Settings {
        let text = |key: &str| map.get(key).and_then(Value::as_str).map(str::to_owned);
        let int = |key: &str, default: i64| {
            map.get(key)
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())))
                .filter(|n| *n > 0)
                .unwrap_or(default)
        };
        Settings {
            bypass_prefix: text("friction.bypass_prefix").unwrap_or_else(|| BYPASS_PREFIX_DEFAULT.to_owned()),
            retain_days: int("friction.retain_days", RETAIN_DAYS_DEFAULT),
            exclude_project_prefixes: map
                .get("telemetry.exclude_project_prefixes")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .unwrap_or_default(),
            checks_shown: int("friction.checks_shown", CHECKS_SHOWN_DEFAULT),
            why_shown: int("friction.why_shown", WHY_SHOWN_DEFAULT),
            why_max_chars: int("friction.why_max_chars", WHY_MAX_CHARS_DEFAULT),
            breaks_weeks: map.get("friction.breaks_weeks").map_or(BREAKS_WEEKS_DEFAULT, |v| v.as_i64().unwrap_or(0)),
            breaks_expected_per_week: map
                .get("friction.breaks_expected_per_week")
                .and_then(Value::as_i64)
                .filter(|n| *n >= 0)
                .unwrap_or(BREAKS_EXPECTED_PER_WEEK_DEFAULT),
        }
    }
}

/// `fleet friction <args>`: the words after `friction`, over the fleet's global dir. `now` ends the window.
pub fn serve(global_dir: &Path, map: &BTreeMap<String, Value>, args: &[String], now: f64) -> Result<CliAnswer, Refusal> {
    serve_with(global_dir, global_dir, map, args, now, None, None, None)
}

#[allow(clippy::too_many_arguments)]
pub fn serve_with(
    global_dir: &Path,
    state_root: &Path,
    map: &BTreeMap<String, Value>,
    args: &[String],
    now: f64,
    tasks: Option<&fleetd_tasks::Tasks>,
    seat: Option<&str>,
    seams: Option<&FrictionSeams>,
) -> Result<CliAnswer, Refusal> {
    if !now.is_finite() || now <= 0.0 {
        return Err(Refusal::with(
            CLOCK_UNAVAILABLE,
            format!("fleet friction: the clock this read windows by did not read (now={now}); nothing was measured"),
        ));
    }
    let verb = args.first().map(String::as_str);
    if verb == Some("dial") {
        return dial::serve(global_dir, state_root, map, &args[1..], seat, now);
    }
    if verb == Some("breaks") {
        return breaks_serve(global_dir, map, &args[1..], now);
    }
    if matches!(verb, Some("receipt-mark" | "autopilot" | "outcome")) {
        const NOT_COMPOSED: &str = "fleet friction: the resident's friction owner is not composed (frictionpilot.enabled is off or the state root is a throwaway); nothing was read";
        if map.get("frictionpilot.enabled").is_some_and(|v| v.as_bool() != Some(true)) {
            return Ok(CliAnswer::refuse(3, NOT_COMPOSED.into()));
        }
        if verb == Some("outcome") {
            let Some(tasks) = tasks.filter(|t| t.root() == global_dir) else {
                return Ok(CliAnswer::refuse(3, NOT_COMPOSED.into()));
            };
            return Ok(outcome::serve(tasks, map, &args[1..], seat, now));
        }
        if verb == Some("receipt-mark") {
            return receipt_mark_serve(&args[1..]);
        }
        let flags = &args[1..];
        let allowed = ["--dry-run", "--json", "--tick", "--status"];
        if let Some(bad) = flags.iter().map(String::as_str).filter(|flag| !allowed.contains(flag)).min() {
            return Ok(CliAnswer {
                lines: Vec::new(),
                notes: vec![format!("fleet friction autopilot: unknown argument '{bad}'"), USAGE.to_owned()],
                rc: 2,
            });
        }
        if flags.iter().any(|flag| flag == "--status") {
            return Ok(autopilot_status(global_dir, map));
        }
        return Ok(autopilot::run_pass(global_dir, map, flags, now, tasks, seams));
    }
    if crate::verbs::asks_help(args) {
        return Ok(refused(USAGE));
    }
    let args = match args.split_first() {
        Some((head, tail)) if head == "report" => tail,
        _ => args,
    };
    if args.first().map(String::as_str) == Some("cost") {
        return cost_serve(global_dir, map, &args[1..], now);
    }
    let settings = Settings::of(map);
    let (mut days, mut by_seat, mut want_json) = (WINDOW_DAYS, false, false);
    let mut rest = args;
    while let Some((head, tail)) = rest.split_first() {
        rest = tail;
        match head.as_str() {
            "--json" => want_json = true,
            "--seat" => by_seat = true,
            "--days" => match rest.first().and_then(|v| v.trim().parse::<i64>().ok()).filter(|n| *n > 0) {
                Some(n) => (days, rest) = (n, &rest[1..]),
                None => return Ok(refused(&format!("--days needs a positive whole number\n{USAGE}"))),
            },
            other => return Ok(refused(&format!("fleet friction: unknown argument '{other}'\n{USAGE}"))),
        }
    }
    let ledger = global_dir.join(".state").join("friction.jsonl");
    let mut census = Census::new(days, now, &settings);
    for file in read_generations(&ledger, days, now, settings.retain_days) {
        if stream_friction_file(&file, |raw, _| {
            let line = raw.strip_suffix(b"\r").unwrap_or(raw);
            if let Ok(row) = fleetd_infra::json::decode::<Value>(line) {
                census.row(&row);
            }
        })
        .is_err()
        {
            return Ok(unreadable_answer(&census, &ledger, days, want_json));
        }
    }
    let value = census.finish(&ledger);
    if want_json {
        return Ok(json_answer(&value));
    }
    Ok(CliAnswer::out(0, census_lines(&value, days, by_seat, settings.checks_shown)))
}

fn cost_days_of(map: &BTreeMap<String, Value>) -> Result<i64, Refusal> {
    match map.get("friction.cost_days") {
        None | Some(Value::Null) => Ok(WINDOW_DAYS),
        Some(v) => v
            .as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            .filter(|n| *n > 0 && !v.is_boolean())
            .ok_or_else(|| {
                Refusal::with(
                    "settings",
                    format!(
                        "fleet friction cost: friction.cost_days is {v} — days and top must be positive whole numbers"
                    ),
                )
            }),
    }
}

fn cost_source_bytes_of(map: &BTreeMap<String, Value>) -> Option<u64> {
    map.get("friction.cost_source_bytes")
        .and_then(|v| (!v.is_boolean()).then(|| v.as_u64()).flatten())
        .filter(|&n| n > 0)
}

fn cost_inventory_bounds(map: &BTreeMap<String, Value>) -> (usize, usize) {
    let files = map
        .get("friction.cost_inventory_files")
        .and_then(|v| (!v.is_boolean()).then(|| v.as_u64()).flatten())
        .filter(|&n| n > 0)
        .unwrap_or(5000) as usize;
    let header_bytes = map
        .get("friction.cost_header_bytes")
        .and_then(|v| (!v.is_boolean()).then(|| v.as_u64()).flatten())
        .filter(|&n| n > 0)
        .unwrap_or(65_536) as usize;
    (files, header_bytes)
}

fn cost_inventory(global_dir: &Path, map: &BTreeMap<String, Value>) -> (Vec<Value>, Value) {
    let (file_limit, header_limit) = cost_inventory_bounds(map);
    let dirs = [
        ("store", global_dir.join("store")),
        ("reflex", global_dir.join("reflexes")),
    ];
    let mut rules: Vec<Value> = Vec::new();
    let mut scanned = 0usize;
    let mut complete = true;
    for (root_scope, dir) in dirs {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".md") {
                continue;
            }
            scanned += 1;
            if scanned > file_limit {
                return (
                    rules,
                    json!({"complete": false, "files": scanned - 1, "reason": "inventory file bound"}),
                );
            }
            let kind = if name.starts_with("prior-") || name.starts_with("legacy-") {
                "prior"
            } else if name.starts_with("heuristic-") {
                "heuristic"
            } else if name.starts_with("lex-") {
                "lexicon"
            } else if name.starts_with("ref-") {
                "reference"
            } else if name.starts_with("reflex-") {
                "reflex"
            } else {
                continue;
            };
            let path = entry.path();
            let Ok(bytes) = fleetd_infra::fs::read_regular(&path) else {
                complete = false;
                continue;
            };
            let mut fences = 0u8;
            let mut used = 0usize;
            let mut id: Option<String> = None;
            let mut status = "live".to_owned();
            let mut valid_until: Option<String> = None;
            let mut ok = true;
            for raw_line in bytes.split_inclusive(|&b| b == b'\n') {
                used = used.saturating_add(raw_line.len());
                if used > header_limit {
                    ok = false;
                    break;
                }
                let Ok(line) = std::str::from_utf8(raw_line) else {
                    ok = false;
                    break;
                };
                if line.trim() == "---" {
                    fences += 1;
                    if fences == 2 {
                        break;
                    }
                    continue;
                }
                if fences != 1 {
                    ok = false;
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    let k = k.trim().to_ascii_lowercase();
                    let v = v.trim().trim_matches('"').trim_matches('\'').to_owned();
                    match k.as_str() {
                        "id" if kind != "lexicon" => id = Some(v),
                        "term" if kind == "lexicon" => id = Some(v),
                        "name" if kind == "reference" && id.is_none() => id = Some(v),
                        "status" if !v.is_empty() => status = v,
                        "valid_until" if !v.is_empty() => valid_until = Some(v),
                        _ => {}
                    }
                }
            }
            if !ok || fences != 2 {
                complete = false;
                continue;
            }
            if let Some(identity) = id.filter(|s| !s.is_empty()) {
                rules.push(json!({
                    "id": identity,
                    "type": kind,
                    "scope": root_scope,
                    "status": status,
                    "valid_until": valid_until,
                }));
            }
        }
    }
    (rules, json!({"complete": complete, "files": scanned}))
}

fn cost_top_of(map: &BTreeMap<String, Value>) -> Result<i64, Refusal> {
    match map.get("friction.cost_top") {
        None => Ok(COST_TOP_DEFAULT),
        Some(v) => match v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).filter(|n| *n > 0) {
            Some(n) => Ok(n),
            None => Err(Refusal::with(
                "settings",
                format!("fleet friction cost: friction.cost_top is {v} — days and top must be positive whole numbers"),
            )),
        },
    }
}

fn autopilot_status(global_dir: &Path, map: &BTreeMap<String, Value>) -> CliAnswer {
    let path = global_dir.join(".state/friction-autopilot.json");
    let state = fleetd_infra::fs::read_regular(&path).ok()
        .and_then(|bytes| fleetd_infra::json::decode::<Value>(&bytes).ok())
        .filter(|state| state["v"].as_f64() == Some(1.0))
        .unwrap_or(Value::Null);
    let Some(at) = state["last_pass"].as_f64() else {
        let every = map.get("frictionpilot.pass_every_s").and_then(Value::as_u64).filter(|n| *n > 0).unwrap_or(900);
        return CliAnswer::out(0, vec![format!(
            "friction autopilot: no resident pass has run yet and the state file carries none (every {every}s)"
        )]);
    };
    let mut lines = vec![format!("friction autopilot: last resident pass {}", epoch_ts_f64(at))];
    if let Some(kept) = state["last_lines"].as_array() {
        lines.extend(kept.iter().filter_map(Value::as_str).filter(|line| !line.contains('\n')).map(str::to_owned));
        if lines.len() == 1 {
            lines.push("(a quiet pass)".to_owned());
        }
    } else {
        lines.push("(the stored pass's lines were not kept; this start has not run one yet)".to_owned());
    }
    CliAnswer::out(0, lines)
}

const MARK: &str = "[fleet/friction-autopilot:";

fn receipt_mark_serve(args: &[String]) -> Result<CliAnswer, Refusal> {
    match args {
        [] => Ok(CliAnswer::out(0, vec![MARK.to_owned()])),
        [one] if one == "--json" => Ok(json_answer(&json!({"mark": MARK}))),
        _ => Ok(refused("usage: fleet friction receipt-mark [--json]")),
    }
}

fn iso_week(at: f64) -> (String, i64) {
    let day = (at / 86_400.0).floor() as i64;
    let (y, m, d) = civil_from_days(day);
    let weekday = (days_from_civil(y, m, d) + 3).rem_euclid(7);
    let monday = day - weekday;
    // The ISO year is the year of the week's Thursday (monday + 3).
    let (ty, _, _) = civil_from_days(monday + 3);
    (format!("{:04}-W{:02}", ty, iso_week_number(monday, ty)), monday * 86_400)
}

/// The ISO week number of the Monday `monday` in ISO year `ty` (the Thursday's year): exactly Python's
/// `date.isocalendar().week`. Week 1 is the week containing Jan 4 (the first Thursday of the year), so the count is
/// the Monday's offset from the year's first ISO week's Monday — `(monday - jan1 + jan1_weekday) / 7 + 1`, minus one
/// more when Jan 1 itself falls Thu..Sun (ISO weekday > 3), because then the year's first Monday belongs to the
/// PREVIOUS year's last week and this year's week 1 starts a week later. `jan1_weekday` is ISO (Mon=0).
fn iso_week_number(monday: i64, ty: i64) -> i64 {
    let jan1 = days_from_civil(ty, 1, 1);
    let jan1_weekday = (jan1 + 3).rem_euclid(7);
    let week = (monday - jan1 + jan1_weekday).div_euclid(7) + 1;
    if jan1_weekday > 3 {
        week - 1
    } else {
        week
    }
}

fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = sorted.len() / 2;
    Some(if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    })
}

fn say_hours(seconds: Option<f64>) -> String {
    match seconds {
        None => "UNKNOWN".to_owned(),
        Some(s) if s >= 172_800.0 => format!("{:.1}d", s / 86_400.0),
        Some(s) => format!("{:.1}h", s / 3600.0),
    }
}

fn breaks_serve(global_dir: &Path, map: &BTreeMap<String, Value>, args: &[String], now: f64) -> Result<CliAnswer, Refusal> {
    const BREAKS_USAGE: &str = "fleet friction breaks [--weeks N] [--json]";
    let mut weeks: Option<i64> = None;
    let mut want_json = false;
    let mut rest = args;
    while let Some((head, tail)) = rest.split_first() {
        rest = tail;
        match head.as_str() {
            "--help" | "-h" => return Ok(CliAnswer::out(0, vec![BREAKS_USAGE.to_owned()])),
            "--json" => want_json = true,
            "--weeks" => match rest.first().and_then(|v| v.trim().parse::<i64>().ok()).filter(|n| *n > 0) {
                Some(n) => {
                    weeks = Some(n);
                    rest = &rest[1..];
                }
                None => return Ok(CliAnswer { lines: Vec::new(), notes: vec![BREAKS_USAGE.to_owned()], rc: 2 }),
            },
            _ => return Ok(CliAnswer { lines: Vec::new(), notes: vec![BREAKS_USAGE.to_owned()], rc: 2 }),
        }
    }
    let settings = Settings::of(map);
    let weeks = weeks.unwrap_or(settings.breaks_weeks);
    if weeks <= 0 {
        return Err(Refusal::with("settings", "fleet friction breaks: friction.breaks_weeks must be a positive whole number"));
    }
    let expected = settings.breaks_expected_per_week;
    let since = now - weeks as f64 * 7.0 * 86_400.0;
    if [since, now].iter().any(|at| UtcTimestamp::from_unix_parts(at.floor() as i64, 0).is_none()) {
        return Ok(refused(BREAKS_USAGE));
    }
    let ledger = global_dir.join(".state").join("friction.jsonl");

    let mut episodes: BTreeMap<String, Episode> = BTreeMap::new();
    let mut unmatched_notice = 0_i64;
    let mut unmatched_fix = 0_i64;
    let mut retained: Option<f64> = None;
    let window_end = epoch_ts_f64(now);
    for file in read_generations(&ledger, weeks * 7, now, settings.retain_days) {
        if let Err(e) = stream_friction_file(&file, |raw, terminated| {
            if !terminated {
                return;
            }
            let Ok(row) = fleetd_infra::json::decode::<Value>(raw) else {
                return;
            };
            let kind = row.get("kind").and_then(Value::as_str).unwrap_or("");
            let at = row
                .get("ts")
                .and_then(Value::as_str)
                .and_then(UtcTimestamp::parse_utc_seconds)
                .map(UtcTimestamp::as_unix_f64);
            if let Some(at) = at {
                retained = Some(retained.map_or(at, |r| r.min(at)));
            }
            if !matches!(kind, "break" | "notice" | "fix") {
                return;
            }
            let Some(at) = at else {
                return;
            };
            if kind == "break" {
                let key = token_of(row.get("ref"));
                let key = if key.is_empty() { token_of(row.get("id")) } else { key };
                let key = if key.is_empty() { "?".to_owned() } else { key };
                let ep = episodes.entry(key).or_insert_with(|| Episode { at, notice_at: None, fix_at: None });
                ep.at = ep.at.min(at);
                return;
            }
            let ref_ = token_of(row.get("ref"));
            match episodes.get_mut(&ref_) {
                Some(ep) if !ref_.is_empty() => {
                    if kind == "notice" {
                        ep.notice_at.get_or_insert(at);
                    } else {
                        ep.fix_at.get_or_insert(at);
                    }
                }
                _ => {
                    if kind == "notice" {
                        unmatched_notice += 1;
                    } else {
                        unmatched_fix += 1;
                    }
                }
            }
        }) {
            let reason = match e.kind() {
                std::io::ErrorKind::PermissionDenied => "unreadable: PermissionError",
                std::io::ErrorKind::NotADirectory => "unreadable: NotADirectoryError",
                _ if file.is_dir() => "unreadable: IsADirectoryError",
                _ => "unreadable: OSError",
            };
            if want_json {
                let report = json!({
                    "weeks": weeks, "ledger": ledger.display().to_string(), "unreadable": reason,
                    "expected_per_week": expected, "by_week": null, "unmatched": null,
                    "retained_since": null, "window_start": null, "window_end": window_end,
                });
                return Ok(CliAnswer::out(1, vec![dumps_value(&report, None, true)]));
            }
            return Ok(CliAnswer {
                lines: Vec::new(),
                notes: vec![format!("fleet friction breaks: UNREADABLE — {reason} ({}). This is NOT zero breaks.", ledger.display())],
                rc: 1,
            });
        }
    }

    let mut by_week: BTreeMap<String, WeekFold> = BTreeMap::new();
    for ep in episodes.values() {
        if !(since <= ep.at && ep.at <= now) {
            continue;
        }
        let (wkey, _) = iso_week(ep.at);
        let w = by_week.entry(wkey).or_default();
        w.breaks += 1;
        match ep.notice_at {
            Some(n) => w.notice_s.push((n - ep.at).max(0.0)),
            None => w.unnoticed += 1,
        }
        match ep.fix_at {
            Some(f) => w.fix_s.push((f - ep.at).max(0.0)),
            None => w.open += 1,
        }
    }

    let start_day = (since / 86_400.0).floor() as i64;
    let (sy, sm, sd) = civil_from_days(start_day);
    let start_weekday = (days_from_civil(sy, sm, sd) + 3).rem_euclid(7);
    let mut monday = start_day - start_weekday; // the Monday of the window's first day
    let mut by_week_rows: Vec<Value> = Vec::new();
    while monday * 86_400 <= (now as i64) {
        let (wkey, monday_epoch) = iso_week(monday as f64 * 86_400.0);
        let w = by_week.get(&wkey).cloned().unwrap_or_default();
        let begin = since.max(monday_epoch as f64);
        let end = if begin > now { begin } else { now.min(monday_epoch as f64 + 7.0 * 86_400.0) };
        let coverage = match retained {
            None => "none",
            Some(r) if end < r => "none",
            Some(r) if begin < r => "partial",
            Some(_) => "full",
        };
        let known = coverage != "none";
        by_week_rows.push(json!({
            "week": wkey,
            "breaks": if known { json!(w.breaks) } else { Value::Null },
            "expected": expected,
            "coverage": coverage,
            "open": if known { json!(w.open) } else { Value::Null },
            "unnoticed": if known { json!(w.unnoticed) } else { Value::Null },
            "median_notice_s": median(&w.notice_s),
            "median_fix_s": median(&w.fix_s),
        }));
        monday += 7; // a DAY number: calendar week advance is +7 days, not 7*86400 seconds
    }

    let window_start = epoch_ts_f64(since);
    let retained_since = retained.map(epoch_ts_f64);
    if want_json {
        return Ok(json_answer(&json!({
            "weeks": weeks,
            "ledger": ledger.display().to_string(),
            "unreadable": null,
            "expected_per_week": expected,
            "by_week": by_week_rows,
            "unmatched": {"notice": unmatched_notice, "fix": unmatched_fix},
            "retained_since": retained_since,
            "window_start": window_start,
            "window_end": window_end,
        })));
    }
    let mut lines = vec![
        format!(
            "fleet friction breaks — reversible breaks per ISO week, {window_start} .. {window_end} (expected rate {expected}/week: a reported comparator, NOT an error budget or a paging threshold)"
        ),
        format!(
            "  the ledger retains rows from {}; a week before that is UNKNOWN, never zero breaks",
            retained_since.as_deref().unwrap_or("nothing (no rows)")
        ),
    ];
    for w in &by_week_rows {
        let week = w["week"].as_str().unwrap_or("?");
        let expected = w["expected"].as_i64().unwrap_or(0);
        match w["breaks"].as_i64() {
            None => lines.push(format!(
                "  {week}  UNKNOWN (expected {expected}): the ledger no longer holds this week"
            )),
            Some(breaks) => {
                let coverage = w["coverage"].as_str().unwrap_or("full");
                let notice = say_hours(w["median_notice_s"].as_f64());
                let fix = say_hours(w["median_fix_s"].as_f64());
                let open = w["open"].as_i64().unwrap_or(0);
                let unnoticed = w["unnoticed"].as_i64().unwrap_or(0);
                let mut line = format!(
                    "  {week}  {breaks:>2} break{}{} (expected {expected}): noticed {notice}, fixed {fix}",
                    if breaks == 1 { "" } else { "s" },
                    if coverage == "partial" { " at least (partly retained)" } else { "" }
                );
                if open > 0 {
                    line.push_str(&format!("; {open} still open"));
                }
                if unnoticed > 0 {
                    line.push_str(&format!("; {unnoticed} unnoticed"));
                }
                lines.push(line);
            }
        }
    }
    if unmatched_notice > 0 || unmatched_fix > 0 {
        lines.push(format!(
            "  unmatched: {unmatched_notice} notice, {unmatched_fix} fix event{} named a break no break event recorded",
            if unmatched_fix == 1 { "" } else { "s" }
        ));
    }
    Ok(CliAnswer::out(0, lines))
}

/// One break/notice/fix episode in the fold: the break's earliest `at`, and the first `notice_at`/`fix_at` that
/// matched its `ref` (None = no such event, so the latency is UNKNOWN).
#[derive(Default)]
struct Episode {
    at: f64,
    notice_at: Option<f64>,
    fix_at: Option<f64>,
}

/// One ISO week's fold: the break count, the still-open and unnoticed counts, and the per-week latency samples.
#[derive(Clone, Default)]
struct WeekFold {
    breaks: i64,
    open: i64,
    unnoticed: i64,
    notice_s: Vec<f64>,
    fix_s: Vec<f64>,
}

fn cost_serve(global_dir: &Path, map: &BTreeMap<String, Value>, args: &[String], now: f64) -> Result<CliAnswer, Refusal> {
    const COST_USAGE: &str = "usage: fleet friction cost [--days N] [--top N|--all] [--json]\n  Read-only refusal-event counts over the retained window; --top and --all change only the view.";
    let (mut days, mut top, mut want_json, mut everything) = (None, None, false, false);
    let mut rest = args;
    while let Some((head, tail)) = rest.split_first() {
        rest = tail;
        match head.as_str() {
            "--json" => want_json = true,
            "--all" => everything = true,
            "--days" | "--top" => {
                let slot = if head == "--days" { &mut days } else { &mut top };
                match rest.first().and_then(|v| v.trim().parse::<i64>().ok()).filter(|n| *n > 0) {
                    Some(n) => {
                        *slot = Some(n);
                        rest = &rest[1..];
                    }
                    None => {
                        return Ok(refused(&format!("fleet friction cost: {head} needs a positive whole number\n{COST_USAGE}")))
                    }
                }
            }
            other => return Ok(refused(&format!("fleet friction cost: unknown argument '{other}'\n{COST_USAGE}"))),
        }
    }
    let settings = Settings::of(map);
    let days = match days {
        Some(n) => n,
        None => cost_days_of(map)?,
    };
    let top = match top {
        Some(n) => n,
        None => cost_top_of(map)?,
    };
    let source_bytes_cap = cost_source_bytes_of(map);
    let since = now - days as f64 * 86_400.0;
    let ledger = global_dir.join(".state").join("friction.jsonl");
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut invalid = 0_i64;
    let mut unreadable = false;
    let mut unreadable_reason: Option<String> = None;
    let generations = read_generations(&ledger, days, now, settings.retain_days);
    if let Some(source_bytes_cap) = source_bytes_cap {
        let mut source_bytes: u64 = 0;
        for file in &generations {
            match std::fs::symlink_metadata(file) {
                Ok(meta) if meta.is_file() => {
                    source_bytes = source_bytes.saturating_add(meta.len());
                    if source_bytes > source_bytes_cap {
                        unreadable = true;
                        unreadable_reason = Some(format!(
                            "source exceeds friction.cost_source_bytes ({source_bytes} > {source_bytes_cap})"
                        ));
                        break;
                    }
                }
                Ok(_) => {
                    unreadable = true;
                    unreadable_reason = Some("unreadable: OSError".to_owned());
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    unreadable = true;
                    unreadable_reason = Some("unreadable: OSError".to_owned());
                    break;
                }
            }
        }
    }
    if !unreadable {
    for file in generations {
        if stream_friction_file(&file, |raw, _| {
            let line = raw.strip_suffix(b"\r").unwrap_or(raw);
            let Ok(row) = fleetd_infra::json::decode::<Value>(line) else {
                return;
            };
            if row.get("kind").and_then(Value::as_str).is_some_and(|k| NON_REFUSAL_KINDS.contains(&k)) {
                return;
            }
            let at = row
                .get("ts")
                .and_then(Value::as_str)
                .and_then(UtcTimestamp::parse_iso_utc)
                .map(UtcTimestamp::as_unix_f64);
            let Some(at) = at else {
                invalid += 1;
                return;
            };
            if !(since <= at && at <= now) || excluded(&row, &settings.exclude_project_prefixes) {
                return;
            }
            let key = format!("{}|{}", token_of(row.get("guard")), token_or(row.get("reason")));
            *counts.entry(key).or_default() += 1;
        })
        .is_err()
        {
            unreadable = true;
            unreadable_reason = Some("unreadable: OSError".to_owned());
            break;
        }
    }
    }
    let mut ranked_rows: Vec<(String, i64)> = if unreadable { Vec::new() } else { counts.into_iter().collect() };
    ranked_rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let shown: Vec<(String, i64)> = if everything {
        ranked_rows
    } else {
        ranked_rows.into_iter().take(top as usize).collect()
    };
    let entries: Vec<Value> = shown
        .into_iter()
        .map(|(key, n)| {
            json!({
                "rule": format!("gate:{key}"),
                "metric": "refusal-events",
                "observed_events": n,
                "units": "events/retained-window",
                "valid_until": Value::Null,
            })
        })
        .collect();
    let (inv_rules, inv_coverage) = cost_inventory(global_dir, map);
    let status = if unreadable { "UNKNOWN" } else { "observed" };
    let (start, end) = (epoch_ts_f64(since), epoch_ts_f64(now));
    let mut value = json!({
        "days": days,
        "top": top,
        "window_start": start,
        "window_end": end,
        "rankings": {"refusals": entries},
        "sources": {"refusals": {"status": status, "invalid_rows": invalid}},
        "inventory": {"rules": inv_rules, "coverage": inv_coverage},
        "unreadable": if unreadable { json!(unreadable_reason.as_deref().unwrap_or("unreadable: OSError")) } else { Value::Null },
    });
    value["not_computed"] = json!([
        {"key": "rankings.deliveries", "why": "needs the injection fire ledger reader; not yet computed here"},
    ]);
    if want_json {
        let mut answer = json_answer(&value);
        if unreadable {
            answer.rc = 1;
        }
        return Ok(answer);
    }
    let mut lines = vec![format!("rule cost proxy: {start} .. {end}; full-window coverage UNKNOWN")];
    lines.push(format!("refusals: {status}; invalid rows {invalid}; units events/retained-window"));
    for entry in &entries {
        lines.push(format!(
            "  {:>7}  {}  valid_until=UNKNOWN; legitimate UNKNOWN; harm UNKNOWN; keep/UNKNOWN",
            entry["observed_events"], entry["rule"]
        ));
    }
    lines.push("deliveries and inventory: not computed (named in the --json not_computed); nothing measured".to_owned());
    Ok(CliAnswer::out(if unreadable { 1 } else { 0 }, lines))
}

fn unreadable_answer(census: &Census, ledger: &Path, days: i64, want_json: bool) -> CliAnswer {
    let report = census.unreadable(ledger, days, "OSError");
    if want_json {
        return CliAnswer::out(1, vec![dumps_value(&report, None, true)]);
    }
    CliAnswer {
        lines: Vec::new(),
        notes: vec![format!(
            "fleet friction: UNREADABLE — {} ({}). This is NOT zero refusals.",
            report["unreadable"].as_str().unwrap_or("unreadable"),
            ledger.display()
        )],
        rc: 1,
    }
}

fn not_computed(has_shapes: bool) -> Value {
    Value::Array(NOT_COMPUTED.iter().filter(|(key, _)| !has_shapes || !key.starts_with("command_shapes")).map(|(key, why)| json!({"key": key, "why": why})).collect())
}

fn refused(text: &str) -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: text.split('\n').map(str::to_owned).collect(), rc: 2 }
}

fn json_answer(value: &Value) -> CliAnswer {
    CliAnswer::out(0, vec![dumps_value(value, None, true)])
}

fn stream_friction_file(path: &Path, mut on_line: impl FnMut(&[u8], bool)) -> std::io::Result<bool> {
    let file = match fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let res = fleetd_infra::lines::Lines::new(&file, 0).for_each(|line| {
        if !line.over_long {
            on_line(line.bytes(), line.terminated);
        }
    });
    if meta.len() >= fleetd_infra::fs::COLD_FADVISE_BYTES {
        fleetd_infra::fs::fadvise_dontneed(&file);
    }
    res?;
    Ok(true)
}


fn rung_of(reason: Option<&str>) -> String {
    reason
        .filter(|r| crate::settle::friction::token(r))
        .and_then(|r| r.rsplit_once(':'))
        .map_or("(unlabeled)", |(_, last)| last)
        .to_owned()
}

fn checks_of(row: &Value, guard: &str) -> Vec<String> {
    let named = row
        .get("facts")
        .and_then(|f| f.get("checks"))
        .and_then(Value::as_str)
        .filter(|c| crate::settle::friction::token(c));
    match named {
        Some(c) => c.split('.').map(str::to_owned).collect(),
        None if !guard.is_empty() => vec![rung_of(row.get("reason").and_then(Value::as_str))],
        None => vec!["(unlabeled)".to_owned()],
    }
}

#[derive(Default)]
struct Census {
    days: i64,
    prefix: String,
    expected_per_week: i64,
    excluded: Vec<String>,
    invalid: i64,
    total: i64,
    passes: [i64; 3],
    guards: BTreeMap<String, BTreeMap<String, i64>>,
    per_rung: BTreeMap<String, BTreeMap<String, BTreeMap<String, i64>>>,
    shapes: BTreeMap<String, i64>,
    shapes_by_rung: BTreeMap<String, BTreeMap<String, i64>>,
    per_check: BTreeMap<String, BTreeMap<String, i64>>,
    by_guard: BTreeMap<String, BTreeMap<String, i64>>,
    by_env: BTreeMap<String, i64>,
    bypass_total: i64,
    mismatched: i64,
    by_gate: BTreeMap<String, BTreeMap<String, i64>>,
    by_declared: BTreeMap<String, i64>,
    declared_total: i64,
    since: f64,
    until: f64,
    why_shown: i64,
    why_max_chars: i64,
    whys: BTreeMap<String, Vec<(f64, String)>>,
}

impl Census {
    fn new(days: i64, now: f64, settings: &Settings) -> Census {
        Census {
            days,
            prefix: settings.bypass_prefix.clone(),
            expected_per_week: settings.breaks_expected_per_week,
            excluded: settings.exclude_project_prefixes.clone(),
            why_shown: settings.why_shown,
            why_max_chars: settings.why_max_chars,
            since: now - days as f64 * 86_400.0,
            until: now,
            ..Census::default()
        }
    }

    fn row(&mut self, row: &Value) {
        if excluded(row, &self.excluded) {
            return;
        }
        let at = row.get("ts").and_then(Value::as_str).and_then(UtcTimestamp::parse_iso_utc);
        let guard = token_of(row.get("guard"));
        if row.get("kind").and_then(Value::as_str) != Some(DECLARED) && (guard.is_empty() || at.is_none()) {
            self.invalid += 1;
            return;
        }
        if !at.map(UtcTimestamp::as_unix_f64).is_some_and(|at| (self.since..=self.until).contains(&at)) {
            return;
        }
        match category(row, &self.prefix) {
            Some("declared") => {
                let reason = token_or(row.get("reason"));
                *self.by_gate.entry(token_or(row.get("gate"))).or_default().entry(reason.clone()).or_default() += 1;
                *self.by_declared.entry(reason).or_default() += 1;
                self.declared_total += 1;
            }
            Some("bypass") => {
                let reason = token_of(row.get("reason"));
                let env = match reason.strip_prefix(self.prefix.as_str()).unwrap_or("") {
                    "" => "(unlabeled)".to_owned(),
                    env => env.to_owned(),
                };
                *self.by_guard.entry(guard).or_default().entry(env.clone()).or_default() += 1;
                *self.by_env.entry(env).or_default() += 1;
                self.bypass_total += 1;
            }
            Some("rewrite") => self.passes[0] += 1,
            Some("cant_tell") => self.passes[1] += 1,
            Some("other_pass") => self.passes[2] += 1,
            Some("refusal") => {
                let seat = label(row);
                *self.guards.entry(guard.clone()).or_default().entry(seat.clone()).or_default() += 1;
                let rung = rung_of(row.get("reason").and_then(Value::as_str));
                let reason = row.get("reason").and_then(Value::as_str).unwrap_or_default();
                if guard == "argv-guard" && (reason.starts_with("PreToolUse:Bash:") || reason.starts_with("PreToolUse:Monitor:")) {
                    let shape = row.pointer("/facts/shape").and_then(Value::as_str)
                        .filter(|s| crate::settle::friction::valid_shape(s)).unwrap_or("UNKNOWN:missing");
                    *self.shapes.entry(shape.to_owned()).or_default() += 1;
                    *self.shapes_by_rung.entry(rung.clone()).or_default().entry(shape.to_owned()).or_default() += 1;
                }
                *self.per_rung.entry(guard.clone()).or_default().entry(seat).or_default().entry(rung).or_default() += 1;
                for check in checks_of(row, &guard) {
                    *self.per_check.entry(guard.clone()).or_default().entry(check).or_default() += 1;
                }
                self.mismatched += i64::from(row.get("repo").is_some() || row.get("sha").is_some());
                if let (Some(at), Some(why)) = (at, row.get("why").and_then(Value::as_str).filter(|w| !w.is_empty())) {
                    self.whys.entry(guard.clone()).or_default().push((at.as_unix_f64(), why.to_owned()));
                }
                self.total += 1;
            }
            _ => {}
        }
    }

    fn unreadable(&self, ledger: &Path, days: i64, kind: &str) -> Value {
        let mut value = json!({"days": days, "ledger": ledger.display().to_string(), "unreadable": format!("unreadable: {kind}")});
        for key in [
            "total", "invalid", "rewrites", "cant_tell", "other_passes", "guards", "checks", "rungs",
            "bypasses", "declared", "outcomes", "command_shapes", "command_shapes_by_rung", "seat_hours",
        ] {
            value[key] = Value::Null;
        }
        value["expected_per_week"] = json!(self.expected_per_week);
        value["not_computed"] = not_computed(false);
        value
    }

    fn finish(&self, ledger: &Path) -> Value {
        let guards: Vec<Value> = order_maps(&self.guards)
            .into_iter()
            .map(|(guard, seats)| {
                let whys: Vec<Value> = self
                    .whys
                    .get(guard)
                    .map(|rows| {
                        let mut rows: Vec<&(f64, String)> = rows.iter().collect();
                        rows.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
                        let mut seen: Vec<String> = Vec::new();
                        for (_, raw) in rows {
                            if seen.len() >= self.why_shown as usize {
                                break;
                            }
                            if let Some(line) = crate::friction_record::why_text(raw, self.why_max_chars) {
                                if !seen.contains(&line) {
                                    seen.push(line);
                                }
                            }
                        }
                        seen.into_iter().map(Value::from).collect()
                    })
                    .unwrap_or_default();
                json!({
                    "guard": guard,
                    "refusals": sum(seats),
                    "whys": if self.whys.contains_key(guard) { Value::Array(whys) } else { Value::Null },
                    "seats": ranked(seats),
                    "checks": ranked(self.per_check.get(guard).unwrap_or(&BTreeMap::new())),
                })
            })
            .collect();
        let bypass_guards: Vec<Value> = order_maps(&self.by_guard)
            .into_iter()
            .map(|(guard, envs)| json!({"guard": guard, "skips": sum(envs), "envs": ranked(envs)}))
            .collect();
        let declared_gates: Vec<Value> = order_maps(&self.by_gate)
            .into_iter()
            .map(|(gate, reasons)| json!({"gate": gate, "passes": sum(reasons), "reasons": ranked(reasons)}))
            .collect();
        let rungs = Value::Object(
            self.per_rung
                .iter()
                .map(|(guard, seats)| {
                    let inner = seats.iter().map(|(seat, rungs)| (seat.clone(), ranked(rungs))).collect();
                    (guard.clone(), Value::Object(inner))
                })
                .collect(),
        );
        let mut value = json!({
            "days": self.days,
            "ledger": ledger.display().to_string(),
            "unreadable": Value::Null,
            "expected_per_week": self.expected_per_week,
            "total": self.total,
            "invalid": self.invalid,
            "rewrites": self.passes[0],
            "cant_tell": self.passes[1],
            "other_passes": self.passes[2],
            "guards": guards,
            "checks": Value::Object(self.per_check.iter().map(|(g, c)| (g.clone(), ranked(c))).collect()),
            "rungs": rungs,
            "bypasses": {
                "total": self.bypass_total,
                "mismatched": self.mismatched,
                "envs": ranked(&self.by_env),
                "guards": bypass_guards,
            },
            "declared": {"total": self.declared_total, "reasons": ranked(&self.by_declared), "gates": declared_gates},
            "outcomes": Value::Null,
            "command_shapes": Value::Null,
            "command_shapes_by_rung": Value::Null,
            "seat_hours": Value::Null,
        });
        let measured = self.shapes.keys().any(|s| s != "UNKNOWN:missing");
        if measured {
            value["command_shapes"] = ranked(&self.shapes);
            value["command_shapes_by_rung"] = Value::Object(self.shapes_by_rung.iter().map(|(r, counts)| (r.clone(), ranked(counts))).collect());
        }
        value["not_computed"] = not_computed(measured);
        value
    }
}

fn sum(d: &BTreeMap<String, i64>) -> i64 {
    d.values().sum()
}

fn ranked(d: &BTreeMap<String, i64>) -> Value {
    let mut rows: Vec<(&String, &i64)> = d.iter().collect();
    rows.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    Value::Object(rows.into_iter().map(|(k, n)| (k.clone(), json!(n))).collect())
}

/// The maps of maps a guard/bypass/declared list is built from, their totals descending.
fn order_maps(d: &BTreeMap<String, BTreeMap<String, i64>>) -> Vec<(&String, &BTreeMap<String, i64>)> {
    let mut rows: Vec<(&String, &BTreeMap<String, i64>)> = d.iter().collect();
    rows.sort_by(|a, b| sum(b.1).cmp(&sum(a.1)).then_with(|| a.0.cmp(b.0)));
    rows
}

fn token_or(v: Option<&Value>) -> String {
    match token_of(v) {
        s if s.is_empty() => "(unlabeled)".to_owned(),
        s => s,
    }
}

fn census_lines(result: &Value, days: i64, by_seat: bool, checks_shown: i64) -> Vec<String> {
    let plural = |n: i64, word: &str| format!("{n} {word}{}", if n == 1 { "" } else { "s" });
    let counts = |v: &Value| -> Vec<String> {
        // `ranked` already ordered `v` (count descending, then key); a `serde_json::Value::Object` is a BTreeMap and
        // lost that order, so the sort `ranked` used is re-applied here rather than trusting the map's own key order.
        let mut rows: Vec<(&String, i64)> =
            v.as_object().into_iter().flatten().map(|(k, n)| (k, n.as_i64().unwrap_or(0))).collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        rows.into_iter().map(|(k, n)| format!("{k} {n}")).collect()
    };
    let mut out = vec![format!(
        "fleet friction — {} in the last {}",
        plural(result["total"].as_i64().unwrap_or(0), "refusal"),
        plural(days, "day")
    )];
    for g in result["guards"].as_array().into_iter().flatten() {
        let guard = g["guard"].as_str().unwrap_or("");
        let mut line = format!("  {:5}  {guard}", g["refusals"].as_i64().unwrap_or(0));
        if by_seat {
            line.push_str(&format!("  [{}]", counts(&g["seats"]).join(", ")));
        }
        out.push(line);
        let per = counts(&g["checks"]);
        let only_self = per.len() <= 1
            && per.iter().all(|c| c.rsplit_once(' ').is_some_and(|(name, _)| name == guard || name == "(unlabeled)"));
        if checks_shown > 0 && !only_self {
            let more = per.len().saturating_sub(checks_shown as usize);
            let listed = per.iter().take(checks_shown as usize).cloned().collect::<Vec<_>>().join(", ");
            out.push(format!("         by check: {listed}{}", if more > 0 { format!(", +{more} more") } else { String::new() }));
        }
        for why in g["whys"].as_array().into_iter().flatten() {
            if let Some(w) = why.as_str() {
                out.push(format!("         - {w}"));
            }
        }
    }
    let bp = &result["bypasses"];
    if bp["total"].as_i64().unwrap_or(0) > 0 {
        out.push(format!("  bypasses (skipped rungs, not refusals): {}", bp["total"]));
        for g in bp["guards"].as_array().into_iter().flatten() {
            out.push(format!("  {:5}  {}  [{}]", g["skips"].as_i64().unwrap_or(0), g["guard"].as_str().unwrap_or(""), counts(&g["envs"]).join(", ")));
        }
    }
    if let Some(n) = bp["mismatched"].as_i64().filter(|n| *n > 0) {
        out.push(format!(
            "  ({n} row{} with skip provenance and no bypass: reason; the writer and this reader disagree)",
            if n == 1 { "" } else { "s" }
        ));
    }
    for (key, label) in [("rewrites", "rewrites"), ("cant_tell", "cant-tell passes"), ("other_passes", "other passes")] {
        if let Some(n) = result[key].as_i64().filter(|n| *n > 0) {
            out.push(format!("  {label} (not refusals): {n}"));
        }
    }
    if let Some(n) = result["declared"]["total"].as_i64().filter(|n| *n > 0) {
        out.push(format!("  declared passes (not refusals): {n}"));
        for g in result["declared"]["gates"].as_array().into_iter().flatten() {
            out.push(format!(
                "  {:5}  {}  [{}]",
                g["passes"].as_i64().unwrap_or(0),
                g["gate"].as_str().unwrap_or(""),
                counts(&g["reasons"]).join(", ")
            ));
        }
    }
    if let Some(n) = result["invalid"].as_i64().filter(|n| *n > 0) {
        out.push(format!("  ({n} ledger row{} not countable)", if n == 1 { "" } else { "s" }));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_map() -> BTreeMap<String, Value> {
        BTreeMap::new()
    }

    #[test]
    fn autopilot_status_distinguishes_no_pass_quiet_and_pre_upgrade_lines() {
        let root = std::env::temp_dir().join(format!("g5f-autopilot-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let state = root.join(".state");
        let path = state.join("friction-autopilot.json");
        let map = BTreeMap::from([("frictionpilot.pass_every_s".to_owned(), json!(123))]);
        let status = || serve(&root, &map, &["autopilot".into(), "--status".into()], 2_000.0).unwrap();
        let none = CliAnswer::out(0, vec![
            "friction autopilot: no resident pass has run yet and the state file carries none (every 123s)".into()
        ]);
        assert_eq!(status(), none);
        assert!(!state.exists(), "a status read must not initialize state");
        std::fs::create_dir(&state).unwrap();
        for raw in ["{", "[]", r#"{"v":2,"last_pass":1}"#, r#"{"v":1,"last_pass":"1"}"#, r#"{"v":1,"last_lines":["old"]}"#] {
            std::fs::write(&path, raw).unwrap();
            assert_eq!(status(), none, "{raw}");
        }
        let header = "friction autopilot: last resident pass 1970-01-01T00:15:00Z";
        let old = "(the stored pass's lines were not kept; this start has not run one yet)";
        for (raw, body) in [
            (r#"{"v":1,"last_pass":900}"#, old),
            (r#"{"v":1,"last_pass":900,"last_lines":"bad"}"#, old),
            (r#"{"v":1,"last_pass":900,"last_lines":[]}"#, "(a quiet pass)"),
            (r#"{"v":1,"last_pass":900,"last_lines":[null,"bad\nline",4]}"#, "(a quiet pass)"),
            (r#"{"v":1,"last_pass":900.95,"last_lines":[false,"kept","bad\nline"]}"#, "kept"),
        ] {
            std::fs::write(&path, raw).unwrap();
            assert_eq!(status(), CliAnswer::out(0, vec![header.into(), body.into()]), "{raw}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        }
        assert_eq!(std::fs::read_dir(&state).unwrap().count(), 1, "no lock or new ledger");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn autopilot_owner_then_sorted_unknown_then_status_before_any_pass_flag() {
        let root = std::env::temp_dir().join(format!("g5f-autopilot-flags-{}", std::process::id()));
        let call = |map: &BTreeMap<String, Value>, flags: &[&str]| {
            let mut args = vec!["autopilot".to_owned()];
            args.extend(flags.iter().map(|s| (*s).to_owned()));
            serve(&root, map, &args, 2_000.0).unwrap()
        };
        let bad = ["--zzz", "--status", "--aaa", "--tick"];
        let off = BTreeMap::from([("frictionpilot.enabled".to_owned(), json!(false))]);
        let disabled = call(&off, &bad);
        assert_eq!(disabled.rc, 3);
        assert!(disabled.lines.is_empty() && disabled.notes[0].contains("not composed"));
        let on = settings_map();
        for flags in [&bad[..], &["--aaa", "--dry-run"]] {
            let unknown = call(&on, flags);
            assert_eq!(unknown.rc, 2);
            assert!(unknown.lines.is_empty());
            assert_eq!(unknown.notes[0], "fleet friction autopilot: unknown argument '--aaa'");
            assert!(unknown.notes[1].contains("fleet friction autopilot"));
        }
        let mixed = call(&on, &["--tick", "--status", "--json", "--dry-run", "--status"]);
        assert_eq!(mixed, call(&on, &["--status"]));
        assert_eq!(mixed.rc, 0);
        assert!(mixed.lines[0].ends_with("(every 900s)"));
        assert!(!root.exists());
    }

    /// The window is `[now - days, now]`. `now = 0.0` is the shape a caller's failed clock read takes when it is handed
    /// down as `unwrap_or(0.0)`: every real row (near 1.7e9) falls outside the window, and the census prints as a
    /// measured zero. This arm FAILS on the pre-guard code — its failure message prints the answer it got, which is the
    /// empty census `total=0 rc=0` — and PASSES once `serve` refuses a `now` it cannot window by.
    #[test]
    fn a_clock_that_did_not_read_refuses_rather_than_printing_an_empty_census() {
        let root = std::env::temp_dir().join(format!("g5f-friction-clock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(root.join(".state/friction.jsonl"), r#"{"id":"x","ts":"2026-12-05T18:00:00Z","guard":"g","seat":"s","reason":"PreToolUse:Bash:r"}"#).unwrap();
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let refusal = match serve(&root, &settings_map(), &["--days".into(), "1".into(), "--json".into()], bad) {
                Err(refusal) => refusal,
                Ok(answer) => {
                    let doc: Value = answer.lines.first()
                        .and_then(|l| serde_json::from_str(l).ok())
                        .unwrap_or(Value::Null);
                    panic!(
                        "now={bad} answered instead of refusing: it printed an empty census total={} rc={} over a \
                         window no real row can fall in",
                        doc["total"], answer.rc
                    );
                }
            };
            assert_eq!(refusal.reason, CLOCK_UNAVAILABLE, "now={bad}: {refusal:?}");
            assert!(refusal.detail.as_deref().unwrap_or("").contains("nothing was measured"), "{refusal:?}");
        }
    }

    /// A real instant is not refused (the control for the arm above): the same ledger counts its one row.
    #[test]
    fn a_real_clock_still_answers_the_census() {
        let root = std::env::temp_dir().join(format!("g5f-friction-clock-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(root.join(".state/friction.jsonl"), r#"{"id":"x","ts":"2026-12-05T18:00:00Z","guard":"g","seat":"s","reason":"PreToolUse:Bash:r"}"#).unwrap();
        let answer = serve(&root, &settings_map(), &["--days".into(), "1".into(), "--json".into()], 1_796_504_400.0)
            .expect("a real instant answers");
        let doc: Value = serde_json::from_str(&answer.lines[0]).unwrap();
        assert_eq!(doc["total"], json!(1), "{doc}");
    }

    /// THE RED-FIRST TOOTH for the tip's own fix: a guard whose refusal answered for a check whose NAME is a prefix of another check name (`reach` / `reachcallers`, both live in this codebase and both emitting `Check: "reach"` from one arm and `"reachcallers"` from another).
    #[test]
    fn a_check_that_merely_starts_with_the_guard_name_still_prints_by_check() {
        let result = json!({
            "total": 1, "invalid": 0, "rewrites": 0, "cant_tell": 0, "other_passes": 0,
            "guards": [{
                "guard": "reach",
                "refusals": 1,
                "whys": Value::Null,
                "seats": {"seat-a": 1},
                "checks": {"reachcallers": 1}
            }],
            "bypasses": {"total": 0, "mismatched": 0, "envs": {}, "guards": []},
            "declared": {"total": 0, "reasons": {}, "gates": []}
        });
        let lines = census_lines(&result, 1, false, 8);
        let by_check = lines.iter().find(|l| l.trim_start().starts_with("by check:"));
        assert_eq!(by_check.map(String::as_str), Some("         by check: reachcallers 1"), "{lines:#?}");
    }

    #[test]
    fn read_generations_bounds_extreme_retain_days_without_overflow() {
        let base = std::env::temp_dir().join(format!("fleet-friction-retain-{}.jsonl", std::process::id()));
        let got_max = read_generations(&base, i64::MAX, 1_796_504_400.0, i64::MAX);
        assert_eq!(got_max, vec![base.clone()]);
        let got_min = read_generations(&base, 7, 1_796_504_400.0, i64::MIN);
        assert_eq!(got_min, vec![base]);
    }

    #[test]
    fn a_check_equal_to_the_guard_name_is_suppressed() {
        let result = json!({
            "total": 1, "invalid": 0, "rewrites": 0, "cant_tell": 0, "other_passes": 0,
            "guards": [{"guard": "reach", "refusals": 1, "whys": Value::Null, "seats": {"seat-a": 1}, "checks": {"reach": 1}}],
            "bypasses": {"total": 0, "mismatched": 0, "envs": {}, "guards": []},
            "declared": {"total": 0, "reasons": {}, "gates": []}
        });
        let lines = census_lines(&result, 1, false, 8);
        assert!(!lines.iter().any(|l| l.trim_start().starts_with("by check:")), "{lines:#?}");
    }

    #[test]
    fn an_unreadable_ledger_answers_rc_1_and_a_note_not_an_empty_census() {
        let root = std::env::temp_dir().join(format!("g5f-friction-unreadable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state/friction.jsonl")).unwrap();
        let text = serve(&root, &settings_map(), &["--days".into(), "1".into()], 1_796_504_400.0).unwrap();
        assert_eq!(text.rc, 1, "{text:?}");
        assert!(text.lines.is_empty(), "a text caller gets no stdout line: {text:?}");
        assert!(
            text.notes.iter().any(|n| n.contains("UNREADABLE") && n.contains("NOT zero refusals")),
            "{text:?}"
        );
        let json = serve(&root, &settings_map(), &["--days".into(), "1".into(), "--json".into()], 1_796_504_400.0).unwrap();
        assert_eq!(json.rc, 1, "{json:?}");
        let doc: Value = serde_json::from_str(&json.lines[0]).unwrap();
        assert_eq!(doc["total"], Value::Null, "an unreadable ledger is null, never 0: {doc}");
        assert!(doc["unreadable"].as_str().unwrap_or("").starts_with("unreadable: "), "{doc}");
    }

    #[test]
    fn the_report_alias_answers_the_census_exactly_as_the_bare_verb() {
        let root = std::env::temp_dir().join(format!("g5f-friction-report-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(root.join(".state/friction.jsonl"), r#"{"id":"x","ts":"2026-12-05T18:00:00Z","guard":"g","seat":"s","reason":"PreToolUse:Bash:r"}"#).unwrap();
        let bare = serve(&root, &settings_map(), &["--days".into(), "1".into(), "--json".into()], 1_796_504_400.0).unwrap();
        let alias = serve(&root, &settings_map(), &["report".into(), "--days".into(), "1".into(), "--json".into()], 1_796_504_400.0).unwrap();
        assert_eq!(alias.lines, bare.lines, "report is an alias for the bare verb");
        assert_eq!(alias.rc, bare.rc);
    }

    #[test]
    fn a_mismatched_row_prints_its_line_even_with_no_bypasses() {
        let result = json!({
            "total": 1, "invalid": 0, "rewrites": 0, "cant_tell": 0, "other_passes": 0,
            "guards": [{"guard": "g", "refusals": 1, "whys": Value::Null, "seats": {"s": 1}, "checks": {"r": 1}}],
            "bypasses": {"total": 0, "mismatched": 1, "envs": {}, "guards": []},
            "declared": {"total": 0, "reasons": {}, "gates": []}
        });
        let lines = census_lines(&result, 1, false, 8);
        assert!(
            lines.iter().any(|l| l.contains("1 row with skip provenance and no bypass: reason")),
            "{lines:#?}"
        );
    }

    #[test]
    fn friction_verbs_stream_ledger_over_64_mib() {
        use std::io::{Seek as _, SeekFrom, Write as _};
        let root = std::env::temp_dir().join(format!("g5f-friction-over64m-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let path = root.join(".state/friction.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        f.set_len(64 << 20).unwrap();
        f.seek(SeekFrom::End(0)).unwrap();
        let refusal = json!({"id": "r1", "ts": "2026-12-05T18:00:00Z", "guard": "g", "seat": "s", "reason": "PreToolUse:Bash:r"});
        let brk = json!({"id": "b1", "kind": "break", "ref": "ep1", "ts": "2026-12-05T18:00:00Z"});
        writeln!(f, "\n{refusal}").unwrap();
        writeln!(f, "{brk}").unwrap();
        drop(f);
        let now = 1_796_504_400.0;
        let census = serve(&root, &settings_map(), &["--days".into(), "1".into(), "--json".into()], now).unwrap();
        let breaks = serve(&root, &settings_map(), &["breaks".into(), "--weeks".into(), "1".into(), "--json".into()], now).unwrap();
        let cost = serve(&root, &settings_map(), &["cost".into(), "--days".into(), "1".into(), "--json".into()], now).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(census.rc, 0, "{census:?}");
        let cdoc: Value = serde_json::from_str(&census.lines[0]).unwrap();
        assert_eq!(cdoc["total"], json!(1), "{cdoc}");
        assert_eq!(breaks.rc, 0, "{breaks:?}");
        let bdoc: Value = serde_json::from_str(&breaks.lines[0]).unwrap();
        assert_eq!(bdoc["unreadable"], Value::Null, "{bdoc}");
        assert_eq!(cost.rc, 0, "{cost:?}");
        let kdoc: Value = serde_json::from_str(&cost.lines[0]).unwrap();
        assert_eq!(kdoc["sources"]["refusals"]["status"], json!("observed"), "{kdoc}");
        assert_eq!(kdoc["rankings"]["refusals"][0]["observed_events"], json!(1), "{kdoc}");
    }
}
