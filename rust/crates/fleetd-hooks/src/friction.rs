//! `fleet friction` (gen3 `fleetd/frictionloop.py` `serve` and `census`): the refusal census over the friction ledger.
//!
//! This is the BARE verb — `fleet friction [--days N] [--seat] [--json]` — and the census keys that answer honestly from
//! the rows this fleet's ledger already holds (`crate::settle::friction`, gen3's `friction._record` grammar: `id`, `ts`,
//! `guard`, `seat`, `session`, `reason`, `kind`, `facts`, `caught`).
//!
//! Every top-level key gen3's `--json` answers is present, so a reader's shape is stable, and the ones this reader does
//! not compute are `null` AND named in `not_computed` with why. That distinction is the point: an empty list that means
//! "not computed" and an empty list that means "measured none" must never be the same bytes. In particular
//!
//!   - `outcomes` needs gen3's `calibrate` labels join (`calibrate.state_dir`'s `labels.jsonl`, gen3
//!     `frictionloop.py:2395`), which no gen5 reader builds yet;
//!   - `command_shapes` / `command_shapes_by_rung` read a row's `facts.shape`; gen5's writer emits no shape fact, so a
//!     census of it would print the WRITER's gap as a measurement (`UNKNOWN:missing` for every row);
//!   - `seat_hours` carries Python `round(x, 2|3)` of a float quotient (ties-to-even on the binary value); there is no
//!     exact port here, and a half-up format would diverge on a real quotient (1 refusal in 8 active hours is 0.125);
//!   - `guards[].whys` answers `null` only for a guard no refusal row carried a `why` for: gen3's `census`
//!     (frictionloop.py:1123) folds each guard's own `why` lines — distinct, newest first, at most
//!     `friction.why_shown` of them — screening each through gen3's `whyscreen.why_text`, which this crate ports as
//!     [`crate::friction_record::why_text`] (an absolute host path must not leave this machine in a census).
//!
//! `expected_per_week` is the one top-level key gen5's bare census answers that gen3's bare census does not: gen3
//! carries the expected-break rate in its `breaks` report only (`breaks_report`'s `expected_per_week`,
//! `fleetd/frictionloop.py:2915`), and `fleet friction breaks` is built below — it reports the same comparator.
//! The bare census still names it, in the same posture gen3 encodes: a REPORTED COMPARATOR, never an error budget
//! (fleet/276 move 2: move fast, notice quickly, fix immediately — a week over the rate is a fact on the board, not a
//! threshold anything enforces). The text census is unchanged; the rate never pages.
//!
//! `record` is the git hooks' counter, crate::friction_record (the duty routes it before this census). `cost`
//! (`fleet friction cost`, gen3 `frictionloop.cost_report`) is answered below — it reads `friction.cost_top` to
//! width each ranking. `breaks` (gen3 `breaks_report`) and `receipt-mark` (gen3 `serve`'s MARK constant) are also
//! answered below. `dial` (`friction/dial.rs`) reads/writes the authored registry's `host.friction_dial` under the
//! shared registry lock. `outcome` (`friction/outcome.rs`) checks a closed cause against the resident Follow fold.
//! `autopilot` (`friction/autopilot.rs` + `autopilot_status`) reads the saved pass on `--status` or runs one pass.

mod autopilot;
mod dial;
mod outcome;

pub use autopilot::{FrictionSeams, NativeTaskOp, RoomPoster};
pub use dial::read_dial;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use fleetd_infra::duty::{CliAnswer, Refusal};
use fleetd_infra::pyjson::dumps_value;
use fleetd_infra::time::{civil_from_days, days_from_civil, epoch_ts_f64, UtcTimestamp};
use serde_json::{json, Value};

/// gen3 `frictionloop.WINDOW_DAYS`.
const WINDOW_DAYS: i64 = 7;
/// gen3 `friction.RETAIN_DAYS_DEFAULT` (`friction.retain_days`).
const RETAIN_DAYS_DEFAULT: i64 = 29;
/// gen3 `friction.BYPASS_PREFIX_DEFAULT` (`friction.bypass_prefix`).
const BYPASS_PREFIX_DEFAULT: &str = "bypass:";
/// gen3 `friction.NON_REFUSAL_KINDS`: the row kinds the refusal fold skips by kind.
const NON_REFUSAL_KINDS: [&str; 7] = ["outcome", "rewrite", "slowed", "declared-unfit", "break", "notice", "fix"];
/// gen3 `friction.DECLARED`.
const DECLARED: &str = "declared-unfit";
/// gen3 `friction.checks_shown`'s default.
const CHECKS_SHOWN_DEFAULT: i64 = 8;
/// gen3 `friction.why_shown`'s default: how many of a guard's own `why` lines the census prints.
const WHY_SHOWN_DEFAULT: i64 = 3;
/// gen3 `friction.why_max_chars`'s default — the same default `crate::friction_record` screens a row's `why` with.
const WHY_MAX_CHARS_DEFAULT: i64 = 240;
/// gen3 `friction.cost_top`'s default (`frictionloop.cost_report`: `top = _setting_or(setting, "friction.cost_top", 15)`):
/// the default number of rows in each `fleet friction cost` ranking when `--top` is not given.
const COST_TOP_DEFAULT: i64 = 15;
/// gen3 `frictionloop.breaks_report`'s fallback (`fleetd/frictionloop.py:2913`, fleet/276 move 2): the expected
/// reversible-break rate the breaks report prints beside each week's count. 0 is a valid rate (the shipped catalog's
/// min: "no breaks expected"), so this key does NOT read through `int`'s positive filter.
const BREAKS_EXPECTED_PER_WEEK_DEFAULT: i64 = 5;
/// gen3 `breaks_report`'s `weeks` fallback (`fleetd/frictionloop.py:2910`): the breaks report windows this many ISO
/// weeks back when `friction.breaks_weeks` is absent.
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
    ("command_shapes", "reads facts.shape; the hook writer emits no shape fact yet, so a census prints its gap as a measurement"),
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
    /// gen3 `breaks_report`'s `weeks` (`fleetd/frictionloop.py:2910`): `friction.breaks_weeks`, how many ISO weeks
    /// back the breaks report windows. gen3 reads it `ledger._setting("friction.breaks_weeks", 4)` and refuses a
    /// value that is not a positive whole number; an absent key reads 4.
    pub breaks_weeks: i64,
    /// gen3 `breaks_report`'s `expected` (`fleetd/frictionloop.py:2913`): `friction.breaks_expected_per_week`, the
    /// REPORTED COMPARATOR the `fleet friction breaks` report carries beside each week's count (`expected_per_week`).
    /// Never an error budget: the owner's posture is move fast, notice quickly, fix immediately, so a week over the
    /// rate is a fact on the board, not a threshold anything enforces (fleet/276 move 2). The bare census reports it
    /// under gen3's own key `expected_per_week`, and `breaks_serve` carries it as each week's comparator.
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
            // gen3 reads it at `fleetd/frictionloop.py:2910` (`breaks_report`): an absent key reads 4, a positive
            // whole number is the window, anything else is refused by the verb (not here — the reader carries it).
            breaks_weeks: map.get("friction.breaks_weeks").map_or(BREAKS_WEEKS_DEFAULT, |v| v.as_i64().unwrap_or(0)),
            // gen3 reads it at `fleetd/frictionloop.py:2913` (`breaks_report`): an absent key reads its catalog
            // default (5), a present whole rate ≥ 0 is the report's comparator, and no map without the key is ever
            // refused. The bare census and `breaks_serve` both carry it.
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
    // The window is `[now - days, now]`; a `now` that is not a real instant (a caller's failed clock read handed down as
    // 0.0) puts every row outside the window and would print the empty census as a measured zero. This reader cannot
    // measure without a clock, so refusing IS the port of gen3: its `report(days, now=None)` calls `time.time()` itself
    // and never accepts an invented instant, and its own `--days` window is the same subtraction.
    if !now.is_finite() || now <= 0.0 {
        return Err(Refusal::with(
            CLOCK_UNAVAILABLE,
            format!("fleet friction: the clock this read windows by did not read (now={now}); nothing was measured"),
        ));
    }
    // gen3 dispatches dial, breaks, and cost before the frictionpilot.enabled owner check and before `report`.
    let verb = args.first().map(String::as_str);
    if verb == Some("dial") {
        return dial::serve(global_dir, state_root, map, &args[1..], seat, now);
    }
    if verb == Some("breaks") {
        return breaks_serve(global_dir, map, &args[1..], now);
    }
    // compose.py:449,519; frictionloop.py:2764. Outcome additionally needs this root's native task fold.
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
        // gen3 frictionloop.py:3518: the first unknown in sorted order wins, then status beats every pass flag.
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
    // gen3 `fleet friction cost` (`frictionloop._serve_cost` → `cost_report`, frictionloop.py:3229): the read-only
    // ranking of retained refusal events, each ranking width `friction.cost_top` (default 15) unless `--top`/`--all`.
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
        // gen3's fold skips a generation that is not there and counts what it finds; only a ledger it cannot READ is
        // unreadable, and the answer then says so instead of printing a confident zero.
        let Ok(bytes) = fleetd_infra::fs::read_regular(&file) else {
            if file.exists() {
                return Ok(unreadable_answer(&census, &ledger, days, want_json));
            }
            continue;
        };
        for line in String::from_utf8_lossy(&bytes).lines() {
            if let Ok(row) = fleetd_infra::json::decode::<Value>(line.as_bytes()) {
                census.row(&row);
            }
        }
    }
    let value = census.finish(&ledger);
    if want_json {
        return Ok(json_answer(&value));
    }
    Ok(CliAnswer::out(0, census_lines(&value, days, by_seat, settings.checks_shown)))
}

/// gen3 `frictionloop.py:3243` (`cost_report`): `top = _setting_or(setting, "friction.cost_top", 15) if top is None
/// else top`. An absent key reads its catalog default; a present value that is not a positive whole number is
/// refused (gen3's `ValueError("days and top must be positive whole numbers")`, :3244); a settings map that does
/// not carry the key never errors.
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

/// gen3 frictionloop.py:1529,2653,3523: the snapshot that seeds `owner.last` on restart, not a live producer.
/// `load_state` uses the same empty default for an absent, unreadable, malformed or other-version file.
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

/// gen3 `frictionloop.MARK` (`fleetd/frictionloop.py:1288`): the autopilot receipt's mark constant. `receipt-mark`
/// answers it verbatim — no ledger, no write — so the resident that emits a receipt and the reader that
/// matches one agree on the one prefix.
const MARK: &str = "[fleet/friction-autopilot:";

/// gen3 `fleet friction receipt-mark [--json]` (`frictionloop.serve`, frictionloop.py:2767-2770): the autopilot
/// receipt's MARK constant. The tail must be empty or `["--json"]`; anything else answers the verb's own usage, rc 2.
/// Bare answers `[MARK]` rc 0; `--json` answers `json.dumps({"mark": MARK})` rc 0. No ledger, no write.
fn receipt_mark_serve(args: &[String]) -> Result<CliAnswer, Refusal> {
    match args {
        [] => Ok(CliAnswer::out(0, vec![MARK.to_owned()])),
        [one] if one == "--json" => Ok(json_answer(&json!({"mark": MARK}))),
        _ => Ok(refused("usage: fleet friction receipt-mark [--json]")),
    }
}

/// gen3 `frictionloop._iso_week` (`fleetd/frictionloop.py:2866`): `("YYYY-Www", Monday's epoch)` for the ISO week
/// `at` falls in. Python's `date.isocalendar()` maps exactly onto the proleptic Gregorian day count gen5's
/// `days_from_civil`/`civil_from_days` carry: `iso.weekday` (Mon=0..Sun=6) is `(day + 3).rem_euclid(7)`, the Monday
/// of the week is `day - weekday`, and the ISO year is the year of that week's Thursday (monday + 3).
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

/// gen3 `frictionloop._median` (`fleetd/frictionloop.py:2876`): the median of `values`, or `None` — an unmeasured
/// latency is UNKNOWN, never 0. Even counts average the two middle values (Python `statistics.median`).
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

/// gen3 `frictionloop._say_hours` (`fleetd/frictionloop.py:3006`): a latency as `UNKNOWN` or `%.1fh`/`%.1fd`.
fn say_hours(seconds: Option<f64>) -> String {
    match seconds {
        None => "UNKNOWN".to_owned(),
        Some(s) if s >= 172_800.0 => format!("{:.1}d", s / 86_400.0),
        Some(s) => format!("{:.1}h", s / 3600.0),
    }
}

/// gen3 `fleet friction breaks [--weeks N] [--json]` (`frictionloop._serve_breaks` over `breaks_report`,
/// frictionloop.py:3013/2884): reversible breaks per ISO week over a `friction.breaks_weeks`-deep window, beside the
/// set expected rate. ONE episode fold: each break/notice/fix event lands once in its episode (`ref`), a break keys
/// on its `ref` (or its own `id` when it carries none), the earliest ts wins, and a second notice/fix measures
/// nothing the first did not. `expected_per_week` is a REPORTED COMPARATOR, never an error budget. Every week of the
/// window prints, empty ones too; a week the ledger no longer holds is UNKNOWN (`coverage: none`), never zero.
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
            // gen3 `_serve_breaks` (frictionloop.py:3019-3027): a `--weeks` that is absent, non-numeric or ≤ 0 is the
            // verb's own usage, rc 2 — including the bare `--weeks` with no value left to read.
            "--weeks" => match rest.first().and_then(|v| v.trim().parse::<i64>().ok()).filter(|n| *n > 0) {
                Some(n) => {
                    weeks = Some(n);
                    rest = &rest[1..];
                }
                None => return Ok(CliAnswer { lines: Vec::new(), notes: vec![BREAKS_USAGE.to_owned()], rc: 2 }),
            },
            // gen3 answers any other tail with the usage line alone, rc 2 (frictionloop.py:3028-3029).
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
    // Bound the walk to gen3 datetime's years 1..9999 before multiplying weeks by seven in integer arithmetic.
    if [since, now].iter().any(|at| UtcTimestamp::from_unix_parts(at.floor() as i64, 0).is_none()) {
        return Ok(refused(BREAKS_USAGE));
    }
    let ledger = global_dir.join(".state").join("friction.jsonl");

    // THE EPISODE FOLD + retained-since. gen3 `breaks_report` (:2923-2954): each break/notice/fix row folds once.
    let mut episodes: BTreeMap<String, Episode> = BTreeMap::new();
    let mut unmatched_notice = 0_i64;
    let mut unmatched_fix = 0_i64;
    let mut retained: Option<f64> = None;
    let window_end = epoch_ts_f64(now);
    for file in read_generations(&ledger, weeks * 7, now, settings.retain_days) {
        let bytes = match fleetd_infra::fs::read_regular(&file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            // gen3 ledger.read drops ALL generations on a read error. Only absence is an empty input.
            Err(e) => {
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
        };
        for row in committed_rows(&bytes) {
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
                continue;
            }
            let Some(at) = at else {
                continue;
            };
            if kind == "break" {
                let key = token_of(row.get("ref"));
                let key = if key.is_empty() { token_of(row.get("id")) } else { key };
                let key = if key.is_empty() { "?".to_owned() } else { key };
                let ep = episodes.entry(key).or_insert_with(|| Episode { at, notice_at: None, fix_at: None });
                ep.at = ep.at.min(at);
                continue;
            }
            let ref_ = token_of(row.get("ref"));
            match episodes.get_mut(&ref_) {
                Some(ep) if !ref_.is_empty() => {
                    // gen3 setdefault: only the break itself is minimized; attachments win in file order.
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
        }
    }

    // The window's weeks, each with its fold. gen3 (:2956-2971): only an episode inside `[since, now]` counts.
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

    // EVERY WEEK OF THE WINDOW SHOWS, empty ones too (gen3 :2972-2998). Walk Monday by Monday from the window's
    // start's Monday, to `now`, printing each week's fold beside its coverage.
    let start_day = (since / 86_400.0).floor() as i64;
    let (sy, sm, sd) = civil_from_days(start_day);
    let start_weekday = (days_from_civil(sy, sm, sd) + 3).rem_euclid(7);
    // `monday` is a DAY number throughout (gen3 walks `date` objects: `monday += timedelta(days=7)`); it is only
    // scaled to seconds where gen3 scales to seconds (`timegm(monday)`).
    let mut monday = start_day - start_weekday; // the Monday of the window's first day
    let mut by_week_rows: Vec<Value> = Vec::new();
    while monday * 86_400 <= (now as i64) {
        let (wkey, monday_epoch) = iso_week(monday as f64 * 86_400.0);
        let w = by_week.get(&wkey).cloned().unwrap_or_default();
        let begin = since.max(monday_epoch as f64);
        let end = if begin > now { begin } else { now.min(monday_epoch as f64 + 7.0 * 86_400.0) };
        // COVERAGE (gen3 :2988): `none` when the ledger holds nothing from this week, `partial` when the oldest
        // retained row falls inside it (counts a lower bound), else `full`.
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
        monday += 7; // a DAY number: gen3 advances `timedelta(days=7)`, not 7*86400 seconds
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

/// gen3 `fleet friction cost [--days N] [--top N|--all] [--json]` (`frictionloop._serve_cost` over `cost_report`,
/// frictionloop.py:3381): read-only refusal-event counts over the retained window, each ranking cut to `top` rows
/// (gen3 `rankings[source] = output if everything else output[:top]`, :3372) — `top` is `--top` when given, else
/// the `friction.cost_top` setting (default 15), and `--top`/`--all` change only the view. gen3's deliveries source
/// (the inject fire ledger) and the metadata inventory are unported here: their keys answer null, named in
/// `not_computed`, never a measured zero. `--project` is unported with them and refuses as an unknown argument.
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
    let days = days.unwrap_or(WINDOW_DAYS);
    let top = match top {
        Some(n) => n,
        None => cost_top_of(map)?,
    };
    let since = now - days as f64 * 86_400.0;
    let ledger = global_dir.join(".state").join("friction.jsonl");
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut invalid = 0_i64;
    let mut unreadable = false;
    for file in read_generations(&ledger, days, now, settings.retain_days) {
        // gen3's fold skips a generation that is not there; only one it cannot READ is unreadable, and the answer
        // then says so (status UNKNOWN, rc 1) instead of printing a confident zero.
        let Ok(bytes) = fleetd_infra::fs::read_regular(&file) else {
            if file.exists() {
                unreadable = true;
                break;
            }
            continue;
        };
        for line in String::from_utf8_lossy(&bytes).lines() {
            let Ok(row) = fleetd_infra::json::decode::<Value>(line.as_bytes()) else {
                continue;
            };
            // gen3 `cost_report`'s refusals branch (:3317): only a non-refusal KIND is skipped, a row without a
            // readable stamp is invalid, every row is windowed by its own time, and one event is counted per cause key.
            if row.get("kind").and_then(Value::as_str).is_some_and(|k| NON_REFUSAL_KINDS.contains(&k)) {
                continue;
            }
            let at = row
                .get("ts")
                .and_then(Value::as_str)
                .and_then(UtcTimestamp::parse_iso_utc)
                .map(UtcTimestamp::as_unix_f64);
            let Some(at) = at else {
                invalid += 1;
                continue;
            };
            if !(since <= at && at <= now) || excluded(&row, &settings.exclude_project_prefixes) {
                continue;
            }
            let key = format!("{}|{}", token_of(row.get("guard")), token_or(row.get("reason")));
            *counts.entry(key).or_default() += 1;
        }
    }
    let mut ranked_rows: Vec<(String, i64)> = if unreadable { Vec::new() } else { counts.into_iter().collect() };
    // gen3's ranking order (:3363): counts descending, then the key.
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
    let status = if unreadable { "UNKNOWN" } else { "observed" };
    let (start, end) = (epoch_ts_f64(since), epoch_ts_f64(now));
    let mut value = json!({
        "days": days,
        "top": top,
        "window_start": start,
        "window_end": end,
        "rankings": {"refusals": entries},
        "sources": {"refusals": {"status": status, "invalid_rows": invalid}},
        "unreadable": if unreadable { json!("unreadable: OSError") } else { Value::Null },
    });
    value["not_computed"] = json!([
        {"key": "rankings.deliveries", "why": "needs the injection fire ledger reader; not yet computed here"},
        {"key": "inventory", "why": "metadata rule inventory is not yet computed here; no measured zero"},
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

/// gen3 `serve`'s unreadable branch: `--json` answers the null-filled shape on stdout with rc 1; the TEXT caller gets no
/// stdout line and one stderr note saying this is NOT zero refusals, rc 1. A JSON line on a text caller's stdout, or
/// rc 0 on either, would let an unreadable ledger read as a clean empty census.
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

fn not_computed() -> Value {
    Value::Array(NOT_COMPUTED.iter().map(|(key, why)| json!({"key": key, "why": why})).collect())
}

/// gen3 `refused(text)`: the text on stderr, one note per line, exit 2.
fn refused(text: &str) -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: text.split('\n').map(str::to_owned).collect(), rc: 2 }
}

/// gen3 `json.dumps(result, sort_keys=True)`: compact, one line, keys sorted.
fn json_answer(value: &Value) -> CliAnswer {
    CliAnswer::out(0, vec![dumps_value(value, None, true)])
}

/// gen3 hooks/friction.py:_scan only commits newline-terminated records, even at a snapshot boundary.
fn committed_rows(bytes: &[u8]) -> impl Iterator<Item = Value> + '_ {
    bytes.split_inclusive(|&b| b == b'\n')
        .take_while(|line| line.ends_with(b"\n"))
        .filter_map(|line| fleetd_infra::json::decode::<Value>(line).ok())
}

/// Upper bound on `friction.retain_days` scanned per census so a malformed setting cannot trigger billions of `stat()` calls.
const MAX_RETAIN_DAYS: i64 = 3650;

/// gen3 `friction.generations(spanning=True)`: the ledger files the window covers — the pre-day `.1`, the dated days,
/// the live file — clamped to the retention, so a read costs the window's bytes. A generation is named for the day it
/// BEGAN, not every day it holds, so the newest one that began before the window's first day may hold that day's rows
/// and is read too; without that a window opening inside a multi-day generation silently under-counts.
fn read_generations(base: &Path, days: i64, now: f64, retain_days: i64) -> Vec<PathBuf> {
    ledger_generations(base, Some(days), now, retain_days)
}

/// No window (outcome) includes the whole retention and the pre-day file regardless of mtime.
fn ledger_generations(base: &Path, days: Option<i64>, now: f64, retain_days: i64) -> Vec<PathBuf> {
    let retain = retain_days.clamp(0, MAX_RETAIN_DAYS);
    let today = (now / 86_400.0).floor() as i64;
    let oldest = today.saturating_sub(retain);
    let start = days.map_or(oldest, |n| (((now - n as f64 * 86_400.0) / 86_400.0).floor() as i64).clamp(oldest, today));
    let generation = |at: i64| {
        let (y, m, d) = civil_from_days(at);
        PathBuf::from(format!("{}.{:04}-{:02}-{:02}", base.display(), y, m, d))
    };
    let legacy = PathBuf::from(format!("{}.1", base.display()));
    // Gen3 hooks/friction.py:253-258: a stale pre-day file must not turn UNKNOWN weeks into covered zeros.
    use std::os::unix::fs::MetadataExt;
    let mut out = Vec::new();
    if legacy.metadata().is_ok_and(|m| days.is_none() || m.mtime().div_euclid(86_400) >= start) {
        out.push(legacy);
    }
    if !generation(start).exists() {
        out.extend((oldest..start).rev().map(generation).find(|name| name.exists()));
    }
    out.extend((start..=today).map(generation).filter(|name| name.exists()));
    out.push(base.to_path_buf());
    out
}

/// gen3 `friction._row_excluder`: a row is excluded when the project its own stamp names starts with an excluded prefix.
/// A row with no project stamp (every row gen5's writer makes) is never excluded — an UNKNOWN stamp counts.
fn excluded(row: &Value, prefixes: &[String]) -> bool {
    row.get("project")
        .and_then(Value::as_str)
        .is_some_and(|n| prefixes.iter().any(|p| n.starts_with(p.as_str())))
}

/// gen3 `friction.category`: what a row is, by its kind and its reason's prefix.
fn category(row: &Value, prefix: &str) -> Option<&'static str> {
    let kind = row.get("kind").and_then(Value::as_str);
    if kind == Some(DECLARED) {
        return Some("declared");
    }
    if kind == Some("rewrite") {
        return Some("rewrite");
    }
    if kind.is_some_and(|k| NON_REFUSAL_KINDS.contains(&k)) {
        return None;
    }
    let reason = row.get("reason").and_then(Value::as_str).filter(|r| crate::settle::friction::token(r));
    match reason.and_then(|r| r.strip_prefix(prefix)).filter(|_| !prefix.is_empty()) {
        Some(t) if t.starts_with("cant-tell.") => Some("cant_tell"),
        Some(t) if t.starts_with("rewrite.") => Some("rewrite"),
        Some(t) if is_env_token(t) => Some("bypass"),
        Some(_) => Some("other_pass"),
        None => Some("refusal"),
    }
}

/// gen3 `re.fullmatch(r"[A-Z][A-Z0-9_]*", reason)`: an environment variable's spelling.
fn is_env_token(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_uppercase())
        && text.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// gen3 `_rung_of`: the rung a reason names (its last `:` segment), or `(unlabeled)`.
fn rung_of(reason: Option<&str>) -> String {
    reason
        .filter(|r| crate::settle::friction::token(r))
        .and_then(|r| r.rsplit_once(':'))
        .map_or("(unlabeled)", |(_, last)| last)
        .to_owned()
}

/// gen3 `_checks_of`: the checks a refusal answered for (`facts.checks`, dot-joined), else the one rung it names.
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

/// gen3 `_label`: the row's seat, its caller as `(unit N)`, or `(no seat)`.
fn label(row: &Value) -> String {
    let token = |key: &str| row.get(key).and_then(Value::as_str).filter(|s| crate::settle::friction::token(s));
    match (token("seat"), token("caller")) {
        (Some(seat), _) => seat.to_owned(),
        (None, Some(caller)) => format!("(unit {caller})"),
        (None, None) => "(no seat)".to_owned(),
    }
}

/// The fold gen3's `plan_census`/`finish_census` build, minus the five named gaps.
#[derive(Default)]
struct Census {
    days: i64,
    prefix: String,
    /// gen3 `breaks_report`'s `expected` (`fleetd/frictionloop.py:2913`), reported as `expected_per_week`: the rate
    /// `friction.breaks_expected_per_week` holds. `Census::new` always sets it from the settings, so the `Default` 0
    /// is never answered.
    expected_per_week: i64,
    excluded: Vec<String>,
    invalid: i64,
    total: i64,
    passes: [i64; 3],
    guards: BTreeMap<String, BTreeMap<String, i64>>,
    per_rung: BTreeMap<String, BTreeMap<String, BTreeMap<String, i64>>>,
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
    /// gen3 `census`'s `whys` fold samples: per guard, each counted refusal row's `why` with its instant, so
    /// `finish` can order them newest first, screen them and cap them at `friction.why_shown`.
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

    /// One ledger row, counted only inside the window (gen3 `plan_census`'s per-hour fold windows every row by its own
    /// time, so a generation file that also holds rows outside the window contributes only what it should). A row with
    /// no guard or no readable `ts` cannot be counted and is `invalid` (a declared pass needs neither).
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
                *self.per_rung.entry(guard.clone()).or_default().entry(seat).or_default().entry(rung).or_default() += 1;
                for check in checks_of(row, &guard) {
                    *self.per_check.entry(guard.clone()).or_default().entry(check).or_default() += 1;
                }
                self.mismatched += i64::from(row.get("repo").is_some() || row.get("sha").is_some());
                // gen3 `census` samples every counted refusal's `why` (an empty string is no why); the screen, the
                // newest-first order and the `friction.why_shown` cap are `finish`'s, as in gen3.
                if let (Some(at), Some(why)) = (at, row.get("why").and_then(Value::as_str).filter(|w| !w.is_empty())) {
                    self.whys.entry(guard.clone()).or_default().push((at.as_unix_f64(), why.to_owned()));
                }
                self.total += 1;
            }
            _ => {}
        }
    }

    /// gen3 `_unreadable_report`: the shape, with the counts null rather than a confident zero.
    fn unreadable(&self, ledger: &Path, days: i64, kind: &str) -> Value {
        let mut value = json!({"days": days, "ledger": ledger.display().to_string(), "unreadable": format!("unreadable: {kind}")});
        for key in [
            "total", "invalid", "rewrites", "cant_tell", "other_passes", "guards", "checks", "rungs",
            "bypasses", "declared", "outcomes", "command_shapes", "command_shapes_by_rung", "seat_hours",
        ] {
            value[key] = Value::Null;
        }
        // The comparator is REPORTED even when the ledger is unreadable — gen3's `breaks_report` answers the
        // unreadable case with `expected_per_week` set and the counts null (frictionloop.py:2915), never a confident
        // rate of its own.
        value["expected_per_week"] = json!(self.expected_per_week);
        value["not_computed"] = not_computed();
        value
    }

    /// gen3 `finish_census`'s dict, with the unported keys null and `guards[].whys` the fold below.
    fn finish(&self, ledger: &Path) -> Value {
        let guards: Vec<Value> = order_maps(&self.guards)
            .into_iter()
            .map(|(guard, seats)| {
                // gen3 `census` (frictionloop.py:1123): a guard's own `why` lines, newest first, distinct, screened
                // through `crate::friction_record::why_text`, at most `friction.why_shown` of them. A guard no
                // refusal row carried a `why` for keeps the honest `null` the parity contract names.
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
        value["not_computed"] = not_computed();
        value
    }
}

fn sum(d: &BTreeMap<String, i64>) -> i64 {
    d.values().sum()
}

/// One ranked map: counts descending, then the key, which is gen3's sorted order.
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

fn token_of(v: Option<&Value>) -> String {
    match v.and_then(Value::as_str).filter(|s| crate::settle::friction::token(s)) {
        Some(s) => s.to_owned(),
        None => String::new(),
    }
}

fn token_or(v: Option<&Value>) -> String {
    match token_of(v) {
        s if s.is_empty() => "(unlabeled)".to_owned(),
        s => s,
    }
}

/// gen3 `census_lines`: the text answer, with the unported sections named rather than printed as empty.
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
        // gen3 `census_lines`: under a guard, its own why lines (the census already capped them at
        // `friction.why_shown`, newest first). A `null` — no refusal row carried a why — prints nothing.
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
    // gen3 prints this line from `bp["mismatched"]`, whatever the bypass total is (a row can carry repo/sha provenance
    // and still be classified a refusal, e.g. `argv-guard PreToolUse:Edit:hub-cost`): the writer/reader disagreement is
    // a fact about the ledger, not a footnote to a nonzero bypass count.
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
    // The unported sections are NOT printed here: gen3 has no such line, and a seat reading the text answer must read
    // gen3's lines. The gap is named in `--json`'s `not_computed`, which is where a caller can act on it.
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

    /// THE RED-FIRST TOOTH for the tip's own fix: a guard whose refusal answered for a check whose NAME is a prefix of
    /// another check name (`reach` / `reachcallers`, both live in this codebase and both emitting `Check: "reach"` from
    /// one arm and `"reachcallers"` from another). gen3 suppresses the `by check:` line only when the guard's checks are
    /// exactly `{guard, "(unlabeled)"}`; a prefix compare read `reachcallers` as `reach` and suppressed the line. On the
    /// pre-fix code this arm is RED (the `by check` line is missing); on the fixed code it is GREEN.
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

    /// The control for the tooth above: a check that EQUALS its guard's name is suppressed, exactly as gen3 does.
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

    /// A ledger that exists but cannot be read must answer UNREADABLE with rc 1, never a clean empty census: gen3's
    /// `serve` returns `[]` lines, one stderr note and rc 1 in text mode, and the null-filled shape with rc 1 in JSON.
    /// A directory at the ledger path is the cheapest real read failure (read_regular refuses a non-regular file).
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

    /// gen3's `serve` consumes a leading `report` (`if argv[0] == "report": argv = argv[1:]`) and answers the bare
    /// census; reframing it as an unported subcommand would make a real gen3 spelling refuse in gen5.
    #[test]
    fn the_report_alias_answers_the_census_exactly_as_the_bare_verb() {
        let root = std::env::temp_dir().join(format!("g5f-friction-report-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(root.join(".state/friction.jsonl"), r#"{"id":"x","ts":"2026-12-05T18:00:00Z","guard":"g","seat":"s","reason":"PreToolUse:Bash:r"}"#).unwrap();
        let bare = serve(&root, &settings_map(), &["--days".into(), "1".into(), "--json".into()], 1_796_504_400.0).unwrap();
        let alias = serve(&root, &settings_map(), &["report".into(), "--days".into(), "1".into(), "--json".into()], 1_796_504_400.0).unwrap();
        assert_eq!(alias.lines, bare.lines, "report is the bare verb in gen3");
        assert_eq!(alias.rc, bare.rc);
    }

    /// gen3 prints the bypass `mismatched` line from `bp["mismatched"]`, not only when `bp["total"]` is nonzero: a
    /// refused row carrying repo/sha provenance is the writer/reader disagreement the line is FOR.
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
}
