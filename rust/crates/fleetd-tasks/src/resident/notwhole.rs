//! THE CLASS: a row filed without `--criterion` or `--ref` was told at the door (`verbs::add`'s "to make it whole"
//! line) and then left: nothing told the filer an hour later if the row was still not whole, and an active row
//! whose work had gone stale (`runnext.began_stale_h`: no lane, helper, commit or comment younger than it) held
//! "active" for ever, because the ONE reader of began (`rowclock::began_cutoff`/`started`) had no writer behind
//! it — its only consumer was `handoff.rs`, which refuses a handoff and moves nothing.
//!
//!   tick `not-whole`  every `tasks.not_whole.look_s`: duty 8's task rows; each open row a hour or more old that
//!   the ONE whole judge (`Rules::not_ready_why`, the same one `verbs::add`'s door line reads)
//!   still holds not whole is told to its filer once per filing, with the same update command
//!   the door printed; and each active row whose began no longer holds (`rowclock::began_cutoff`
//!   over `runnext.began_stale_h`, judged by `rowclock::started`) is written back to open, the
//!   reopen stamped and counted like every other append.
//!
//! ONCE PER FILING: the tell's key is the row and its filing (`bones/not-whole/<row>@<filed>`), the keyed delivery
//! the other resident passes use; a row made whole stops being told, and a new filing is a new tell.
//!
//! NOTHING IS REFUSED: a row that did not read is UNKNOWN and tried again next pass; a row whose state moved under
//! the write is not written (the write answers the said form); a row of a routed ledger is left alone, as `reopen`
//! leaves it. P0 rows and `runnext.began_stale_h` of 0 never reopen: `began_cutoff` names no cutoff for them.
//!
//! OFF: `tasks.not_whole.page` false (the rollback).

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
pub const GRACE_S: &str = "tasks.not_whole.grace_s";
pub const GRACE_S_DEFAULT: f64 = 3600.0;
pub const LOOK_S: &str = "tasks.not_whole.look_s";
pub const LOOK_S_DEFAULT: f64 = 300.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Knobs {
    pub page: bool,
    pub grace_s: f64,
    pub look_s: f64,
}

impl Knobs {
    pub fn of(v: &Map<String, Value>) -> Self {
        let num = |k: &str, d: f64| v.get(k).and_then(Value::as_f64).filter(|x| x.is_finite()).unwrap_or(d);
        Self {
            page: v.get(PAGE).and_then(Value::as_bool).unwrap_or(false), // as the catalogue ships it: an off that equals the default is stored as nothing
            grace_s: num(GRACE_S, GRACE_S_DEFAULT).max(0.0),
            look_s: num(LOOK_S, LOOK_S_DEFAULT).max(1.0),
        }
    }
}

/// One row the ONE whole judge still holds not whole, an hour or more after its filing.
#[derive(Clone, Debug, PartialEq)]
pub struct NotWhole {
    pub id: String,
    pub filer: String,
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

/// Each open row a `k.grace_s` or more old whose own words the whole judge still holds not whole.
/// The judge is `Rules::not_ready_why`, the ONE reader `verbs::add`'s door line and the mover read; nothing new.
pub fn not_whole_rows(
    rows: &BTreeMap<String, Arc<Map<String, Value>>>,
    rules: &crate::resident::offer::Rules,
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
        let Some(why) = rules.not_ready_why(row, now) else { continue };
        let filer = row.get("by").and_then(Value::as_str).unwrap_or("").trim().to_owned();
        if filer.is_empty() { continue; }
        let title: String = row.get("title").and_then(Value::as_str).unwrap_or("").chars().take(120).collect();
        out.push(NotWhole { id: id.clone(), filer, title, filed, why });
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
            _ => super::rowclock::started_with_grants(root, None, row, Some(cutoff), index.as_ref()),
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

/// One pass: tell each still-not-whole row's filer once per filing, and write each began-stale active row back to
/// open. `told` holds the keys already sent by this process and is pruned to the rows still not whole. A page
/// that did not leave is tried again next pass; a write that did not land fails the pass and is tried again.
pub fn pass(
    root: &std::path::Path,
    whole: &[NotWhole],
    stale: &[Stale],
    told: &mut BTreeSet<String>,
    tell: &Tell,
) -> Result<(Vec<String>, Vec<String>), String> {
    told.retain(|key| whole.iter().any(|n| &n.key() == key));
    let (mut sent, mut failed) = (Vec::new(), Vec::new());
    let todo: Vec<&NotWhole> = whole.iter().filter(|n| !told.contains(&n.key())).collect();
    for n in todo {
        let text = format!(
            "[ACT] @{} your row {} ({}) is still not whole an hour after it was filed {}: {}. \
             To make it whole: fab task update {} --criterion TEXT --ref PATH --because TEXT.",
            n.filer, n.id, n.title, stamp_minute(n.filed), n.why, n.id);
        match tell_once(tell, told, &n.filer, &text, n.key(), &n.id) {
            Ok(Some(key)) => sent.push(key),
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
    if failed.is_empty() { Ok((sent, reopened)) } else { Err(failed.join("; ")) }
}

/// Write one began-stale active row back to open, under the custody store's writer lock and the record's writer
/// lock, stamped `reopen` like every other append (the shape `reopen.rs` rules: the status decides, the close's
/// object stays). False: the row's state moved under the call (the said form answers, nothing is written).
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
    let Binds { rows, tell } = binds;
    mount_row_watch(
        bones,
        TICK,
        "each open task row an hour or more old the whole judge still holds not whole is told to its filer once per filing, and each active row whose began no longer holds (runnext.began_stale_h) reads open again",
        k.look_s,
        move |root, now, told| {
            let k = Knobs::of(&values_arc(root));
            if !k.page { told.clear(); return (k.look_s, Outcome::Unchanged); }
            let rows = match rows() {
                Ok(r) => r,
                Err(why) => return (k.look_s, Outcome::Failed(format!("the task rows did not read ({why})"))),
            };
            let rules = crate::resident::offer::Rules::of_root(root);
            let whole = not_whole_rows(&rows, &rules, &k, now);
            let stale = match began_stale_rows(root, &rows, now) {
                Ok(stale) => stale,
                Err(why) => return (k.look_s, Outcome::Failed(format!("began did not read ({why})"))),
            };
            let outcome = match pass(root, &whole, &stale, told, &tell) {
                Ok((sent, reopened)) if sent.is_empty() && reopened.is_empty() => Outcome::Unchanged,
                Ok(_) => Outcome::Changed,
                Err(why) => Outcome::Failed(why),
            };
            (k.look_s, outcome)
        },
    )
}

pub struct Binds {
    /// Duty 8's task rows (the union view).
    pub rows: Rows,
    pub tell: Tell,
}

#[cfg(test)]
mod tests {
    use super::super::watch_test_support::{sink, Said};
    use super::*;
    use serde_json::json;

    fn row(id: &str, state: &str, age: f64, crit: Option<&str>, by: &str) -> (String, Arc<Map<String, Value>>) {
        let mut m = Map::new();
        m.insert("id".into(), json!(id));
        m.insert("kind".into(), json!("task"));
        m.insert("state".into(), json!(state));
        m.insert("status".into(), json!(state));
        m.insert("title".into(), json!(format!("the {id} row")));
        m.insert("owner".into(), json!("seat-worker"));
        m.insert("by".into(), json!(by));
        m.insert("priority".into(), json!("P2"));
        m.insert("created".into(), json!(1_000_000.0 - age));
        if let Some(c) = crit { m.insert("criteria".into(), json!([c])); }
        (id.to_owned(), Arc::new(m))
    }

    fn map(rows: Vec<(String, Arc<Map<String, Value>>)>) -> BTreeMap<String, Arc<Map<String, Value>>> {
        rows.into_iter().collect()
    }

    fn knobs() -> Knobs { Knobs { page: true, grace_s: 3600.0, look_s: 300.0 } }

    // danger: reached-people: a row filed bare is told to its filer once an hour later, and never twice for one filing.
    #[test]
    fn a_bare_row_is_told_its_filer_once_an_hour_later_and_a_second_pass_tells_none() {
        let k = knobs();
        let rules = crate::resident::offer::Rules::of_root(std::path::Path::new("/nonexistent-notwhole"));
        let rows = map(vec![
            row("task/1", "open", 7200.0, None, "seat-a"),
            row("task/2", "open", 1800.0, None, "seat-a"),
            row("task/3", "open", 7200.0, Some("it works"), "seat-a"),
            row("task/4", "closed", 7200.0, None, "seat-a"),
        ]);
        let whole = not_whole_rows(&rows, &rules, &k, 1_000_000.0);
        assert_eq!(whole.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(), ["task/1"], "an hour old and not whole, and no more");
        let (tell, said): (Tell, Said) = sink();
        let mut told = BTreeSet::new();
        let (sent, _) = pass(std::path::Path::new("/nonexistent-notwhole"), &whole, &[], &mut told, &tell).unwrap();
        assert_eq!(sent.len(), 1, "the filer is told once");
        let (to, text, key) = said.lock().unwrap()[0].clone();
        assert_eq!((to.as_str(), key.as_str()), ("seat-a", "bones/not-whole/task/1@992800"), "the filer and the filing key");
        assert!(text.contains("fab task update task/1 --criterion TEXT"), "the same update command the door printed: {text}");
        let (sent2, _) = pass(std::path::Path::new("/nonexistent-notwhole"), &whole, &[], &mut told, &tell).unwrap();
        assert!(sent2.is_empty(), "once per filing, never twice");
        let _ = said;
    }

    // The tooth: with the grace at zero the hour-old and the half-hour-old rows alike are told; a judge that
    // reads whole (a criterion) or a row ended is told nothing. Plant the fault back (grace ignored) and the
    // first pass tells three, not one.
    #[test]
    fn the_grace_is_the_hour_and_the_whole_judge_is_the_one_the_door_reads() {
        let rules = crate::resident::offer::Rules::of_root(std::path::Path::new("/nonexistent-notwhole"));
        let rows = map(vec![
            row("task/1", "open", 7200.0, None, "seat-a"),
            row("task/2", "open", 1800.0, None, "seat-a"),
        ]);
        assert_eq!(not_whole_rows(&rows, &rules, &knobs(), 1_000_000.0).len(), 1, "the half-hour-old row is not told yet");
        let mut zero = knobs();
        zero.grace_s = 0.0;
        assert_eq!(not_whole_rows(&rows, &rules, &zero, 1_000_000.0).len(), 2, "at zero grace both are told");
    }
}
