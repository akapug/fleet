//! THE CLASS: a row filed without `--criterion` or `--ref` was told at the door (`verbs::add`'s "to make it whole"
//! line) and then left: nothing told anybody an hour later if the row was still not whole, and an active row
//! whose work had gone stale (`runnext.began_stale_h`: no lane, helper, commit or comment younger than it) held
//! "active" for ever, because the ONE reader of began (`rowclock::began_cutoff`/`started`) had no writer behind
//! it — its only consumer was `handoff.rs`, which refuses a handoff and moves nothing.
//!
//! ONCE PER FILING: the tell's key is the row and its filing (`bones/not-whole/<row>@<filed>`), the keyed delivery
//! the other resident passes use; a row made whole stops being told, and a new filing is a new tell.
//!
//! NOTHING IS REFUSED: a row that did not read is UNKNOWN and tried again next pass; a row whose state moved under
//! the write is not written (the write answers the said form); a row of a routed ledger is left alone, as `reopen`
//! leaves it. P0 rows and `runnext.began_stale_h` of 0 never reopen: `began_cutoff` names no cutoff for them.
//!
//! OFF: `tasks.not_whole.page` false (the rollback).
//!
//! OFF THE CLOCK: the tick declares `"clock": "worker"` in `ledger/duty5.jsonl`, the way the idle-seat pass does:
//! the whole pass — `not_whole_rows`, `began_stale_rows` and the tell/reopen — runs on the clock's `bones-worker`
//! thread, one at a time; a tick that finds it still running does not overlap and never holds bones-clock. Its
//! spent books as the job's `worker` cost (`fleet q clock` reads "worker (off the clock)"), never as clock cost.

use super::{mount_row_watch, row_ended, stamp_minute, tell_once, values, values_arc, Rows, Tell};
use crate::record::{Expect, Record};
use crate::settings::Settings;
use fleetd_bones::clock::Outcome;
use fleetd_bones::Bones;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub const TICK: &str = "timer:kernel:tick:not-whole";
pub const PAGE: &str = "tasks.not_whole.page";
pub const GRACE_S_DEFAULT: f64 = 3600.0;
/// Half an hour between worker-thread looks (formerly `tasks.not_whole.look_s`).
pub const LOOK_S_DEFAULT: f64 = 1800.0;
/// The first look after a start, as the other row watches: on a day with a version every 20 minutes a first look
/// after half an hour never comes.
const FIRST_LOOK_S: f64 = 300.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Knobs {
    pub page: bool,
    pub grace_s: f64,
    pub look_s: f64,
}

impl Knobs {
    pub fn of(v: &Map<String, Value>) -> Self {
        Self {
            page: v.get(PAGE).and_then(Value::as_bool).unwrap_or(false), // as the catalogue ships it: an off that equals the default is stored as nothing
            grace_s: GRACE_S_DEFAULT,
            look_s: LOOK_S_DEFAULT,
        }
    }
}

/// One row the ONE whole judge still holds not whole, an hour or more after its filing.
/// The key of an ASK: one message to one seat over the rows of one filing set (`ASK<seat>@<row key>,<row key>`).
pub const ASK: &str = "bones/not-whole-ask/";
pub const ASK_WORDS: &str = "still not whole: ";

#[derive(Clone, Debug, PartialEq)]
pub struct NotWhole {
    pub id: String,
    /// The seat that can make it whole: its owner, or its filer while it has none.
    pub seat: String,
    pub title: String,
    pub filed: f64,
    /// The whole judge's own words, as the door's line said them.
    pub why: String,
}

impl NotWhole {
    /// The tell's key: the row and its filing, so a row made whole is told no more and a new filing is a new tell.
    fn key(&self) -> String {
        format!("bones/not-whole/{}@{}", self.id, self.filed as i64)
    }
}

/// One active row whose began no longer holds: what its owner began and left, for the reopen's stamp.
#[derive(Clone, Debug, PartialEq)]
pub struct Stale {
    pub id: String,
    pub owner: String,
    /// What `rowclock::started` named and left (lanes and commits older than the cutoff); empty when nothing was.
    pub left: Vec<String>,
}

/// Each open row a `k.grace_s` or more old that says no done criterion.
pub fn not_whole_rows(
    rows: &BTreeMap<String, Arc<Map<String, Value>>>,
    k: &Knobs,
    now: f64,
) -> Vec<NotWhole> {
    let mut out = Vec::new();
    for (id, row) in rows {
        if row_ended(row) { continue; }
        let kind = row.get("kind").and_then(Value::as_str).unwrap_or("");
        if !kind.is_empty() && kind != "task" { continue; }
        let filed = row.get("created").and_then(Value::as_f64).filter(|t| t.is_finite()).unwrap_or(0.0);
        if filed <= 0.0 || now - filed < k.grace_s { continue; }
        if super::offer::has_done_criterion(row) { continue; }
        let why = "it does not say what done is".to_owned();
        // Who may correct it (update.rs): its owner; the filer only while it has none.
        let who = |key: &str| row.get(key).and_then(Value::as_str).map(str::trim).filter(|w| !w.is_empty());
        let Some(seat) = who("owner").or_else(|| who("by")).map(str::to_owned) else { continue };
        let title: String = row.get("title").and_then(Value::as_str).unwrap_or("").chars().take(120).collect();
        out.push(NotWhole { id: id.clone(), seat, title, filed, why });
    }
    out
}

/// Each active row whose began no longer holds at `now`: `rowclock::began_cutoff` over `runnext.began_stale_h`
/// (None — P0, or the setting is 0 — holds the row for ever and is skipped), judged by `rowclock::started`.
/// Err where no checkout of the row's project answers: UNKNOWN, the row is left and the pass says so.
pub fn began_stale_rows(
    root: &std::path::Path,
    rows: &BTreeMap<String, Arc<Map<String, Value>>>,
    now: f64,
) -> Result<Vec<Stale>, String> {
    super::lanefill::with_pass_scope(|| began_stale_rows_inner(root, rows, now))
}

fn began_stale_rows_inner(
    root: &std::path::Path,
    rows: &BTreeMap<String, Arc<Map<String, Value>>>,
    now: f64,
) -> Result<Vec<Stale>, String> {
    let settings = values(root);
    let mut out = Vec::new();
    let mut failed = Vec::new();
    let pass_started = std::time::Instant::now();
    let grants = match crate::custody::read_grants_raw(root) {
        Ok(g) => Some(g),
        Err(why) => { failed.push(format!("grants did not read ({why})")); None }
    };
    let index = grants.as_ref().map(super::lanefill::GrantTaskIndex::from_grants);
    if std::env::var("NOTWHOLE_PHASE_TIMING").is_ok() {
        eprintln!("phase: read_grants_raw+index took {:.2} s", pass_started.elapsed().as_secs_f64());
    }
    let build_started = std::time::Instant::now();
    let pass_index = match grants.as_ref() {
        Some(g) => match super::rowclock::PassIndex::build(root, rows, &settings, g, now) {
            Ok(ix) => Some(ix),
            Err(why) => { failed.push(format!("the pass index did not read ({why})")); None }
        },
        None => None,
    };
    if std::env::var("NOTWHOLE_PHASE_TIMING").is_ok() {
        eprintln!("phase: PassIndex::build took {:.2} s", build_started.elapsed().as_secs_f64());
    }
    // The standing-lane cache is one for the whole pass, so a lane several rows hold is read once (its git is
    // cached by key, never per row).
    let mut standing = super::lanefill::StandingLaneCache::default();
    let judge_started = std::time::Instant::now();
    for (id, row) in rows {
        if row_ended(row) { continue; }
        let state = row.get("state").and_then(Value::as_str).unwrap_or("").trim();
        if !matches!(state, "active" | "in_progress") { continue; }
        let priority = row.get("priority").and_then(Value::as_str);
        let Some(cutoff) = super::rowclock::began_cutoff(&settings, priority, now) else { continue };
        let row_started = std::time::Instant::now();
        let judged = match (&pass_index, index.as_ref()) {
            (Some(ix), Some(ixg)) => ix.judge(root, row, Some(cutoff), ixg, &mut standing),
            _ => match super::rowclock::next_step_holds(row, cutoff) {
                Some(b) => Ok(b),
                None => super::rowclock::started_with_grants(root, None, row, Some(cutoff), index.as_ref()),
            },
        };
        if std::env::var("NOTWHOLE_ROW_TIMING").is_ok() {
            let took = row_started.elapsed().as_secs_f64();
            if took > 0.2 {
                eprintln!("slow row {id}: {:.2} s", took);
            }
        }
        match judged {
            Ok(super::rowclock::Began::Stands(_)) => {}
            Ok(super::rowclock::Began::Left(left)) => {
                out.push(Stale { id: id.clone(), owner: row.get("owner").and_then(Value::as_str).unwrap_or("").to_owned(), left });
            }
            Err(why) => failed.push(format!("{id}: began did not read ({why})")),
        }
    }
    if std::env::var("NOTWHOLE_PHASE_TIMING").is_ok() {
        eprintln!("phase: build+grants then judge loop took {:.2} s", judge_started.elapsed().as_secs_f64());
    }
    if failed.is_empty() { Ok(out) } else { Err(failed.join("; ")) }
}

pub struct At<'a> {
    pub close: &'a super::liveseen::CloseAsks,
    pub global: &'a std::path::Path,
    pub first: bool,
}

/// One pass: tell each seat with rows still not whole ONCE (all its rows in one message), and write each
/// began-stale active row back to open. `told` holds the ask keys already sent by this process; an ask stands
/// while every row it named is still not whole, so a filing is told once and a row that became whole takes the
/// ask (and with it the message for the rest) back for the next pass. A page that did not leave is tried again
/// next pass; a write that did not land fails the pass and is tried again.
pub fn pass(root: &std::path::Path, rows: &BTreeMap<String, Arc<Map<String, Value>>>, whole: &[NotWhole], stale: &[Stale], told: &mut BTreeSet<String>, tell: &Tell, at: &At) -> Result<(Vec<String>, Vec<String>), String> {
    let still_owed = |seat: &str, row_key: &str| whole.iter().any(|n| n.seat == seat && n.key() == row_key);
    let told_pairs: BTreeSet<(String, String)> = told.iter().filter_map(|key| key.strip_prefix(ASK))
        .filter_map(|rest| rest.split_once('@'))
        .flat_map(|(seat, rows)| rows.split(',').map(move |row| (seat.to_owned(), row.to_owned())).collect::<Vec<_>>())
        .collect();
    let (mut sent, mut failed) = (Vec::new(), Vec::new());
    let todo: Vec<&NotWhole> = whole.iter()
        .filter(|n| !told_pairs.contains(&(n.seat.clone(), n.key())))
        .collect();
    let mut by_seat: BTreeMap<&str, Vec<&NotWhole>> = BTreeMap::new();
    for n in &todo {
        by_seat.entry(n.seat.as_str()).or_default().push(n);
    }
    for (seat, rows) in &by_seat {
        let key = format!("{ASK}{seat}@{}", rows.iter().map(|n| n.key()).collect::<Vec<_>>().join(","));
        let text = ask_text(seat, rows.as_slice());
        match tell_once(tell, told, seat, &text, key.clone(), rows[0].id.as_str()) {
            Ok(Some(_)) => sent.push(key),
            Ok(None) => {}
            Err(why) => failed.push(why),
        }
    }
    let mut reopened = Vec::new();
    for s in stale {
        match reopen_stale(root, s) {
            Ok(true) => reopened.push(s.id.clone()),
            Ok(false) => {}
            Err(why) => failed.push(format!("{}: {why}", s.id)),
        }
    }
    // The ask of each seat this pass has told (and every ask still standing in `told`): acked once every row
    // it named reads whole, the close `liveseen` uses for its own asks.
    if let Err(why) = close_whole(rows, whole, told, at.first, at.close) {
        failed.push(why);
    }
    told.retain(|key| key.strip_prefix(ASK).is_some_and(|rest| {
        rest.split_once('@').is_some_and(|(seat, rows)| rows.split(',').any(|row| still_owed(seat, row)))
    }));
    if let Err(why) = persist_told(at.global, told) {
        failed.push(why);
    }
    if failed.is_empty() { Ok((sent, reopened)) } else { Err(failed.join("; ")) }
}

/// One message for one seat: every row it owes, each with what done is for THAT row.
fn ask_text(seat: &str, rows: &[&NotWhole]) -> String {
    let named = rows
        .iter()
        .map(|n| format!(
            "{} ({}) filed {} is still not whole: {}. To make it whole: fab task update {} --criterion TEXT --ref PATH --because TEXT.",
            n.id, n.title, stamp_minute(n.filed), n.why, n.id))
        .collect::<Vec<_>>();
    format!(
        "[ACT] @{} {}{} {} of yours, filed more than an hour ago: {} Done is each of them reading whole: \
         its own criterion, and a --ref naming the path the work touches. When every row named here \
         is whole this ask closes itself.",
        seat,
        ASK_WORDS,
        rows.len(),
        if rows.len() > 1 { "rows" } else { "row" },
        named.join(" "))
}

pub fn close_whole(
    rows: &BTreeMap<String, Arc<Map<String, Value>>>,
    whole: &[NotWhole],
    told: &BTreeSet<String>,
    first: bool,
    close: &super::liveseen::CloseAsks,
) -> Result<(), String> {
    let failed: Vec<String> = ask_seats(rows, told, first)
        .into_iter()
        .filter_map(|seat| {
            // The rows the ask of this seat named, and whether one of them is still not whole under another seat.
            let moved = told_rows_of(&seat, told).iter().copied()
                .any(|row| whole.iter().any(|owed| owed.seat != seat.as_str() && owed.key() == row));
            close(&seat, &|_text, _sent| match whole.iter().find(|owed| owed.seat == seat.as_str()) {
                Some(_) => None,
                None if moved => Some("its rows moved or read whole".to_owned()),
                None => Some("every row it named reads whole now".to_owned()),
            })
            .err()
            .map(|why| format!("{seat}: {why}"))
        })
        .collect();
    if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
}

fn told_rows_of<'a>(seat: &str, told: &'a BTreeSet<String>) -> Vec<&'a str> {
    told.iter().filter_map(|key| key.strip_prefix(ASK))
        .filter_map(|rest| rest.split_once('@'))
        .filter(|(who, _)| *who == seat)
        .flat_map(|(_, rows)| rows.split(',').collect::<Vec<_>>())
        .collect()
}

fn ask_seats(rows: &BTreeMap<String, Arc<Map<String, Value>>>, told: &BTreeSet<String>, first: bool) -> BTreeSet<String> {
    let mut seats: BTreeSet<String> = told.iter().filter_map(|key| key.strip_prefix(ASK))
        .filter_map(|rest| rest.split_once('@').map(|(seat, _)| seat.to_owned()))
        .collect();
    if first {
        let asked: BTreeSet<&str> = told.iter().filter_map(|key| key.strip_prefix(ASK))
            .filter_map(|rest| rest.split_once('@').map(|(_, rows)| rows))
            .flat_map(|rows| rows.split(',')).collect();
        for (id, row) in rows {
            if row_ended(row) { continue; }
            let filed = row.get("created").and_then(Value::as_f64).filter(|t| t.is_finite()).unwrap_or(0.0);
            if asked.contains(&format!("bones/not-whole/{id}@{}", filed as i64).as_str()) { continue; }
            // Who may correct the row (`not_whole_rows`' own rule): its owner, or its filer while it has none.
            let who = |key: &str| row.get(key).and_then(Value::as_str).map(str::trim).filter(|w| !w.is_empty());
            if let Some(seat) = who("owner").or_else(|| who("by")) { seats.insert(seat.to_owned()); }
        }
    }
    seats
}

/// Where the ask keys of this pass are kept, the way liveseen keeps its own (`.state/liveseen/told.json`): a
/// release restarts the process, and an ask already sent is answered or left by the seat's own DM, not by memory.
fn told_path(global: &std::path::Path) -> std::path::PathBuf {
    global.join(".state/not-whole/told.json")
}

/// Read what was told back into `told`, so a start does not lose the asks it must still close. A file that does
/// not read fails the pass: the asks it names would be told again.
pub fn read_told(global: &std::path::Path, told: &mut BTreeSet<String>) -> Result<(), String> {
    let path = told_path(global);
    let why = |e: std::io::Error| format!("what was told, {}: {e}", path.display());
    match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => told.extend(serde_json::from_slice::<Vec<String>>(&bytes).map_err(|e| why(std::io::Error::other(e)))?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(why(e)),
    }
    Ok(())
}

/// Write what was told back, so a start keeps the asks it must still close.
pub fn persist_told(global: &std::path::Path, told: &BTreeSet<String>) -> Result<(), String> {
    let path = told_path(global);
    let why = |e: std::io::Error| format!("what was told, {}: {e}", path.display());
    let bytes = serde_json::to_vec(told).map_err(|e| format!("what was told: {e}"))?;
    path.parent().map_or(Ok(()), std::fs::create_dir_all).map_err(why)?;
    fleetd_infra::fs::replace_atomic(&path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| why(std::io::Error::other(e)))?;
    Ok(())
}

/// Write one began-stale active row back to open, under the custody store's writer lock and the record's writer
/// lock, stamped `reopen` like every other append (the shape `reopen.rs` rules: the status decides, the close's
/// object stays). False: the row's state moved under the call (the said form answers, nothing is written).
/// native-only: the reopen's write: only the native record stamps a row's rev and carries the `reopen` stamp, and the row's state is read back under the record's writer lock (`r.full`/`publish`); the pass's rows are `Tasks`' union view
fn reopen_stale(root: &std::path::Path, s: &Stale) -> Result<bool, String> {
    let st = Settings::load(root)?;
    let store = crate::custody::Store::open(root, &st);
    let because = format!(
        "active {} with no lane, helper, commit or comment younger than runnext.began_stale_h{}",
        s.id,
        if s.left.is_empty() { String::new() } else { format!("; what it left: {}", s.left.join(", ")) }
    );
    // task_write's own bool answers "written"; it is consumed inside, so the flag carries it out.
    let mut wrote = false;
    store.task_write(&s.id, "not-whole", "reopen", || {
        let mut rec = Record::open(root, st.clone())?;
        rec.locked(|r| {
            // The pass's rows are the merged view: a routed row is its own ledger's to reopen, and fails no pass here.
            let Some(current) = r.full(&s.id)? else {
                return Ok((format!("{} stands in a routed ledger, not in the native record", s.id), false));
            };
            let state = current.get("state").and_then(Value::as_str).unwrap_or("");
            if !matches!(state, "active" | "in_progress") {
                // Moved under the call: the row reads what it reads now, nothing is written.
                return Ok((crate::verbs::said(&s.id, state), false));
            }
            let at = crate::clock::now();
            let mut next = current.clone();
            next.insert("state".into(), Value::from("open"));
            crate::verbs::stamp(&mut next, "reopen", "not-whole", json!(because.as_str()), at);
            let rev = next.get("rev").and_then(Value::as_u64).unwrap_or(0);
            next.insert("rev".into(), Value::from(rev + 1));
            next.insert("touched".into(), Value::from(at));
            next.insert("reopen_at".into(), Value::from(at));
            r.publish(next, Expect::Row(&current))?;
            wrote = true;
            Ok((format!("reopened {}", s.id), true))
        })
    })?;
    Ok(wrote)
}

/// Mount the tick.
pub fn mount(bones: &Bones, binds: Binds) -> Result<(), String> {
    let k = Knobs::of(&values_arc(bones.state_root()));
    let Binds { rows, tell, close, global } = binds;
    let global = global.to_path_buf();
    // The first pass of this process: a start's DM asks are answered for the seats of the open rows too.
    let mut first = true;
    mount_row_watch(
        bones,
        TICK,
        "each open task row an hour or more old that says no done criterion is told to its owner, or its filer while it has none, once per filing, and each active row whose began no longer holds (runnext.began_stale_h) reads open again",
        k.look_s.min(FIRST_LOOK_S),
        move |root, now, told| {
            let k = Knobs::of(&values_arc(root));
            if !k.page { told.clear(); return (k.look_s, Outcome::Unchanged); }
            let rows = match rows() {
                Ok(r) => r,
                Err(why) => return (k.look_s, Outcome::Failed(format!("the task rows did not read ({why})"))),
            };
            let whole = not_whole_rows(&rows, &k, now);
            let stale = match began_stale_rows(root, &rows, now) {
                Ok(stale) => stale,
                Err(why) => return (k.look_s, Outcome::Failed(format!("began did not read ({why})"))),
            };
            let pass_at = std::mem::replace(&mut first, false);
            let (fault, changed) = match read_told(&global, told) {
                Ok(()) => match pass(root, &rows, &whole, &stale, told, &tell, &At { close: &close, global: &global, first: pass_at }) {
                    Ok((sent, reopened)) => (None, !sent.is_empty() || !reopened.is_empty()),
                    Err(why) => (Some(why), false),
                },
                Err(why) => (Some(why), false),
            };
            let fault = match persist_told(&global, told) {
                Ok(()) => fault,
                Err(why) => Some(match fault { Some(w) => format!("{w}; {why}"), None => why }),
            };
            let outcome = match fault {
                Some(why) => Outcome::Failed(why),
                None if changed => Outcome::Changed,
                None => Outcome::Unchanged,
            };
            (k.look_s, outcome)
        },
    )
}

pub struct Binds {
    /// Duty 8's task rows (the union view).
    pub rows: Rows,
    pub tell: Tell,
    pub close: super::liveseen::CloseAsks,
    pub global: std::path::PathBuf,
}

#[cfg(test)]
mod tests {
    use super::super::watch_test_support::{sink, Said};
    use super::*;
    use serde_json::json;

    fn row(id: &str, state: &str, age: f64, crit: Option<&str>, owner: &str) -> (String, Arc<Map<String, Value>>) {
        let mut m = Map::new();
        m.insert("id".into(), json!(id));
        m.insert("kind".into(), json!("task"));
        m.insert("state".into(), json!(state));
        m.insert("status".into(), json!(state));
        m.insert("title".into(), json!(format!("the {id} row")));
        m.insert("owner".into(), json!(owner));
        m.insert("by".into(), json!("seat-filer"));
        m.insert("priority".into(), json!("P2"));
        m.insert("created".into(), json!(1_000_000.0 - age));
        if let Some(c) = crit { m.insert("criteria".into(), json!([c])); }
        (id.to_owned(), Arc::new(m))
    }

    fn map(rows: Vec<(String, Arc<Map<String, Value>>)>) -> BTreeMap<String, Arc<Map<String, Value>>> {
        rows.into_iter().collect()
    }

    fn knobs() -> Knobs { Knobs { page: true, grace_s: 3600.0, look_s: 300.0 } }

    fn global() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!("c-notwhole-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst)));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // danger: reached-people: a row filed bare is told to its owner, or its filer while it has none, once an hour later, and never twice for one filing.
    #[test]
    fn a_bare_row_is_told_its_filer_once_an_hour_later_and_a_second_pass_tells_none() {
        let k = knobs();
        let global = global();
        let rows = map(vec![
            row("task/1", "open", 7200.0, None, "seat-a"),
            row("task/2", "open", 1800.0, None, "seat-a"),
            row("task/3", "open", 7200.0, Some("it works"), "seat-a"),
            row("task/4", "closed", 7200.0, None, "seat-a"),
            row("task/5", "open", 7200.0, None, ""),
        ]);
        let whole = not_whole_rows(&rows, &k, 1_000_000.0);
        assert_eq!(whole.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(), ["task/1", "task/5"], "an hour old and not whole, and no more");
        let (tell, said): (Tell, Said) = sink();
        let mut told = BTreeSet::new();
        let (sent, _) = pass(std::path::Path::new("/nonexistent-notwhole"), &rows, &whole, &[], &mut told, &tell, &At { close: &no_close(), global: &global, first: true }).unwrap();
        assert_eq!(sent.len(), 2, "each seat is told once");
        let to_of = |id: &str| said.lock().unwrap().iter().find(|(_, text, _)| text.contains(id)).cloned().expect("told");
        assert_eq!(to_of("task/5").0, "seat-filer", "a row without an owner: its filer may correct it");
        let (to, text, key) = to_of("task/1");
        assert_eq!((to.as_str(), key.as_str()), ("seat-a", "bones/not-whole-ask/seat-a@bones/not-whole/task/1@992800"), "its owner, not its filer, whom the program would refuse; and the rows it names");
        assert!(text.contains("fab task update task/1 --criterion TEXT"), "the same update command the door printed: {text}");
        let (sent2, _) = pass(std::path::Path::new("/nonexistent-notwhole"), &rows, &whole, &[], &mut told, &tell, &At { close: &no_close(), global: &global, first: true }).unwrap();
        assert!(sent2.is_empty(), "once per filing, never twice");
        let _ = said;
    }

    #[test]
    fn a_row_with_a_criterion_that_only_waits_for_a_day_is_not_told_not_whole() {
        let k = knobs();
        let (_id, mut waiting_map) = row("task/11", "open", 7200.0, Some("it works"), "seat-a");
        Arc::get_mut(&mut waiting_map).unwrap().insert("next".into(), json!("after 2027-01-03 land it"));
        let waiting = map(vec![("task/11".to_owned(), waiting_map)]);
        // The judge this pass reads before still calls it not whole, and with its own words for the date.
        let rules = crate::resident::offer::Rules::of_root(std::path::Path::new("/nonexistent-notwhole"));
        assert!(rules.not_ready_why(&waiting["task/11"], 1_000_000.0).unwrap().contains("waits for 2027-01-03"), "the date is what the old judge said");
        assert!(not_whole_rows(&waiting, &k, 1_000_000.0).is_empty(), "a wait for a day is not a hole");
        // A row without a criterion is told as today.
        let told = map(vec![row("task/12", "open", 7200.0, None, "seat-a")]);
        let whole = not_whole_rows(&told, &k, 1_000_000.0);
        assert_eq!(whole.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(), ["task/12"], "a row with no criterion is still told");
        assert_eq!(whole[0].why, "it does not say what done is", "the door's own words");
    }

    #[test]
    fn three_rows_are_one_message_and_the_ask_closes_when_all_are_whole() {
        let global = global();
        let mut zero = knobs();
        zero.grace_s = 0.0;
        let rows = map(vec![
            row("task/1", "open", 7200.0, None, "seat-a"),
            row("task/2", "open", 7200.0, None, "seat-a"),
            row("task/3", "open", 7200.0, None, "seat-a"),
        ]);
        let whole = not_whole_rows(&rows, &zero, 1_000_000.0);
        assert_eq!(whole.len(), 3, "three rows owed");
        let (tell, said): (Tell, Said) = sink();
        let mut told = BTreeSet::new();
        let (acked, asked): (super::super::liveseen::CloseAsks, std::sync::Arc<std::sync::Mutex<Vec<String>>>) = {
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink_seen = Arc::clone(&seen);
            // The real door acks only what its `over` says is over; this one records those, and no others.
            let door: super::super::liveseen::CloseAsks = Arc::new(move |seat: &str, over: &super::super::liveseen::Over<'_>| {
                if over("", "").is_some() { sink_seen.lock().unwrap().push(seat.to_owned()); }
                Ok(())
            });
            (door, seen)
        };
        let (sent, _) = pass(std::path::Path::new("/nonexistent-notwhole"), &rows, &whole, &[], &mut told, &tell, &At { close: &acked, global: &global, first: true }).unwrap();
        assert_eq!(sent.len(), 1, "ONE message for the seat, not one per row");
        let (to, text, _key) = said.lock().unwrap()[0].clone();
        assert_eq!(to.as_str(), "seat-a");
        for id in ["task/1", "task/2", "task/3"] {
            assert!(text.contains(&format!("fab task update {id} --criterion TEXT")), "every row is named with its way to make it whole: {text}");
        }
        assert!(text.contains("Done is"), "the message says what done is: {text}");
        let (sent2, _) = pass(std::path::Path::new("/nonexistent-notwhole"), &rows, &whole, &[], &mut told, &tell, &At { close: &acked, global: &global, first: true }).unwrap();
        assert!(sent2.is_empty(), "once per filing, never twice");
        assert!(acked_seen(&asked).is_empty(), "a row still not whole keeps the ask");
        // Every row whole now: the ask is acked once, and the ask key leaves `told` with it.
        let (sent3, _) = pass(std::path::Path::new("/nonexistent-notwhole"), &rows, &[], &[], &mut told, &tell, &At { close: &acked, global: &global, first: true }).unwrap();
        assert!(sent3.is_empty(), "nothing owed, nothing said");
        assert_eq!(acked_seen(&asked), ["seat-a"], "all whole, the ask is closed once");
        assert!(!told.iter().any(|key| key.starts_with(ASK)), "the closed ask leaves told");
    }

    #[test]
    fn an_empty_told_closes_the_ask_sent_before_the_start_and_leaves_a_seat_that_still_ows() {
        let global = global();
        let mut zero = knobs();
        zero.grace_s = 0.0;
        let rows = map(vec![
            row("task/1", "open", 7200.0, None, "seat-a"),
            row("task/2", "open", 7200.0, None, "seat-b"),
        ]);
        let whole = not_whole_rows(&rows, &zero, 1_000_000.0);
        assert_eq!(whole.len(), 2, "both rows owed before the start");
        let (tell, _said): (Tell, Said) = sink();
        let (acked, asked): (super::super::liveseen::CloseAsks, std::sync::Arc<std::sync::Mutex<Vec<String>>>) = {
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink_seen = Arc::clone(&seen);
            // The real door acks only what its `over` says is over; this one records those, and no others.
            let door: super::super::liveseen::CloseAsks = Arc::new(move |seat: &str, over: &super::super::liveseen::Over<'_>| {
                if over("", "").is_some() { sink_seen.lock().unwrap().push(seat.to_owned()); }
                Ok(())
            });
            (door, seen)
        };
        let mut told = BTreeSet::new();
        let (sent, _) = pass(std::path::Path::new("/nonexistent-notwhole"), &rows, &whole, &[], &mut told, &tell, &At { close: &acked, global: &global, first: true }).unwrap();
        assert_eq!(sent.len(), 2, "one ask to each seat before the start");
        assert!(acked_seen(&asked).is_empty(), "a seat whose row still owes keeps its ask");
        // A release: the process starts again with an EMPTY `told`, and seat-a's row now reads whole.
        let whole_now = map(vec![
            row("task/1", "open", 7200.0, Some("it works"), "seat-a"),
            row("task/2", "open", 7200.0, None, "seat-b"),
        ]);
        let whole = not_whole_rows(&whole_now, &zero, 1_000_000.0);
        assert_eq!(whole.len(), 1, "seat-b alone still owes");
        let mut told = BTreeSet::new();
        let (_sent, _) = pass(std::path::Path::new("/nonexistent-notwhole"), &rows, &whole, &[], &mut told, &tell, &At { close: &acked, global: &global, first: true }).unwrap();
        assert_eq!(acked_seen(&asked), ["seat-a"], "the ask of the seat whose row is whole closes across the start");
        assert!(told.iter().any(|key| key.starts_with(&format!("{ASK}seat-b@"))), "the seat that still owes keeps its ask");
        // The teeth: the keys the start wiped are the ones the pass kept, so the next start reads them back.
        let mut read = BTreeSet::new();
        read_told(&global, &mut read).unwrap();
        assert_eq!(read, told, "what a start wiped, the next start reads back");
    }

    /// A door that acks nothing: the tests that are not about the close.
    fn no_close() -> super::super::liveseen::CloseAsks { Arc::new(|_, _| Ok(())) }

    fn acked_seen(seen: &std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Vec<String> {
        seen.lock().unwrap().clone()
    }

    // The tooth: with the grace at zero the hour-old and the half-hour-old rows alike are told; a judge that
    // reads whole (a criterion) or a row ended is told nothing. Plant the fault back (grace ignored) and the
    // first pass tells three, not one.
    #[test]
    fn the_grace_is_the_hour_and_the_whole_judge_is_the_one_the_door_reads() {
        let rows = map(vec![
            row("task/1", "open", 7200.0, None, "seat-a"),
            row("task/2", "open", 1800.0, None, "seat-a"),
        ]);
        assert_eq!(not_whole_rows(&rows, &knobs(), 1_000_000.0).len(), 1, "the half-hour-old row is not told yet");
        let mut zero = knobs();
        zero.grace_s = 0.0;
        assert_eq!(not_whole_rows(&rows, &zero, 1_000_000.0).len(), 2, "at zero grace both are told");
    }
}
