//! The lane-fill nudge (gen3 fleetd/bones/lanefill.py): a vendor-CLI seat running under its lane budget with owned rows
//! queued is told, once a window, to start them as parallel subagents; a nudge that changed nothing stops, and the seat's
//! lead is paged once.
//!
//!   tick `lane-fill`              every `bones.lanefill.look_s`, one `seat.lanefill` event per named seat (`Binds.names`:
//!                                 vendor-CLI seats whose `family` a `bones.lanefill.families` pattern matches) with
//!                                 its sample {seat, cap, running, queued, rows, under, why, queued_set}.
//!   projection `lane-fill`        `fleet q lane-fill` (fleetd_bones::lane_passes::LaneFillState).
//!   sub `lane-fill-nudge`         each seat one window past its last recorded nudge (or its deficit's start): the line
//!                                 typed through the pane waker, or posted to the seat as a keyed chat row; after
//!                                 `bones.lanefill.stop_after_unchanged` nudges into the same state, one page to its lead.
//!
//! The ledger `<global>/.state/lanefill/<seat>.json` anchors the cadence and counts nudges against the state they were
//! sent into (gen3 `record_nudge`, `unchanged`, `record_page`, `chat_keys`). OFF by default, and EMPTY families name
//! no seat: turning it on is the switch and a family.

use super::{secs, values, Tell};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::lane_passes::{lanefill_decide, lanefill_stopped_line, LaneFillDecision, LaneFillState};
use fleetd_bones::Bones;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const TICK: &str = "timer:kernel:tick:lane-fill";
pub const SUB: &str = "timer:kernel:sub:lane-fill-nudge";
/// How many chat keys the ledger remembers having delivered (gen3 `CHAT_KEYS_KEPT`).
const CHAT_KEYS_KEPT: usize = 8;

/// The seats the tick reads: vendor-CLI seats whose family a pattern in `families` matches (gen3 `reader.names`).
pub type Names = Arc<dyn Fn(&[String]) -> Vec<String> + Send + Sync>;
/// One seat's sample at `now` (gen3 `reader`'s `read(seat, now)`): {seat, cap, running, queued, rows, under, why,
/// queued_set}. A step that did not read is its `why`, never a guessed number.
pub type Read = Arc<dyn Fn(&str, f64) -> Value + Send + Sync>;
/// The pane waker's `lane_fill(seat, rows, cap)` (gen3 fleetd/seats/panewake.py): Ok((status, detail)); "sent" or
/// "queued" is typed.
pub type Waker = Arc<dyn Fn(&str, &[String], Option<i64>) -> Result<(String, String), String> + Send + Sync>;
/// The seat's lead (gen3 fleetd/seats/ops.py `lead_for`); Err is unread.
pub type Lead = Arc<dyn Fn(&str) -> Result<Option<String>, String> + Send + Sync>;

struct Knobs {
    enabled: bool,
    look_s: f64,
    window_s: f64,
    stop_after: u64,
    families: Vec<String>,
}

impl Knobs {
    fn of(v: &Map<String, Value>) -> Result<Knobs, String> {
        let int = |key: &str, default: i64, min: i64, max: i64| match v.get(key) {
            None => Ok(default),
            Some(x) => x.as_i64().filter(|n| (min..=max).contains(n)).ok_or_else(|| format!("{key}: {x} is not an integer in {min}..={max}")),
        };
        let enabled = match v.get("bones.lanefill.enabled") {
            None => false,
            Some(x) => x.as_bool().ok_or_else(|| format!("bones.lanefill.enabled: {x} is not a bool"))?,
        };
        let families = match v.get("bones.lanefill.families") {
            None => Vec::new(),
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty()).collect(),
            Some(Value::String(s)) => s.split([',', ' ']).map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty()).collect(),
            Some(x) => return Err(format!("bones.lanefill.families: {x} is not a words list")),
        };
        Ok(Knobs {
            enabled,
            look_s: int("bones.lanefill.look_s", 300, 60, 3600)? as f64,
            window_s: int("bones.lanefill.window_s", 1200, 300, 21600)? as f64,
            stop_after: int("bones.lanefill.stop_after_unchanged", 2, 0, 100)? as u64,
            families,
        })
    }
}

/// gen3 panewake `lane_fill_line`: the one line a seat under its lane budget is told.
pub fn line(rows: &[String], cap: Option<i64>) -> String {
    let budget = cap.filter(|c| *c != 0).map_or_else(String::new, |c| format!(" ({c})"));
    format!("[fleet] you are running under your lane budget{budget} and {} owned row(s) are queued. Start them as PARALLEL \
        subagents now, one lane each, instead of one at a time: {}.", rows.len(), rows.join(", "))
}

/// gen3 `pk.slug`.
fn slug(s: &str) -> String {
    let out: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' }).collect();
    let out: String = out.trim_matches('-').to_lowercase().chars().take(60).collect();
    if out.is_empty() { "default".into() } else { out }
}

/// The per-seat nudge ledger (gen3 `_ledger`, `record_nudge`, `record_page`, `unchanged`, `chat_keys`). An unreadable
/// ledger is none: a lost ledger nudges once more, the direction that reaches the seat.
pub struct Ledger(PathBuf);

impl Ledger {
    pub fn under(global: &Path) -> Ledger {
        Ledger(global.join(".state").join("lanefill"))
    }

    fn path(&self, seat: &str) -> PathBuf {
        self.0.join(format!("{}.json", slug(seat)))
    }

    fn doc(&self, seat: &str) -> Map<String, Value> {
        fleetd_infra::fs::read_regular(&self.path(seat)).ok().and_then(|b| fleetd_infra::json::decode(&b).ok()).unwrap_or_default()
    }

    fn write(&self, seat: &str, doc: &Map<String, Value>) {
        let _ = std::fs::create_dir_all(&self.0);
        let bytes = Value::Object(doc.clone()).to_string();
        let _ = fleetd_infra::fs::replace_atomic(&self.path(seat), bytes.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
    }

    /// gen3 `nudged_at`.
    pub fn nudged_at(&self, seat: &str) -> Option<f64> {
        self.doc(seat).get("at").and_then(Value::as_f64)
    }

    /// gen3 `unchanged`: (nudges sent into `state`, whether the lead was told).
    pub fn unchanged(&self, seat: &str, state: &Value) -> (u64, bool) {
        let doc = self.doc(seat);
        if doc.get("state") != Some(state) {
            return (0, false);
        }
        let paged = doc.get("paged").is_some_and(|p| !p.is_null() && p != &Value::Bool(false));
        (doc.get("unchanged").and_then(Value::as_u64).unwrap_or(0), paged)
    }

    fn chat_keys(&self, seat: &str) -> Vec<String> {
        self.doc(seat).get("chat_keys").and_then(Value::as_array).map_or_else(Vec::new, |a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
    }

    /// gen3 `record_nudge`: `sent` false is a chat row the door already held, so the anchor moves and the count does not.
    fn record_nudge(&self, seat: &str, at: f64, rows: &[String], state: &Value, sent: bool, chat_key: Option<&str>) {
        let (count, _) = self.unchanged(seat, state);
        let mut keys = self.chat_keys(seat);
        if let Some(key) = chat_key.filter(|k| !keys.iter().any(|h| h == k)) {
            keys.push(key.to_owned());
            let cut = keys.len().saturating_sub(CHAT_KEYS_KEPT);
            keys.drain(..cut);
        }
        let doc = json!({"at": at, "rows": rows, "state": state, "unchanged": count + u64::from(sent), "paged": null, "chat_keys": keys});
        self.write(seat, doc.as_object().expect("an object"));
    }

    /// gen3 `record_page`.
    fn record_page(&self, seat: &str, at: f64) {
        let mut doc = self.doc(seat);
        doc.insert("paged".into(), json!(at));
        self.write(seat, &doc);
    }
}

/// gen3 `seat_state`: what a nudge is meant to change, [running, the queued set's digest or the rows named].
fn seat_state(running: Option<i64>, queued_set: Option<&str>, rows: &[String]) -> Value {
    let mut named: Vec<&String> = rows.iter().collect();
    named.sort();
    json!([running, queued_set.map_or_else(|| json!(named), |q| json!(q))])
}

/// The nudge's acts over the state, each from gen3's `due` and `fire`.
pub struct Nudge {
    pub ledger: Ledger,
    pub waker: Option<Waker>,
    pub tell: Tell,
    pub lead: Lead,
}

impl Nudge {
    /// gen3 `due`: the keys owed at `now` (`seat@<anchor us>@<window epoch>`) and the next instant one comes due.
    pub fn due(&self, state: &LaneFillState, now: f64, window: f64) -> (Vec<String>, Option<f64>) {
        let (mut keys, mut wake) = (Vec::new(), None::<f64>);
        for (seat, row) in &state.seats {
            let start = self.ledger.nudged_at(seat).unwrap_or(row.since);
            let epoch = ((now - start) / window).floor() as i64;
            let at = if epoch >= 1 {
                keys.push(format!("{seat}@{}@{epoch}", (start * 1e6).round() as i64));
                start + (epoch + 1) as f64 * window
            } else {
                start + window
            };
            wake = Some(wake.map_or(at, |w| w.min(at)));
        }
        (keys, wake)
    }

    /// gen3 `fire`: Err names each seat whose nudge or page did not land, said on the subscription's own error.
    pub fn fire(&self, keys: &[String], state: &LaneFillState, now: f64, window: f64, stop_after: u64) -> Result<(), String> {
        let mut failed = Vec::new();
        for key in keys {
            let seat = key.split('@').next().unwrap_or_default();
            let Some(row) = state.seats.get(seat) else { continue };
            let standing = seat_state(row.running, row.queued_set.as_deref(), &row.rows);
            let (count, paged) = self.ledger.unchanged(seat, &standing);
            let anchor = self.ledger.nudged_at(seat);
            match lanefill_decide(row.cap, row.running, &row.rows, anchor, now, window, count, stop_after) {
                LaneFillDecision::Skip(_) => {}
                LaneFillDecision::Page(rows) => {
                    if paged {
                        continue;
                    }
                    let text = lanefill_stopped_line(seat, row.running, row.cap, &rows, count);
                    let key = format!("lanefill-stopped/{seat}/{}", (anchor.unwrap_or(0.0) * 1e6).round() as i64);
                    let why = match (self.lead)(seat) {
                        Err(e) => Some(format!("its lead did not read ({e})")),
                        Ok(None) => Some("no lead is bound for it".to_owned()),
                        Ok(Some(lead)) => (self.tell)(&lead, &super::page(&lead, &format!("lanefill:{seat}"), &text, &key), &key)
                            .err()
                            .filter(|e| !reused(e)),
                    };
                    match why {
                        None => self.ledger.record_page(seat, now),
                        Some(why) => failed.push(format!("{seat} (stopped after {count} unchanged nudge(s); its lead was not told: {why})")),
                    }
                }
                LaneFillDecision::Nudge(rows) => {
                    let mut sorted = rows.clone();
                    sorted.sort();
                    let key_id = format!("lanefill:{seat}:{}", sorted.join(","));
                    let pane_why = match &self.waker {
                        None => "no pane waker is bound here".to_owned(),
                        Some(waker) => match waker(seat, &rows, row.cap) {
                            Ok((status, _)) if status == "sent" || status == "queued" => {
                                self.ledger.record_nudge(seat, now, &rows, &standing, true, None);
                                continue;
                            }
                            Ok((status, detail)) => format!("{status}: {detail}"),
                            Err(e) => e,
                        },
                    };
                    let held = self.ledger.chat_keys(seat).contains(&key_id);
                    match (self.tell)(seat, &line(&rows, row.cap), &key_id) {
                        Ok(()) => self.ledger.record_nudge(seat, now, &rows, &standing, !held, Some(&key_id)),
                        Err(e) if reused(&e) => self.ledger.record_nudge(seat, now, &rows, &standing, false, Some(&key_id)),
                        Err(e) => failed.push(format!("{seat} (pane: {pane_why}; chat: {e})")),
                    }
                }
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("lane-fill nudge undelivered: {}", failed.join("; "))) }
    }
}

/// The chat door's reused-key refusal: the row is already on disk, so it is delivered.
fn reused(err: &str) -> bool {
    err.contains("reused") || err.contains("already used")
}

#[derive(Default)]
struct Shared {
    state: LaneFillState,
    /// The keys fired, so a key fires once (gen3's subscription); pruned to the keys still owed.
    fired: BTreeSet<String>,
}

enum Job {
    Tick(Names, Read),
    Nudge(Arc<Nudge>),
    Query(crate::books::BookReader),
}

struct Part {
    job: Job,
    held: Arc<Mutex<Shared>>,
    root: PathBuf,
}

impl Body for Part {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let k = match Knobs::of(&values(&self.root)) {
            Ok(k) => k,
            Err(e) => return Outcome::Failed(e),
        };
        let now = secs(ctx.now);
        match &self.job {
            Job::Query(_) => Outcome::Unchanged,
            Job::Tick(names, read) => {
                ctx.wake_in(super::safe_duration(k.look_s));
                if !k.enabled || k.families.is_empty() {
                    return Outcome::Unchanged;
                }
                let mut seats = names(&k.families);
                seats.sort();
                let mut s = hold(&self.held);
                for seat in &seats {
                    let doc = read(seat, now);
                    s.state.apply(now, &doc);
                    ctx.emit("seat.lanefill", &format!("{seat}@{}", (now * 1e6).round() as i64), doc);
                }
                s.state.seats.retain(|seat, _| seats.contains(seat));
                Outcome::Changed
            }
            Job::Nudge(nudge) => {
                if !k.enabled {
                    return Outcome::Unchanged;
                }
                let state = hold(&self.held).state.clone();
                let (keys, wake) = nudge.due(&state, now, k.window_s);
                if let Some(at) = wake {
                    ctx.wake_in(super::safe_duration((at - now).max(0.0) + 0.001));
                }
                let fresh: Vec<String> = {
                    let mut s = hold(&self.held);
                    s.fired.retain(|f| keys.contains(f));
                    keys.into_iter().filter(|key| s.fired.insert(key.clone())).collect()
                };
                if fresh.is_empty() {
                    return Outcome::Unchanged;
                }
                match nudge.fire(&fresh, &state, now, k.window_s, k.stop_after) {
                    Ok(()) => Outcome::Changed,
                    Err(e) => Outcome::Failed(e),
                }
            }
        }
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        match &self.job {
            Job::Query(reader) => Some(reader(args)),
            _ => None,
        }
    }
}

/// What the composition binds.
pub struct Binds {
    pub names: Names,
    pub read: Read,
    pub waker: Option<Waker>,
    pub tell: Tell,
    pub lead: Lead,
}

/// Mount the projection, the tick and the nudge (gen3 `lanefill.mount`).
pub fn mount(bones: &Bones, global: &Path, b: Binds) -> Result<(), String> {
    let root = bones.state_root().to_path_buf();
    let held: Arc<Mutex<Shared>> = Arc::default();
    let part = |job| Box::new(Part { job, held: Arc::clone(&held), root: root.clone() });
    let mount = |inputs, at_start, doc: &str, body: Box<dyn Body>| Mount { inputs, due_in: None, at_start, doc: doc.into(), body };
    let reader: crate::books::BookReader = {
        let held = Arc::clone(&held);
        Arc::new(move |_args: &[String]| hold(&held).state.query())
    };
    crate::books::register(bones.state_root(), "lane-fill", &reader);
    bones.project("lane-fill", 8, mount(Vec::new(), false, "seats under their lane budget with owned rows queued", part(Job::Query(reader))))?;
    let nudge = Arc::new(Nudge { ledger: Ledger::under(global), waker: b.waker, tell: b.tell, lead: b.lead });
    bones.mount(SUB, mount(vec![Input::Job(TICK.into())], false, "each seat a window past its last nudge, typed or posted once",
        part(Job::Nudge(nudge))))?;
    bones.mount(TICK, mount(Vec::new(), true, "each named vendor-CLI seat's lane budget, running lanes and queued rows",
        part(Job::Tick(b.names, b.read))))
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn nudge_handles_overflow_ledger_timestamp_without_panicking() {
        let dir = std::env::temp_dir().join(format!("g5-lanefill-harden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let lf_dir = global.join(".state/lanefill");
        std::fs::create_dir_all(&lf_dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&json!({
                "bones.lanefill.enabled": true,
                "bones.lanefill.families": ["claude*"],
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            lf_dir.join("fill-seat.json"),
            serde_json::to_vec(&json!({"at": 1e30})).unwrap(),
        )
        .unwrap();

        let bones = Bones::start(&dir).unwrap();
        let binds = Binds {
            names: Arc::new(|_| vec!["fill-seat".to_owned()]),
            read: Arc::new(|seat, _| {
                json!({
                    "seat": seat,
                    "under": true,
                    "queued": true,
                    "cap": 4,
                    "running": 1,
                    "rows": ["task/1"],
                })
            }),
            waker: None,
            tell: Arc::new(|_, _, _| Ok(())),
            lead: Arc::new(|_| Ok(None)),
        };
        mount(&bones, &global, binds).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while bones.job(SUB).is_none_or(|j| j.runs < 1) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let job = bones.job(SUB).unwrap();
        let outcome = job.last.as_ref().map(|r| r.outcome.text());
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            job.runs >= 1 && !matches!(job.last.as_ref().map(|r| &r.outcome), Some(Outcome::Failed(_))),
            "lane-fill nudge must not panic on extreme ledger timestamp: {outcome:?}"
        );
    }
}
