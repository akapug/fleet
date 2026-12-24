//! A task row parked on the owner's decision that goes late (the owner-ask rows On You draws): the lead hears of it once.
//!
//! THE CLASS: an owner-ask card did not say whose move it was, so a row waiting on the owner looked like agent work and
//! went a day late with nobody told. The page (fleetd-console On You) now says "waiting on you since <when>"; this pass
//! tells the project's lead once per row per lateness, so the lead can tell the owner, move the date, or close the row.
//!
//! WHOSE MOVE: the one copy is `fleetd_infra::owner_wait::waits_on_owner` over the row's own `next`, `note` and last
//! `clock_move.because`, with the phrases of `console.owner_wait_phrases`. An owner-ask row is one carrying
//! `console.owner_ask_label`. No field is added to the task record.
//!
//!   tick `owner-wait`  every `tasks.owner_wait.look_s`: duty 8's task rows; each open owner-ask row that waits on the owner
//!                      and is past its due by `tasks.owner_wait.grace_s` is one keyed DM to the project's lead
//!                      (`Tasks::project_lead`), through the delivery the other resident passes use.
//!
//! ONCE PER LATENESS: the page's key is the row and its due (`bones/owner-wait/<row>@<due>`) and its words carry no
//! clock, so a restart's repeat is the same keyed row the chat refuses to write twice; this process also remembers what
//! it sent. A row given a new due is a new lateness and pages once more.
//!
//! OFF: `tasks.owner_wait.page` false (the rollback), or `tasks.owner_wait.grace_s` and the rows' own words.

use super::{secs, values, Rows, Tell};
use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_bones::Bones;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

pub const TICK: &str = "timer:kernel:tick:owner-wait";
pub const PAGE: &str = "tasks.owner_wait.page";
pub const GRACE_S: &str = "tasks.owner_wait.grace_s";
pub const GRACE_S_DEFAULT: f64 = 3600.0;
pub const LOOK_S: &str = "tasks.owner_wait.look_s";
pub const LOOK_S_DEFAULT: f64 = 300.0;
/// The console keys the page and this pass both read, so the two never disagree on what an owner's ask is.
const LABEL: &str = "console.owner_ask_label";
pub(super) const PHRASES: &str = "console.owner_wait_phrases";

/// A row ended by its `state`.
const ENDED: [&str; 4] = ["closed", "done", "archived", "abandoned"];

/// The project's lead seat, or why none (`Tasks::project_lead`).
pub type LeadOf = super::rowclock::LeadOf;

pub struct Binds {
    pub rows: Rows,
    pub lead: LeadOf,
    pub tell: Tell,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Knobs {
    pub page: bool,
    pub grace_s: f64,
    pub look_s: f64,
    pub label: String,
    pub owner: String,
    pub phrases: Vec<String>,
}

impl Knobs {
    pub fn of(v: &Map<String, Value>) -> Self {
        let num = |k: &str, d: f64| v.get(k).and_then(Value::as_f64).filter(|x| x.is_finite()).unwrap_or(d);
        let phrases = match v.get(PHRASES).and_then(Value::as_array) {
            Some(a) => a.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
            None => fleetd_infra::owner_wait::DEFAULT_PHRASES.iter().map(|s| (*s).to_owned()).collect(),
        };
        Self {
            page: v.get(PAGE).and_then(Value::as_bool).unwrap_or(true),
            grace_s: num(GRACE_S, GRACE_S_DEFAULT).max(0.0),
            look_s: num(LOOK_S, LOOK_S_DEFAULT).max(1.0),
            label: v.get(LABEL).and_then(Value::as_str).unwrap_or("owner-ask").trim().to_owned(),
            owner: fleetd_infra::owner_wait::owner_name(v),
            phrases,
        }
    }
}

/// One owner-ask row waiting on the owner and past its due by the grace.
#[derive(Clone, Debug, PartialEq)]
pub struct Late {
    pub id: String,
    pub project: String,
    pub title: String,
    pub due: f64,
}

impl Late {
    /// The page's key: the row and the due it missed, so a new due is a new lateness.
    fn key(&self) -> String {
        format!("bones/owner-wait/{}@{}", self.id, self.due as i64)
    }
}

/// Whether `row` carries the owner's ask, by the label `Knobs::label` names; a blank label marks none.
pub fn is_owner_ask(row: &Map<String, Value>, label: &str) -> bool {
    !label.is_empty() && row.get("labels").and_then(Value::as_array).is_some_and(|ls| ls.iter().filter_map(Value::as_str).any(|l| l == label))
}

/// Each open owner-ask row that waits on the owner and is late by the grace at `now`, by id.
pub fn late_waiting(rows: &BTreeMap<String, Arc<Map<String, Value>>>, k: &Knobs, now: f64) -> Vec<Late> {
    let mut out = Vec::new();
    for (id, row) in rows {
        let text = |f: &str| row.get(f).and_then(Value::as_str).map(str::trim).unwrap_or("");
        if ENDED.contains(&text("state")) || ENDED.contains(&text("status")) { continue; }
        let Some(due) = row.get("due").and_then(Value::as_f64).filter(|d| d.is_finite() && *d > 0.0) else { continue };
        let val = Value::Object((**row).clone());
        if (!is_owner_ask(row, &k.label) && !fleetd_infra::owner_wait::marked_waits_on_owner(&val)) || now - due < k.grace_s { continue; }
        if !fleetd_infra::owner_wait::waits_on_owner(&val, &k.owner, &k.phrases) { continue; }
        out.push(Late { id: id.clone(), project: text("project").to_owned(), title: text("title").to_owned(), due });
    }
    out
}

fn stamp(epoch: f64) -> String {
    fleetd_infra::time::UtcTimestamp::from_unix_parts(epoch as i64, 0)
        .map_or_else(|| "?".into(), |t| format!("{}Z", &t.format_utc_seconds()[..16]))
}

/// One pass: page the lead of each late waiting row not yet paged. `told` holds the keys already sent by this process and
/// is pruned to the rows still late. Returns the keys paged now; a page that did not leave is tried again next pass.
pub fn pass(late: &[Late], owner: &str, told: &mut BTreeSet<String>, lead_of: &LeadOf, tell: &Tell) -> Result<Vec<String>, String> {
    told.retain(|key| late.iter().any(|l| &l.key() == key));
    let (mut sent, mut failed) = (Vec::new(), Vec::new());
    let todo: Vec<&Late> = late.iter().filter(|l| !told.contains(&l.key())).collect();
    for l in todo {
        let lead = match lead_of(&l.project) {
            Ok(s) if !s.trim().is_empty() => s,
            Ok(_) => { failed.push(format!("{}: {} names no lead", l.id, l.project)); continue; }
            Err(why) => { failed.push(format!("{}: the lead did not read ({why})", l.id)); continue; }
        };
        let text = format!(
            "[ACT] @{lead} {} row {} ({}) waits on {owner} and was due {}: it sits late on his On You page as waiting on him. \
             Tell him it is late, or move its date with the reason, or close it. fab task show {}",
            if l.project.is_empty() { "a" } else { l.project.as_str() }, l.id, l.title, stamp(l.due), l.id);
        match tell(&lead, &text, &l.key()) {
            Ok(()) => { told.insert(l.key()); sent.push(l.key()); }
            // The key is already a row written with these words: it was delivered before a restart.
            Err(why) if why.starts_with(fleetd_bones::bnw::REUSED) => { told.insert(l.key()); }
            Err(why) => failed.push(format!("{}: page undelivered ({why})", l.id)),
        }
    }
    if failed.is_empty() { Ok(sent) } else { Err(failed.join("; ")) }
}

struct Look {
    rows: Rows,
    root: PathBuf,
    lead: LeadOf,
    tell: Tell,
    told: BTreeSet<String>,
}

impl Body for Look {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let k = Knobs::of(&values(&self.root));
        ctx.wake_in(super::safe_duration(k.look_s));
        if !k.page { self.told.clear(); return Outcome::Unchanged; }
        let rows = match (self.rows)() {
            Ok(r) => r,
            Err(why) => return Outcome::Failed(format!("the task rows did not read ({why})")),
        };
        let late = late_waiting(&rows, &k, secs(ctx.now));
        match pass(&late, &k.owner, &mut self.told, &self.lead, &self.tell) {
            Ok(sent) if sent.is_empty() => Outcome::Unchanged,
            Ok(_) => Outcome::Changed,
            Err(why) => Outcome::Failed(why),
        }
    }
}

/// Mount the tick.
pub fn mount(bones: &Bones, binds: Binds) -> Result<(), String> {
    let root = bones.state_root().to_path_buf();
    let k = Knobs::of(&values(&root));
    bones.mount(
        TICK,
        Mount {
            inputs: Vec::new(),
            due_in: Some(super::safe_duration(k.look_s)),
            at_start: false,
            doc: "each open owner-ask task row whose own words say the owner must act and that is past its due by tasks.owner_wait.grace_s pages its project's lead once per lateness".into(),
            body: Box::new(Look { rows: binds.rows, root, lead: binds.lead, tell: binds.tell, told: BTreeSet::new() }),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    fn row(id: &str, due: f64, label: &str, because: &str) -> (String, Arc<Map<String, Value>>) {
        let Value::Object(m) = json!({"id": id, "state": "active", "project": "proj-a", "title": format!("the {id} ask"),
            "labels": [label], "due": due, "next": "an agent step", "clock_move": {"because": because}}) else { unreachable!() };
        (id.to_owned(), Arc::new(m))
    }

    fn knobs() -> Knobs {
        Knobs { page: true, grace_s: 600.0, look_s: 300.0, label: "test-ask".into(), owner: "quinn".into(),
                phrases: fleetd_infra::owner_wait::DEFAULT_PHRASES.iter().map(|s| (*s).to_owned()).collect() }
    }

    fn lead() -> LeadOf { Arc::new(|p: &str| Ok(format!("{p}-lead"))) }

    type Said = Arc<Mutex<Vec<(String, String, String)>>>;

    fn sink() -> (Tell, Said) {
        let said: Said = Arc::default();
        let log = Arc::clone(&said);
        (Arc::new(move |to: &str, text: &str, key: &str| { log.lock().unwrap().push((to.into(), text.into(), key.into())); Ok(()) }), said)
    }

    #[test]
    fn a_late_row_waiting_on_the_owner_pages_the_lead_once_and_a_second_pass_pages_none() {
        let now = 1_000_000.0;
        let rows: BTreeMap<_, _> = [
            row("task/1", now - 7200.0, "test-ask", "waits on quinn watching the film"),
            row("task/2", now - 7200.0, "test-ask", "waits on the build"),
            row("task/3", now - 60.0, "test-ask", "waits on quinn choosing"),
            row("task/4", now - 7200.0, "other", "waits on quinn choosing"),
        ].into_iter().collect();
        let (tell, said) = sink();
        let late = late_waiting(&rows, &knobs(), now);
        assert_eq!(late.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(), ["task/1"], "only the late owner-wait row: {late:?}");
        let mut told = BTreeSet::new();
        assert_eq!(pass(&late, "quinn", &mut told, &lead(), &tell).unwrap().len(), 1);
        assert!(pass(&late, "quinn", &mut told, &lead(), &tell).unwrap().is_empty(), "a second pass pages none");
        assert_eq!(said.lock().unwrap().len(), 1, "exactly one page: {:?}", said.lock().unwrap());
        assert_eq!(said.lock().unwrap()[0].0, "proj-a-lead");
        assert!(said.lock().unwrap()[0].2.starts_with("bones/owner-wait/task/1@"));
        // A restart is a fresh memory: the same words under the same key are the row the chat already holds.
        let mut fresh = BTreeSet::new();
        assert_eq!(pass(&late, "quinn", &mut fresh, &lead(), &tell).unwrap().len(), 1);
        let said = said.lock().unwrap();
        assert_eq!((said[0].1.as_str(), said[0].2.as_str()), (said[1].1.as_str(), said[1].2.as_str()), "the same words under the same key on a restart: {said:?}");
    }

    #[test]
    fn a_new_due_is_a_new_lateness_and_an_undelivered_page_is_tried_again() {
        let now = 1_000_000.0;
        let (tell, said) = sink();
        let mut told = BTreeSet::new();
        let first = late_waiting(&[row("task/1", now - 7200.0, "test-ask", "waits on quinn")].into_iter().collect(), &knobs(), now);
        pass(&first, "quinn", &mut told, &lead(), &tell).unwrap();
        let moved = late_waiting(&[row("task/1", now - 3600.0, "test-ask", "waits on quinn")].into_iter().collect(), &knobs(), now);
        pass(&moved, "quinn", &mut told, &lead(), &tell).unwrap();
        assert_eq!(said.lock().unwrap().len(), 2, "a moved due pages once more");
        let nope: Tell = Arc::new(|_, _, _| Err("no door".into()));
        let mut told = BTreeSet::new();
        assert!(pass(&first, "quinn", &mut told, &lead(), &nope).is_err());
        assert!(told.is_empty(), "an undelivered page is not remembered as sent");
    }

    #[test]
    fn the_pager_is_off_and_on_by_its_setting_and_its_grace_is_a_setting() {
        let Value::Object(v) = json!({"tasks.owner_wait.page": false, "tasks.owner_wait.grace_s": 90.0}) else { unreachable!() };
        let k = Knobs::of(&v);
        assert!(!k.page);
        assert_eq!(k.grace_s, 90.0);
        let d = Knobs::of(&Map::new());
        assert!(d.page && d.grace_s == GRACE_S_DEFAULT && d.label == "owner-ask");
    }
}
