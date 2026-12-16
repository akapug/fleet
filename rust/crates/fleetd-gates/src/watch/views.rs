//! `fleet q lag`, `fleet q main` and `fleet q episodes`: three reads of the one `Land` fold the keeper's record and the trunk
//! reflog feed (watch.rs), so the q path opens no second cursor on either record. Lifted from gen3's Rust transliterations
//! of the Python reads (rust/crates/fleetd-bones/src/lag.rs `query`, mainq.rs `MainState::query` and episodes.rs
//! `EpisodesState::query` at 8262f656f1; gen3 fleetd/bones/lag.py `query`, fleetd/bones/land.py `main_query` and
//! `episodes_query`), recut onto the typed fold here. Duty 4's, as the ledger's `invocation:q` rows name their producer.
//!
//! Parity: tests/q_land_views.rs replays blackbox/04-gates-land-judge/q-land-views (gen3's own reads, oracle.py beside it)
//! through `Land::fold_record` and these reads.

use super::{Held, Lag, Land, OPEN};
use crate::keeper::conf::Conf as KeeperConf;
use crate::keeper::mainstate::{self, Lands};
use fleetd_bones::clock::{hold, Body, Ctx, Mount, Outcome};
use fleetd_bones::heal::g;
use fleetd_bones::kernel::secs;
use fleetd_bones::land_passes::{lands_past, main_green, main_red_run, verdict_age, LandsState, MainState};
use fleetd_bones::stack_pass::layers::{MainStatus, MainVerdict};
use fleetd_bones::tails::py_str;
use fleetd_bones::work_passes::clock_day_hm;
use fleetd_bones::Bones;
use fleetd_infra::json::truthy;
use fleetd_infra::time::pk_span;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

/// The relief `fleet q main` names while main is unjudged (gen3 land.py `main_query`, land/keeper.py `relief_line`).
const RELIEF: &str = "while main is unjudged, land your READY tips as one batch: fleet land batch TIP|PATCH TIP|PATCH... \
                      --apply (one change on main for them all, one push rung on their union)";

/// CPython's float `a // b` (floatobject.c `_float_div_mod`), never a bare `floor(a / b)`.
fn floordiv(a: f64, b: f64) -> f64 {
    let m = a % b;
    let mut div = (a - m) / b;
    if m != 0.0 && ((b < 0.0) != (m < 0.0)) { div -= 1.0; }
    if div == 0.0 { return 0.0f64.copysign(a / b); }
    let mut fd = div.floor();
    if div - fd > 0.5 { fd += 1.0; }
    fd
}

/// Python `"%d" % x` for a float, with the exceptions it raises for NaN and infinity.
fn pct_d(x: f64) -> Result<String, String> {
    if x.is_nan() { return Err("ValueError: cannot convert float NaN to integer".into()); }
    if x.is_infinite() { return Err("OverflowError: cannot convert float infinity to integer".into()); }
    Ok(format!("{}", x.trunc() as i128))
}

fn min_d(secs: f64) -> Result<String, String> { pct_d(floordiv(secs, 60.0)) }

/// Python `float(text)`, or the ValueError it raises.
fn py_float(text: &str) -> Result<f64, String> {
    text.trim().parse::<f64>()
        .map_err(|_| format!("ValueError: could not convert string to float: {}", fleetd_infra::text::repr(text)))
}

/// Python `max(a, b)`: `a` unless `b > a`.
fn py_max(a: f64, b: f64) -> f64 { if b > a { b } else { a } }
/// Python `min(a, b)`: `a` unless `b < a`.
fn py_min(a: f64, b: f64) -> f64 { if b < a { b } else { a } }
fn head12(s: &str) -> String { s.chars().take(12).collect() }

// ---- fleet q lag -----------------------------------------------------------------------------------------------------

/// gen3 lag.py `query`: one line, the oldest land on main the keeper has not judged.
pub fn lag_lines(lag: &Lag, now: f64) -> Vec<String> {
    let judged = head12(lag.judged.as_deref().unwrap_or("nothing"));
    let aged = lag.judged_at.map(|at| format!(" (judged {}m ago)", floordiv(now - at, 60.0) as i64)).unwrap_or_default();
    let Some((since, _key, n)) = lag.behind() else {
        return vec![if lag.moves.is_empty() { "keeper lag: UNKNOWN, no move of main read yet".to_string() }
            else { format!("keeper lag: none; it judged main's tip {judged}{aged}") }];
    };
    let counted = match n {
        Some(n) => format!("{n} land(s) behind"),
        None if lag.judged.is_none() => format!("{} land(s) behind", lag.moves.len()),
        None => "cannot count the lands behind (the judged tip is not one of main's moves)".to_string(),
    };
    vec![format!("keeper lag: {} min; it judged {judged}{aged}, {counted} since {}{}",
        floordiv(now - since, 60.0) as i64, clock_day_hm(Some(since)), lag.unjudged())]
}

// ---- fleet q main ----------------------------------------------------------------------------------------------------

/// gen3 land.py `spans`: (red_s, unknown_s, covered_s, episodes) over [start, end), each row charging what its
/// publication charges (`JudgedRow::charged`, litany #24), never the masked current-fact counts.
pub(crate) fn spans(rows: impl IntoIterator<Item = (f64, (u64, u64))>, start: f64, end: f64) -> (f64, f64, f64, i64) {
    let (mut red, mut unknown, mut covered, mut episodes, mut prior) = (0.0, 0.0, 0.0, 0, 0u64);
    let mut rows = rows.into_iter().peekable();
    while let Some((at, (red_n, unread_n))) = rows.next() {
        let span = py_max(0.0, py_min(rows.peek().map_or(end, |n| n.0), end) - py_max(at, start));
        covered += span;
        if red_n > 0 { red += span; if span != 0.0 && prior == 0 { episodes += 1; } }
        else if unread_n > 0 { unknown += span; }
        prior = red_n;
    }
    (red, unknown, covered, episodes)
}

/// gen3 land.py `_stale_head`: the parenthetical a stale verdict's head carries, or None while the newest verdict is
/// fresh; `bounds` None is a caller with no bounds, which grades nothing.
fn stale_head(main: &MainState, lands: &LandsState, bounds: Option<&Map<String, Value>>, now: f64) -> Option<String> {
    let (last, bounds) = (main.published.last().filter(|l| !l.gap && l.tip.as_deref().is_some_and(|t| !t.is_empty()))?, bounds?);
    let counted = match lands_past(Some(lands), last) { Ok(n) => Lands::Count(n as u64), Err(why) => Lands::Unread(why) };
    let judged = super::freshness_judged(main, last);
    let fact = mainstate::freshness(&judged, now, Some(bounds), &counted);
    (fact.state != "fresh").then(|| mainstate::parenthetical(&fact))
}

/// gen3 land.py `main_query`: main's colour and its age, UNKNOWN instead of a colour while the verdict is stale, then
/// the red and unknown minutes over `--hours` (24); or the `Type: text` of the exception gen3 raises.
pub fn main_lines(main: &MainState, lands: &LandsState, args: &[String], now: f64, bounds: Option<&Map<String, Value>>) -> Result<Vec<String>, String> {
    let hours = match args.iter().position(|a| a == "--hours") {
        None => 24.0,
        Some(i) => py_float(args.get(i + 1).ok_or("IndexError: list index out of range")?)?,
    };
    let stale = stale_head(main, lands, bounds, now);
    let head = match (main.published.last(), &stale, main_red_run(main)) {
        (None, _, _) => "main UNKNOWN: no keeper verdict read yet".to_string(),
        (Some(_), Some(stale), _) => format!("main UNKNOWN ({stale})"),
        (Some(last), None, Some((since, tip))) => {
            let named = if last.reds.is_empty() { String::new() } else {
                let more = if last.reds.len() > 4 { format!(" \u{2026}+{}", last.reds.len() - 4) } else { String::new() };
                format!("; red: {}{more}", last.reds[..last.reds.len().min(4)].join(", "))
            };
            format!("main RED since {} ({} min), first red verdict at {}{named} (culprits: fleet q episodes)",
                clock_day_hm(Some(since)), min_d(now - since)?, head12(tip.as_deref().unwrap_or("")))
        }
        (Some(last), None, None) => {
            let why = match last.why.as_deref().filter(|w| !w.is_empty()) {
                Some(w) => w.to_string(),
                None if last.unread > 0 => format!("{} unread", last.unread),
                None if last.gap => "a gap in the keeper's record since".to_string(),
                None => format!("keeper verdict {} old", pk_span(now - last.at)),
            };
            let colour = if main_green(main).is_some() { "green" } else { "UNKNOWN" };
            format!("main {colour} at {} ({why})", head12(last.tip.as_deref().unwrap_or("")))
        }
    };
    let rows = main.history.iter().map(|v| { let (red, unread) = v.charged(); (v.at, (red, unread.max(u64::from(v.gap)))) });
    let (red_s, unknown_s, covered_s, episodes) = spans(rows, now - hours * 3600.0, now);
    let mut lines = vec![head, format!("over {}h: red {} min in {episodes} episode(s), unknown {} min, covered {} of {} min",
        g(hours), min_d(red_s)?, min_d(unknown_s)?, min_d(covered_s)?, pct_d(hours * 60.0)?)];
    if stale.is_some() { lines.push(RELIEF.into()); }
    Ok(lines)
}

// ---- fleet q episodes ------------------------------------------------------------------------------------------------

/// Python's type name, for the TypeError a value of the wrong shape raises.
fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType", Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float", Value::Number(_) => "int",
        Value::String(_) => "str", Value::Array(_) => "list", Value::Object(_) => "dict",
    }
}

/// Python's `repr` of a JSON value, as `%s` prints a list.
fn py_repr(v: &Value) -> String {
    match v {
        Value::String(s) => fleetd_infra::text::repr(s),
        Value::Array(items) => format!("[{}]", items.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => format!("{{{}}}", m.iter().map(|(k, v)| format!("{}: {}", fleetd_infra::text::repr(k), py_repr(v))).collect::<Vec<_>>().join(", ")),
        other => py_str(other),
    }
}

/// `(v or default)[:n]`: text by characters, a list by items (printed as `%s` prints it), else the TypeError.
fn head(v: Option<&Value>, default: &str, n: usize) -> Result<String, String> {
    match v.filter(|v| truthy(v)) {
        None => Ok(default.chars().take(n).collect()),
        Some(Value::String(s)) => Ok(s.chars().take(n).collect()),
        Some(Value::Array(items)) => Ok(py_repr(&Value::Array(items.iter().take(n).cloned().collect()))),
        Some(other) => Err(format!("TypeError: '{}' object is not subscriptable", type_name(other))),
    }
}

/// `" ".join(v or ())[:80]`: a list's text items, a dict's keys, or a string's characters, joined by spaces.
fn joined(v: Option<&Value>) -> Result<String, String> {
    let words: Vec<String> = match v.filter(|v| truthy(v)) {
        None => Vec::new(),
        Some(Value::String(s)) => s.chars().map(String::from).collect(),
        Some(Value::Object(m)) => m.keys().cloned().collect(),
        Some(Value::Array(items)) => items.iter().enumerate().map(|(i, w)| match w {
            Value::String(s) => Ok(s.clone()),
            other => Err(format!("TypeError: sequence item {i}: expected str instance, {} found", type_name(other))),
        }).collect::<Result<_, _>>()?,
        Some(other) => return Err(format!("TypeError: can only join an iterable, not {}", type_name(other))),
    };
    Ok(words.join(" ").chars().take(80).collect())
}

/// `pk.clock_day_hm(v)` (time.gmtime) for a deadline, or the error a value of the wrong type raises.
fn day_hm(v: &Value) -> Result<String, String> {
    let at = match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::Bool(b) => f64::from(u8::from(*b)),
        other => return Err(format!("TypeError: '{}' object cannot be interpreted as an integer", type_name(other))),
    };
    if at.abs() >= 1e15 { return Err("OverflowError: timestamp out of range for platform time_t".into()); }
    Ok(clock_day_hm(Some(at)))
}

/// The sort key `-(e.get("routed_at") or 0)`, or the TypeError a routed_at that is not a number raises.
fn routed_key(e: &Map<String, Value>) -> Result<f64, String> {
    match e.get("routed_at").filter(|v| truthy(v)) {
        None => Ok(0.0),
        Some(Value::Number(n)) => Ok(-n.as_f64().unwrap_or(0.0)),
        Some(Value::Bool(_)) => Ok(-1.0),
        Some(other) => Err(format!("TypeError: bad operand type for unary -: '{}'", type_name(other))),
    }
}

fn is_open(e: &Map<String, Value>) -> bool { e.get("state").and_then(Value::as_str) == Some(OPEN) }

fn episode_line(e: &Map<String, Value>) -> Result<String, String> {
    let s = |k: &str| py_str(e.get(k).unwrap_or(&Value::Null));
    let truthy_at = |k: &str| e.get(k).is_some_and(truthy);
    let (culprit, state) = (head(e.get("culprit"), "?", 12)?, s("state"));
    let seat = if truthy_at("seat") { s("seat") } else { "-".into() };
    let deadline = if truthy_at("deadline") { day_hm(&e["deadline"])? } else { "?".into() };
    let (tests, subject) = (joined(e.get("tests"))?, head(e.get("subject"), "", 60)?);
    let claim = if truthy_at("claim_key") { format!("  claim {}", s("claim_key")) } else { String::new() };
    let was = if truthy_at("was") { format!("  (was {}, proved by {})", s("was"), head(e.get("superseded_by"), "?", 12)?) } else { String::new() };
    let mut line = format!("  {culprit} {state:<8} @{seat:<14} window to {deadline}  {tests}  {subject}{claim}{was}");
    if let Some(r) = e.get("receipt").and_then(Value::as_object).filter(|_| e.get("state").and_then(Value::as_str) != Some("OVERRIDDEN")) {
        let rg = |k: &str| py_str(r.get(k).unwrap_or(&Value::Null));
        line.push_str(&format!("  receipt {}, undo: {}", rg("receipt_id"), rg("undo_cmd")));
    }
    if let Some(o) = e.get("override").and_then(Value::as_object) {
        let actor = o.get("actor").filter(|v| truthy(v)).map_or("?".into(), py_str);
        line.push_str(&format!("  overridden by @{actor}: {}", head(o.get("reason"), "", 80)?));
    }
    Ok(line)
}

/// gen3 land.py `episodes_query`: the keeper's red episodes, newest routed first (a tie keeps the order each was first
/// folded), `--open` keeping the OPEN ones; or the `Type: text` a row of the wrong shape raises there.
pub fn episodes_lines(land: &Land, args: &[String]) -> Result<Vec<String>, String> {
    let mut keyed: Vec<(f64, &Map<String, Value>)> = land.episode_order.iter()
        .filter_map(|id| land.episodes.get(id)).map(|e| Ok((routed_key(e)?, e))).collect::<Result<_, String>>()?;
    keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (open_only, open) = (args.iter().any(|a| a == "--open"), land.episodes.values().filter(|e| is_open(e)).count());
    let mut out = vec![format!("keeper red episodes: {}, {open} open", land.episodes.len())];
    for (_, e) in keyed.into_iter().filter(|(_, e)| !open_only || is_open(e)).take(40) { out.push(episode_line(e)?); }
    Ok(out)
}

// ---- the projections -------------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Which { Lag, Main, Episodes }
struct View { land: Held, which: Which, fab_home: PathBuf }

/// `fleet q landmeter`: the clock's last published land meter pass over the measured checkout (`pass:landmeter`,
/// `Lander::kept_report`), read and never run again - the same report `fleet land meter` prints for a caller with no
/// land binding, as lines. The ledger row (`invocation:q:fleet q landmeter`, producer duty 4) named this projection and
/// nothing mounted it, so the q path answered not_implemented.
struct Landmeter { land: Held, fleet_home: PathBuf, fab_home: PathBuf }

impl Body for Landmeter {
    /// A read of the published report: nothing to fold.
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome { Outcome::Unchanged }

    fn answer(&self, _args: &[String]) -> Option<Result<Vec<String>, String>> {
        let found = hold(&self.land).where_.as_ref().map(|w| w.repo.clone());
        let Some(repo) = found else {
            return Some(Err("the measured checkout is not found yet: the land meter reads its project's kept report".into()));
        };
        let lander = crate::land::lander::Lander::new(&self.fleet_home, &self.fab_home);
        let (path, got) = lander.kept_report(&repo);
        Some(match got {
            Ok(Some(doc)) => {
                let at = doc.get("at").and_then(Value::as_f64);
                let age = at.map_or_else(|| "UNKNOWN".to_owned(), |at| format!("{:.0} s", (secs(SystemTime::now()) - at).max(0.0)));
                let report = doc.get("report").cloned().unwrap_or(Value::Null);
                let mut out = vec![format!("source: the kept report {} (its pass {age} old)", path.display())];
                out.extend(crate::land::lander::meter::lines(&report));
                Ok(out)
            }
            Ok(None) => Err(format!("no kept land meter report at {} yet: the clock's pass:landmeter has published none", path.display())),
            Err(why) => Err(why),
        })
    }
}

impl Body for View {
    /// The fold is the source's (watch.rs `Source`): a read here folds nothing.
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome { Outcome::Unchanged }

    fn answer(&self, args: &[String]) -> Option<Result<Vec<String>, String>> {
        let now = secs(SystemTime::now());
        // The bounds `fab ci trunk` grades by, read before the fold is held (a file read, never under its lock).
        let bounds = matches!(self.which, Which::Main).then(|| KeeperConf::read(&self.fab_home).freshness_bounds());
        let l = hold(&self.land);
        Some(match self.which {
            Which::Lag => Ok(lag_lines(&l.lag, now)),
            Which::Main => main_lines(&l.main, &l.lands, args, now, bounds.as_ref()),
            Which::Episodes => episodes_lines(&l, args),
        })
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        self.answer(args).map(|got| got.unwrap_or_else(|why| vec![why]))
    }
}

/// The stack's `main` reading (fleetd-bones stack_pass/layers.rs `land_layer`) over the shared `MainState` + `LandsState`
/// fold, graded through the exact same `mainstate::freshness` owner as `fleet q main`.
pub fn stack_main_verdict(
    main: &MainState,
    lands: &LandsState,
    bounds: Option<&Map<String, Value>>,
    source: String,
    fold_why: Option<&str>,
    now: f64,
) -> Result<MainVerdict, String> {
    let Some(last) = main.published.last() else {
        return Err(match fold_why.filter(|w| !w.is_empty()) {
            Some(why) => format!("no trunk keeper verdict read ({why})"),
            None => "no trunk keeper verdict read yet".into(),
        });
    };
    let status = if let Some((since, _)) = main_red_run(main) {
        MainStatus::Red {
            since,
            verdict_age: verdict_age(main, Some(lands), now).unwrap_or_else(|| "verdict age unread".into()),
        }
    } else if main_green(main).is_some() {
        let counted = match lands_past(Some(lands), last) {
            Ok(n) => Lands::Count(n as u64),
            Err(why) => Lands::Unread(why),
        };
        let judged = super::freshness_judged(main, last);
        let fact = mainstate::freshness(&judged, now, bounds, &counted);
        match fact.state {
            "fresh" => MainStatus::Green,
            "stale" | "broken" => MainStatus::StaleGreen {
                age_s: fact.age_s,
                detail: mainstate::parenthetical(&fact),
            },
            _ => MainStatus::GreenFreshnessUnread { why: fact.why },
        }
    } else if last.provenance.as_deref() == Some("incremental") {
        MainStatus::Incremental
    } else if last.gap {
        MainStatus::Unread {
            why: last.why.clone().filter(|w| !w.is_empty()).unwrap_or_else(|| "a gap in the keeper's record".into()),
        }
    } else {
        MainStatus::Unread {
            why: last.why.clone().filter(|w| !w.is_empty()).unwrap_or_else(|| {
                if last.unread > 0 {
                    format!("last verdict has {} unread module(s)", last.unread)
                } else {
                    "last verdict has modules unread".into()
                }
            }),
        }
    };
    Ok(MainVerdict { status, verdict_at: last.at, source })
}

/// Read the stack's `main` verdict from the shared keeper watch `Held`, reading fab's freshness bounds before locking.
pub fn stack_main_reading(land: &Held, fab_home: &Path, now: f64) -> Result<MainVerdict, String> {
    let bounds = KeeperConf::read(fab_home).freshness_bounds();
    let l = hold(land);
    let source = l
        .where_
        .as_ref()
        .map(|w| w.keeper_record.display().to_string())
        .unwrap_or_else(|| "trunk-keeper.json".into());
    stack_main_verdict(&l.main, &l.lands, Some(&bounds), source, l.why.as_deref(), now)
}

/// Mount `fleet q lag`, `fleet q main`, `fleet q episodes` and `fleet q landmeter` over the shared fold.
pub fn mount(bones: &Bones, land: &Held, fleet_home: &Path, fab_home: &Path) -> Result<(), String> {
    bones.project("landmeter", 4, Mount { inputs: Vec::new(), due_in: None, at_start: false, doc: "the clock's last land meter pass over the measured checkout, as lines (fleet land meter's kept report)".into(), body: Box::new(Landmeter { land: Arc::clone(land), fleet_home: fleet_home.to_path_buf(), fab_home: fab_home.to_path_buf() }) })?;
    for (name, which, doc) in [
        ("lag", Which::Lag, "the trunk keeper's lag: the oldest land on main it has not judged"),
        ("main", Which::Main, "main red since, red/unknown minutes [--hours H]"),
        ("episodes", Which::Episodes, "the keeper's red episodes, newest first [--open]"),
    ] {
        let body = View { land: Arc::clone(land), which, fab_home: fab_home.to_path_buf() };
        bones.project(name, 4, Mount { inputs: Vec::new(), due_in: None, at_start: false, doc: doc.into(), body: Box::new(body) })?;
    }
    Ok(())
}

#[cfg(test)]
mod stack_main_tests {
    use super::*;
    use fleetd_bones::land_passes::{main_apply, JudgedRow};
    use serde_json::json;

    fn bounds() -> Map<String, Value> {
        json!({
            mainstate::STALE_S: 2700.0,
            mainstate::BROKEN_S: 7200.0,
            mainstate::UNJUDGED_MAX: 3,
        })
        .as_object()
        .cloned()
        .unwrap()
    }

    fn base_row(at: f64) -> JudgedRow {
        JudgedRow {
            at,
            published_at: Some(at),
            tip: Some("a".repeat(40)),
            main_tip: Some("a".repeat(40)),
            colour: "GREEN".into(),
            provenance: Some("whole".into()),
            modules: Some(10),
            red: 0,
            unread: 0,
            stale: false,
            gap: false,
            why: None,
            run_since: None,
            run_tip: None,
            reds: Vec::new(),
            charge: Some((0, 0)),
        }
    }

    #[test]
    fn stack_main_verdict_grades_empty_fresh_stale_red_incremental_and_unread() {
        let now = 1_797_000_000.0;
        let lands = LandsState::default();
        let b = bounds();

        // Empty -> Err (never fake ok).
        let empty = MainState::default();
        let err = stack_main_verdict(&empty, &lands, Some(&b), "tk.json".into(), Some("no checkout"), now).unwrap_err();
        assert!(err.contains("no checkout"), "{err}");

        // Fresh green -> Green.
        let mut st = MainState::default();
        main_apply(&mut st, now, 86_400.0, base_row(now - 300.0));
        let v = stack_main_verdict(&st, &lands, Some(&b), "tk.json".into(), None, now).unwrap();
        assert_eq!(v.status, MainStatus::Green);
        assert_eq!(v.verdict_at, now - 300.0);

        // Stale green (60m > 45m stale_s) without heartbeat -> StaleGreen.
        let mut st = MainState::default();
        main_apply(&mut st, now, 86_400.0, base_row(now - 3600.0));
        let v = stack_main_verdict(&st, &lands, Some(&b), "tk.json".into(), None, now).unwrap();
        assert!(matches!(v.status, MainStatus::StaleGreen { .. }), "{v:?}");

        // Same 60m-old green with fresh quiet-main heartbeat (< 45m stale_s, 0 lands) -> Green.
        st.checked_at = Some(("a".repeat(40), now - 300.0));
        let v = stack_main_verdict(&st, &lands, Some(&b), "tk.json".into(), None, now).unwrap();
        assert_eq!(v.status, MainStatus::Green);

        // Expired quiet-main heartbeat (50m > 45m stale_s) -> StaleGreen again.
        st.checked_at = Some(("a".repeat(40), now - 3000.0));
        let v = stack_main_verdict(&st, &lands, Some(&b), "tk.json".into(), None, now).unwrap();
        assert!(matches!(v.status, MainStatus::StaleGreen { .. }), "{v:?}");

        // Red run -> Red with onset.
        let mut st = MainState::default();
        let mut red = base_row(now - 120.0);
        red.colour = "RED".into();
        red.red = 2;
        red.run_since = Some(now - 2400.0);
        main_apply(&mut st, now, 86_400.0, red);
        let v = stack_main_verdict(&st, &lands, Some(&b), "tk.json".into(), None, now).unwrap();
        assert!(matches!(v.status, MainStatus::Red { since, .. } if (since - (now - 2400.0)).abs() < 1e-6), "{v:?}");

        // Incremental -> Incremental.
        let mut st = MainState::default();
        let mut inc = base_row(now - 60.0);
        inc.provenance = Some("incremental".into());
        main_apply(&mut st, now, 86_400.0, inc);
        let v = stack_main_verdict(&st, &lands, Some(&b), "tk.json".into(), None, now).unwrap();
        assert_eq!(v.status, MainStatus::Incremental);

        // Unread modules -> Unread.
        let mut st = MainState::default();
        let mut unk = base_row(now - 60.0);
        unk.unread = 2;
        main_apply(&mut st, now, 86_400.0, unk);
        let v = stack_main_verdict(&st, &lands, Some(&b), "tk.json".into(), None, now).unwrap();
        assert!(matches!(v.status, MainStatus::Unread { ref why } if why.contains("2 unread")), "{v:?}");
    }
}
