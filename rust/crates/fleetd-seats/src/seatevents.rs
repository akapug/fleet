//! The resident seat-events producer: one #seats row per seat incident, addressed to the seat's project lead (gen3
//! `fleetd/seatevents.py`, moved from gen 1's fleet/seatevents.py, task/3876).
//!
//! THE RULE. A seat that reads CRASHED (its program vanished while it was expected to be awake) or STUCK (a turn that is not
//! moving) is an incident, and so is a seat that has read Working with no live listener for `seatevents.deaf_turn_s` (its
//! turn ends with nothing armed to wake it; a hookless seat, woken only through its pane, owes no waiter and is never
//! deaf). Each is posted ONCE per incident, keyed on the seat and the instant this producer first saw its state (a stall
//! the pane-progress clock dated keeps that instant), so a re-poll of the same dead seat posts nothing and a seat that
//! comes back and dies again is a new incident. The row is addressed to the first live name in the seat's paging order
//! (duty 2's one walk, each name through its rest or rename stand-in, down to `seats.integrator_seat`), never to the dead
//! seat itself, and names the verb that brings it back.
//!
//! WHAT IT DOES NOT DO. It never resumes, spawns or types into a pane: the row is the report, the lead's act the cure. It
//! posts nothing for a standing-archived seat, and nothing when no name in the paging order reads: an unaddressed row wakes
//! nobody, so the incident stays owed, the pass says so (the front's clock reads it failed), and the next pass tries again. A stuck or deaf seat also reaches the owner as one
//! `seat-stall` push, once per incident, through [`Seams::push`] when an owner channel is bound.
//!
//! THE `alive.teammates` GATE lives in [`Owner::pass_once`], not only on the clock: a manual pass is the same wake to the
//! same teammate. An unreadable switch is off.

use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub const SENDER: &str = "seat-events";
/// The verdicts this producer reports (gen3 `REPORTED`); `Gone` is a retirement, not a crash.
pub const REPORTED: [&str; 2] = [crate::state::CRASHED, crate::state::STUCK];
/// A seat reading Working with no live listener past `seatevents.deaf_turn_s`: its own kind, its clock this producer's.
pub const DEAF: &str = "deaf-turn";
/// The kinds that also reach the owner (owner 11-26), as one push each of kind [`PUSH_KIND`].
pub const OWNER_PAGED: [&str; 2] = [crate::state::STUCK, DEAF];
/// The owner push's kind, which `notify.phone_kinds` decides (gen3 `PUSH_KIND`).
pub const PUSH_KIND: &str = "seat-stall";
/// The state file under the fleet global dir, gen 1's own name.
pub const STATE_NAME: &str = "seat-events.json";
const V: u64 = 1;
/// An incident nothing closed is kept this long, as gen 1 kept it.
pub const KEEP_S: f64 = 7.0 * 86_400.0;

/// One seat's state as the seat domain's one verdict reads it, with the facts this producer asks of it.
#[derive(Clone, Debug, Default)]
pub struct SeatRead {
    pub state: String,
    pub reason: String,
    /// The `saved` fact is exactly false (nothing saved to resume): the relaunch is a spawn, not a resume.
    pub saved_false: bool,
    /// The `listener` fact reads `none`.
    pub no_listener: bool,
    /// The `hookless` fact is exactly true (only its pane wakes it).
    pub hookless: bool,
    /// The relaunch that ends a turn that is not moving, as its family takes it ([`crate::relaunchstop::at_once`]).
    pub at_once: String,
}

/// What the producer reads and writes through: the seat domain, the authored lead, the room, the owner channel.
pub trait Seams {
    fn names(&self) -> Vec<String>;
    fn record(&self, seat: &str) -> Option<Map<String, Value>>;
    fn verdict(&self, seat: &str, now: f64) -> Result<SeatRead, String>;
    /// When this seat's pane last showed something new (gen3 `state.stalled_since`), when a read has held it.
    fn stalled_since(&self, seat: &str) -> Option<f64>;
    /// The seat has a standing archive record (one not ended).
    fn archived(&self, seat: &str) -> bool;
    /// The seat's paging order, best first (gen3 ops.py `lead_candidates`: its room project's lead, the outbox project's
    /// lead, `seats.integrator_seat`), every name ALREADY resolved through its rest or rename stand-in: a rested or
    /// archived lead is never offered by its own name (a row to it would spend the episode on a seat that reads nothing).
    /// A name that does not read is left out, never guessed.
    fn leads(&self, seat: &str, record: &Map<String, Value>) -> Vec<String>;
    /// One row into `room`; Ok(true) when it was written.
    fn post(&self, room: &str, text: &str, key: &str) -> Result<bool, String>;
    /// One owner push of kind `seat-stall`; None when no owner channel is bound here.
    fn push(&self, body: &str, title: &str, reference: &str) -> Option<Result<bool, String>>;
}

/// The settings one pass reads (gen3's keys, read at each pass).
#[derive(Clone, Debug)]
pub struct Config {
    pub room: String,
    pub deaf_turn_s: f64,
    /// `alive.teammates`; None when it does not read (then off).
    pub teammates: Option<bool>,
}

/// One found incident (gen3 `scan`'s tuple).
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub seat: String,
    pub state: String,
    pub since: Value,
    pub relaunch: String,
    pub lead: Option<String>,
    pub kind: String,
    pub reason: String,
}

/// What one pass did (gen3 `pass_once`'s report).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub posted: Vec<String>,
    pub owed: Vec<String>,
    pub paged: Vec<String>,
    pub crashed: Vec<String>,
    pub stuck: Vec<String>,
    pub deaf: Vec<String>,
    pub disabled: Option<String>,
}

pub fn state_path(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join(STATE_NAME)
}

fn epoch_ts(at: f64) -> String {
    if !at.is_finite() {
        return "?".into();
    }
    UtcTimestamp::from_unix_parts(at.floor() as i64, 0).map_or_else(|| "?".into(), UtcTimestamp::format_utc_seconds)
}

/// A since value as gen3's `"%s"` spells it: text as itself, a number as Python's float/int repr.
fn spell(since: &Value) -> String {
    match since {
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_f64() => {
            let x = n.as_f64().unwrap_or(0.0);
            if x.fract() == 0.0 && x.abs() < 1e16 { format!("{x:.1}") } else { format!("{x}") }
        }
        Value::Number(n) => n.to_string(),
        Value::Null => "unknown".into(),
        other => other.to_string(),
    }
}

/// gen3 `incident_key`: one incident per seat per instant its state began; a crash keeps its old key shape.
pub fn incident_key(seat: &str, since: &Value, kind: &str) -> String {
    let key = format!("{seat}@{}", spell(since));
    if kind == crate::state::CRASHED { key } else { format!("{key}#{kind}") }
}

fn when(since: &Value) -> String {
    match since {
        Value::Number(n) => epoch_ts(n.as_f64().unwrap_or(0.0)),
        Value::String(s) if !s.is_empty() => s.clone(),
        _ => "an unrecorded time".into(),
    }
}

/// The arrest inside a Stuck reason (gen3 `_open_tool`): a turn held by one open tool call or one foreground subagent.
pub fn open_tool(reason: &str) -> Option<&str> {
    ["one foreground subagent", "one open tool call"].iter().find_map(|lead| reason.find(lead).map(|at| &reason[at..]))
}

/// The #seats row (gen3 `row_text`): what is wrong, since when, who it is addressed to, and the verb that brings it back.
pub fn row_text(f: &Found, lead: &str) -> String {
    let seat = &f.seat;
    if f.kind == crate::state::STUCK {
        if let Some(arrest) = open_tool(&f.reason) {
            return format!("@{lead} SEAT ARRESTED: {seat} has had {arrest}");
        }
        let why = if f.reason.is_empty() { "its turn is jammed" } else { &f.reason };
        return format!("@{lead} SEAT STUCK: {seat} has been in a turn that is not moving since {} ({why}). Restart it: {}", when(&f.since), f.relaunch);
    }
    if f.kind == DEAF {
        let why = if f.reason.is_empty() { "no live waiter of this seat" } else { &f.reason };
        return format!("@{lead} SEAT DEAF IN ITS TURN: {seat} has read Working with no live listener since {}, so when this turn ends nothing wakes it ({why}). Read its pane (fleet seat where {seat}), then post to it or relaunch it", when(&f.since));
    }
    format!("@{lead} SEAT CRASHED: {seat} is {} since {} (its program is gone while it was expected to be awake). Relaunch: {}", f.state, when(&f.since), f.relaunch)
}

/// The state file (gen3 `load`): an unreadable or foreign file is empty, never a crash.
pub fn load(path: &Path) -> Map<String, Value> {
    // fail-open-allow: gen3 seatevents.load: an unreadable state file is an empty one, never a crash of the pass
    let doc = fleetd_infra::fs::read_regular(path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let mut doc = match doc {
        Some(Value::Object(m)) if m.get("v").and_then(Value::as_u64) == Some(V) && m.get("incidents").is_some_and(Value::is_object) => m,
        _ => {
            let mut m = Map::new();
            m.insert("v".into(), json!(V));
            m.insert("incidents".into(), json!({}));
            m
        }
    };
    for part in ["watching", "pushed", "down"] {
        if !doc.get(part).is_some_and(Value::is_object) {
            doc.insert(part.into(), json!({}));
        }
    }
    doc
}

/// Write the ledger, dropping incidents and pushes older than [`KEEP_S`] (gen3 `save`); atomic.
pub fn save(path: &Path, doc: &Map<String, Value>, now: f64) -> Result<(), String> {
    if !now.is_finite() {
        return Err("seat-events timestamp is not finite".into());
    }
    let num = |v: &Value| v.as_f64().filter(|_| !v.is_boolean());
    let fresh = |m: Option<&Value>, at: &dyn Fn(&Value) -> Option<f64>| -> Map<String, Value> {
        m.and_then(Value::as_object).into_iter().flatten().filter(|(_, v)| at(v).is_some_and(|t| now - t < KEEP_S)).map(|(k, v)| (k.clone(), v.clone())).collect()
    };
    let incidents = fresh(doc.get("incidents"), &|v| v.get("posted_at").and_then(num));
    let pushed = fresh(doc.get("pushed"), &|v| num(v));
    let clocks = |part: &str| -> Map<String, Value> { doc.get(part).and_then(Value::as_object).into_iter().flatten().filter(|(_, v)| num(v).is_some()).map(|(k, v)| (k.clone(), v.clone())).collect() };
    let out = json!({"v": V, "incidents": incidents, "pushed": pushed, "watching": clocks("watching"), "down": clocks("down")});
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700).create(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let mut bytes = serde_json::to_vec_pretty(&out).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    fleetd_infra::fs::replace_atomic(path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", path.display()))
}

/// The producer over a global dir and its seams.
pub struct Owner<S: Seams> {
    pub global_dir: PathBuf,
    pub seams: S,
    pub passes: u64,
}

impl<S: Seams> Owner<S> {
    pub fn new(global_dir: &Path, seams: S) -> Self {
        Owner { global_dir: global_dir.to_path_buf(), seams, passes: 0 }
    }

    /// Every expected seat reading CRASHED or STUCK, and every seat that has read Working with no live listener for
    /// `deaf_turn_s` (its first sighting kept in `watching`, updated in place: a seat that stopped reading so is dropped).
    ///
    /// ONE INCIDENT PER EPISODE. A crash or a stall is keyed on the instant this producer first saw it (`down`, seat#kind
    /// -> epoch, updated in place like `watching`), so a re-poll of the same dead seat is the same key and a seat that
    /// comes back and dies again is a new one. A stall the pane-progress clock dated keeps that instant. gen3 keyed a crash
    /// on the roster's attendance edge, else the seat record's `ts`; the roster's attendance speaks the beacon census's
    /// words (covered, no-beacon), never Crashed, so every crash fell to the record's birth stamp (10-07 for a seat)
    /// and a second crash of the same seat inside [`KEEP_S`] deduped into the first, silently.
    ///
    /// WHO IS TOLD. The first name in the seat's paging order ([`Seams::leads`]) that is neither the seat itself nor a
    /// seat reading Crashed in this same pass: a row addressed to the dead seat wakes nobody (12-09 06:07Z: "@<seat>
    /// SEAT CRASHED: <seat>"). None left: the incident is owed.
    pub fn scan(&self, now: f64, cfg: &Config, watching: &mut Map<String, Value>, down: &mut Map<String, Value>) -> Vec<Found> {
        if !now.is_finite() {
            return Vec::new();
        }
        let mut out: Vec<(Found, Map<String, Value>)> = Vec::new();
        let mut deaf_now = BTreeSet::new();
        let mut down_now = BTreeSet::new();
        let mut dead = BTreeSet::new();
        for seat in self.seams.names() {
            let Ok(v) = self.seams.verdict(&seat, now) else { continue };
            if v.state == crate::state::CRASHED {
                dead.insert(seat.to_lowercase());
            }
            let mut kind = v.state.clone();
            if v.state == crate::state::WORKING && cfg.deaf_turn_s.is_finite() && cfg.deaf_turn_s > 0.0 && v.no_listener && !v.hookless {
                deaf_now.insert(seat.clone());
                let first = watching.entry(seat.clone()).or_insert(json!(now)).as_f64().unwrap_or(now);
                if now - first < cfg.deaf_turn_s {
                    continue;
                }
                kind = DEAF.into();
            } else if !REPORTED.contains(&v.state.as_str()) {
                continue;
            }
            if self.seams.archived(&seat) {
                continue;
            }
            let since = if kind == DEAF {
                json!(epoch_ts(watching.get(&seat).and_then(Value::as_f64).unwrap_or(now)))
            } else {
                let episode = format!("{seat}#{kind}");
                down_now.insert(episode.clone());
                let first = down.entry(episode).or_insert(json!(now)).as_f64().unwrap_or(now);
                let dated = if kind == crate::state::STUCK { self.seams.stalled_since(&seat) } else { None };
                json!(epoch_ts(dated.unwrap_or(first)))
            };
            let record = self.seams.record(&seat).unwrap_or_default();
            let relaunch = if kind == crate::state::STUCK { v.at_once } else if v.saved_false { format!("fleet seat spawn {seat}") } else { format!("fleet seat resume {seat}") };
            out.push((Found { seat, state: v.state, since, relaunch, lead: None, kind, reason: v.reason }, record));
        }
        watching.retain(|seat, _| deaf_now.contains(seat));
        down.retain(|episode, _| down_now.contains(episode));
        out.into_iter()
            .map(|(mut f, record)| {
                let me = f.seat.to_lowercase();
                f.lead = self.seams.leads(&f.seat, &record).into_iter().find(|l| {
                    let l = l.trim().to_lowercase();
                    !l.is_empty() && l != me && !dead.contains(&l)
                });
                f
            })
            .collect()
    }

    /// One pass (gen3 `pass_once`): post each new incident once, keyed on the seat and the instant its state began; page
    /// the owner once per stuck or deaf incident whether or not its lead reads.
    pub fn pass_once(&mut self, now: f64, cfg: &Config) -> Result<Report, String> {
        if !now.is_finite() {
            return Err("seat-events timestamp is not finite".into());
        }
        if cfg.teammates != Some(true) {
            return Ok(Report { disabled: Some("alive.teammates is off".into()), ..Report::default() });
        }
        let path = state_path(&self.global_dir);
        let mut doc = load(&path);
        let watched_before = doc.get("watching").cloned().unwrap_or_else(|| json!({}));
        let down_before = doc.get("down").cloned().unwrap_or_else(|| json!({}));
        let mut watching = doc.get("watching").and_then(Value::as_object).cloned().unwrap_or_default();
        let mut down = doc.get("down").and_then(Value::as_object).cloned().unwrap_or_default();
        let found = self.scan(now, cfg, &mut watching, &mut down);
        doc.insert("watching".into(), Value::Object(watching));
        doc.insert("down".into(), Value::Object(down));
        let mut report = Report::default();
        for f in &found {
            let key = incident_key(&f.seat, &f.since, &f.kind);
            let pushed = doc.get("pushed").and_then(|p| p.get(&key)).is_some();
            if OWNER_PAGED.contains(&f.kind.as_str()) && !pushed {
                let title = if f.kind == crate::state::STUCK && open_tool(&f.reason).is_some() { "seat arrested" } else if f.kind == crate::state::STUCK { "seat stuck" } else { "seat deaf in its turn" };
                if let Some(Ok(true)) = self.seams.push(&row_text(f, "owner"), &format!("{title}: {}", f.seat), &key) {
                    if let Some(Value::Object(p)) = doc.get_mut("pushed") {
                        p.insert(key.clone(), json!(now));
                    }
                    report.paged.push(key.clone());
                }
            }
            if doc.get("incidents").and_then(|i| i.get(&key)).is_some() {
                continue;
            }
            let Some(lead) = f.lead.as_deref() else {
                report.owed.push(key);
                continue;
            };
            if !matches!(self.seams.post(&cfg.room, &row_text(f, lead), &key), Ok(true)) {
                report.owed.push(key);
                continue;
            }
            if let Some(Value::Object(i)) = doc.get_mut("incidents") {
                i.insert(key.clone(), json!({"seat": f.seat, "since": f.since, "posted_at": now}));
            }
            report.posted.push(key);
        }
        if !report.posted.is_empty() || !report.paged.is_empty() || doc.get("watching") != Some(&watched_before) || doc.get("down") != Some(&down_before) {
            save(&path, &doc, now)?;
        }
        self.passes += 1;
        for f in found {
            match f.kind.as_str() {
                crate::state::CRASHED => report.crashed.push(f.seat),
                crate::state::STUCK => report.stuck.push(f.seat),
                _ => report.deaf.push(f.seat),
            }
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Fake {
        seats: BTreeMap<String, (SeatRead, Map<String, Value>)>,
        lead: Option<String>,
        /// The whole paging order, when a test names one (else just `lead`).
        order: RefCell<Option<Vec<String>>>,
        posts: RefCell<Vec<(String, String, String)>>,
        pushes: RefCell<Vec<String>>,
    }

    impl Seams for &Fake {
        fn names(&self) -> Vec<String> { self.seats.keys().cloned().collect() }
        fn record(&self, seat: &str) -> Option<Map<String, Value>> { self.seats.get(seat).map(|s| s.1.clone()) }
        fn verdict(&self, seat: &str, _now: f64) -> Result<SeatRead, String> { self.seats.get(seat).map(|s| s.0.clone()).ok_or_else(|| "no".into()) }
        fn stalled_since(&self, _seat: &str) -> Option<f64> { None }
        fn archived(&self, _seat: &str) -> bool { false }
        fn leads(&self, _seat: &str, _record: &Map<String, Value>) -> Vec<String> { self.order.borrow().clone().unwrap_or_else(|| self.lead.clone().into_iter().collect()) }
        fn post(&self, room: &str, text: &str, key: &str) -> Result<bool, String> { self.posts.borrow_mut().push((room.into(), text.into(), key.into())); Ok(true) }
        fn push(&self, body: &str, _title: &str, _r: &str) -> Option<Result<bool, String>> { self.pushes.borrow_mut().push(body.into()); Some(Ok(true)) }
    }

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("seatevents-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn a_crash_is_posted_once_to_the_lead_and_an_unread_lead_leaves_it_owed() {
        let read = SeatRead { state: "Crashed".into(), saved_false: false, ..SeatRead::default() };
        let rec = json!({"project": "p", "ts": "2026-12-05T10:00:00Z"}).as_object().cloned().unwrap();
        let mut fake = Fake { lead: None, ..Fake::default() };
        fake.seats.insert("s1".into(), (read, rec));
        let cfg = Config { room: "seats".into(), deaf_turn_s: 1800.0, teammates: Some(true) };
        let g = dir();
        let r = Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap();
        // The episode is dated by the pass that first saw it (1000.0), never by the record's birth stamp.
        assert_eq!(r.owed, vec!["s1@1970-01-01T00:16:40Z"]);
        fake.lead = Some("boss".into());
        let r = Owner::new(&g, &fake).pass_once(1001.0, &cfg).unwrap();
        assert_eq!(r.posted, vec!["s1@1970-01-01T00:16:40Z"]);
        let posts = fake.posts.borrow().clone();
        assert_eq!(posts[0].0, "seats");
        assert_eq!(posts[0].1, "@boss SEAT CRASHED: s1 is Crashed since 1970-01-01T00:16:40Z (its program is gone while it was expected to be awake). Relaunch: fleet seat resume s1");
        let r = Owner::new(&g, &fake).pass_once(1002.0, &cfg).unwrap();
        assert!(r.posted.is_empty() && r.crashed == vec!["s1"], "{r:?}");
        let off = Config { teammates: None, ..cfg };
        assert_eq!(Owner::new(&g, &fake).pass_once(1003.0, &off).unwrap().disabled.as_deref(), Some("alive.teammates is off"));
        let _ = std::fs::remove_dir_all(&g);
    }

    #[test]
    fn a_deaf_turn_is_reported_only_past_its_window_and_pages_the_owner_once() {
        let read = SeatRead { state: "Working".into(), no_listener: true, ..SeatRead::default() };
        let mut fake = Fake { lead: Some("boss".into()), ..Fake::default() };
        fake.seats.insert("s2".into(), (read, json!({"project": "p"}).as_object().cloned().unwrap()));
        let cfg = Config { room: "seats".into(), deaf_turn_s: 100.0, teammates: Some(true) };
        let g = dir();
        assert!(Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap().deaf.is_empty());
        let r = Owner::new(&g, &fake).pass_once(1200.0, &cfg).unwrap();
        assert_eq!(r.deaf, vec!["s2"]);
        assert_eq!(r.paged.len(), 1);
        assert!(fake.posts.borrow()[0].1.starts_with("@boss SEAT DEAF IN ITS TURN: s2 has read Working with no live listener since 1970-01-01T00:16:40Z"), "{:?}", fake.posts.borrow());
        let r = Owner::new(&g, &fake).pass_once(1300.0, &cfg).unwrap();
        assert!(r.paged.is_empty() && r.posted.is_empty(), "{r:?}");
        assert_eq!(fake.pushes.borrow().len(), 1);
        let _ = std::fs::remove_dir_all(&g);
    }

    /// 12-09: the record's `ts` (a seat's birth stamp) keyed every crash, so a seat that came back and died again inside
    /// KEEP_S deduped into its first crash and nobody was told. One episode is one row; a recovery ends it.
    #[test]
    fn a_seat_that_comes_back_and_dies_again_is_a_new_incident() {
        let crashed = SeatRead { state: "Crashed".into(), ..SeatRead::default() };
        let rec = json!({"project": "p", "ts": "2026-10-07T02:44:39Z"}).as_object().cloned().unwrap();
        let mut fake = Fake { lead: Some("boss".into()), ..Fake::default() };
        fake.seats.insert("s1".into(), (crashed.clone(), rec.clone()));
        let cfg = Config { room: "seats".into(), deaf_turn_s: 0.0, teammates: Some(true) };
        let g = dir();
        assert_eq!(Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap().posted.len(), 1);
        assert!(Owner::new(&g, &fake).pass_once(1300.0, &cfg).unwrap().posted.is_empty(), "the same episode posts once");
        fake.seats.insert("s1".into(), (SeatRead { state: "Listening".into(), ..SeatRead::default() }, rec.clone()));
        Owner::new(&g, &fake).pass_once(1600.0, &cfg).unwrap();
        fake.seats.insert("s1".into(), (crashed, rec));
        let r = Owner::new(&g, &fake).pass_once(1900.0, &cfg).unwrap();
        assert_eq!(r.posted, vec!["s1@1970-01-01T00:31:40Z"], "a second crash is its own incident");
        assert_eq!(fake.posts.borrow().len(), 2);
        let _ = std::fs::remove_dir_all(&g);
    }

    /// 12-09 06:07Z "@<seat> SEAT CRASHED: <seat>": the row went to the dead seat. The paging order is
    /// walked past the seat itself and past any seat this pass reads Crashed; a project with no lead falls through to the
    /// shared order's next name; nothing left is owed, never addressed to the dead.
    #[test]
    fn the_row_skips_the_dead_seat_and_a_dead_lead_and_is_owed_only_when_no_name_is_left() {
        let crashed = SeatRead { state: "Crashed".into(), ..SeatRead::default() };
        let rec = json!({"project": "p"}).as_object().cloned().unwrap();
        let mut fake = Fake::default();
        fake.seats.insert("lead1".into(), (crashed.clone(), rec.clone()));
        fake.seats.insert("w".into(), (crashed, rec));
        *fake.order.borrow_mut() = Some(vec!["lead1".into(), "integrator".into()]);
        let cfg = Config { room: "seats".into(), deaf_turn_s: 0.0, teammates: Some(true) };
        let g = dir();
        let r = Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap();
        assert_eq!(r.posted.len(), 2, "{r:?}");
        assert!(fake.posts.borrow().iter().all(|p| p.1.starts_with("@integrator SEAT CRASHED: ")), "{:?}", fake.posts.borrow());
        let _ = std::fs::remove_dir_all(&g);
        let g = dir();
        fake.seats.insert("lead1".into(), (SeatRead { state: "Listening".into(), ..SeatRead::default() }, Map::new()));
        *fake.order.borrow_mut() = Some(vec!["w".into()]);
        let r = Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap();
        assert_eq!((r.posted.len(), r.owed.len()), (0, 1), "only itself in its order: owed {r:?}");
        let _ = std::fs::remove_dir_all(&g);
    }

    #[test]
    fn a_stuck_seats_row_names_the_relaunch_its_family_takes() {
        let stuck = SeatRead { state: crate::state::STUCK.into(), at_once: "fleet seat relaunch w --no-drain".into(), ..SeatRead::default() };
        let mut fake = Fake::default();
        fake.seats.insert("w".into(), (stuck, json!({"project": "p"}).as_object().cloned().unwrap()));
        *fake.order.borrow_mut() = Some(vec!["lead1".into()]);
        let g = dir();
        Owner::new(&g, &fake).pass_once(1000.0, &Config { room: "seats".into(), deaf_turn_s: 0.0, teammates: Some(true) }).unwrap();
        assert!(fake.posts.borrow().iter().any(|p| p.1.contains("SEAT STUCK") && p.1.ends_with("Restart it: fleet seat relaunch w --no-drain")), "{:?}", fake.posts.borrow());
        let _ = std::fs::remove_dir_all(&g);
    }

    #[test]
    fn an_arrested_turn_names_the_one_thing_holding_it() {
        let f = Found { seat: "d".into(), state: "Stuck".into(), since: json!(null), relaunch: String::new(), lead: None, kind: "Stuck".into(), reason: "Devin's turn is held by one open tool call: shell".into() };
        assert_eq!(row_text(&f, "L"), "@L SEAT ARRESTED: d has had one open tool call: shell");
        assert_eq!(incident_key("d", &json!(5.0), "Stuck"), "d@5.0#Stuck");
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    struct DeafFake;
    impl Seams for DeafFake {
        fn names(&self) -> Vec<String> { vec!["s1".into()] }
        fn record(&self, _seat: &str) -> Option<Map<String, Value>> { Some(Map::new()) }
        fn verdict(&self, _seat: &str, _now: f64) -> Result<SeatRead, String> {
            Ok(SeatRead { state: crate::state::WORKING.into(), no_listener: true, ..SeatRead::default() })
        }
        fn stalled_since(&self, _seat: &str) -> Option<f64> { None }
        fn archived(&self, _seat: &str) -> bool { false }
        fn leads(&self, _seat: &str, _record: &Map<String, Value>) -> Vec<String> { vec!["lead".into()] }
        fn post(&self, _room: &str, _text: &str, _key: &str) -> Result<bool, String> { Ok(true) }
        fn push(&self, _body: &str, _title: &str, _reference: &str) -> Option<Result<bool, String>> { None }
    }

    #[test]
    fn non_finite_timestamps_do_not_wipe_ledger_or_fire_deaf() {
        assert_eq!(epoch_ts(f64::NAN), "?");
        let dir = std::env::temp_dir().join(format!("fleetd-seats-w3-seatevents-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = state_path(&dir);
        let mut doc = load(&path);
        doc.insert("incidents".into(), json!({"s1@1000": {"seat": "s1", "since": 1000.0, "posted_at": 1000.0}}));
        save(&path, &doc, 1000.0).unwrap();
        assert!(save(&path, &doc, f64::NAN).is_err());
        let reloaded = load(&path);
        assert!(reloaded["incidents"].get("s1@1000").is_some(), "NaN save must not wipe existing incidents");
        let cfg = Config { room: "seats".into(), deaf_turn_s: 1800.0, teammates: Some(true) };
        let mut watching = Map::new();
        let mut down = Map::new();
        let found = Owner::new(&dir, DeafFake).scan(f64::NAN, &cfg, &mut watching, &mut down);
        assert!(found.is_empty(), "NaN clock must not fire deaf-turn incident");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
