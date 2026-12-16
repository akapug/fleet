//! The attended beacon pass: `fleet beacons --post` and fleetd's clocked pass over it (gen3 fleetd/seats/beacons.py
//! `Beacons.post` and `Pass`, mounted by fleetd/compose.py as `pass:beacon-pass`).
//!
//! One pass: the registry rows nobody reads are pruned, the census is read, each verdict is written onto its roster row
//! ([`crate::attendance::Attendance::attend`]), each owed reachability edge is posted to #seats once, naming the project lead
//! of a seat proven unreachable for `beacons.lead_after_samples` passes, the over-cardinality alarm is posted once per seat
//! per episode, a stopped-beacon record is written for each seat the census proved has none, a pane seat whose answer
//! cannot be read is said once per wake, and, on fleetd's own clock only, every live seat with no live beacon is typed its
//! way back (`rearm_pass`, THE BEACON KEEPER): the newest unread row's read, or the re-arm nag, through duty 2's
//! `fleet seat type` door ([`PaneSide::type_line`], the one typer every pass shares). `fleet beacons --post` by hand
//! binds no pane side, so it types into no pane. A bare read signals nothing and writes nothing.
//!
//! The DEAF wake (one line and one lead row per DEAF episode) is [`crate::deafwake`]'s; fleetd's clock runs it over this
//! pass's own census rows.
//!
//! NOT PORTED, NAMED: the pass's give-way to hook bodies in flight (`loopfirst.yielding`, `beacons.pass_yield_budget_s`),
//! and gen3's queued typing at a turn end: a seat mid-turn answers `busy` here and the next pass, `beacons.pass_every_s`
//! later, asks again, so a line is never typed into a running turn.

use crate::attendance::{edge, field, repair_due, truthy, Attendance, Attended, Transition, NO_BEACON};
use crate::beaconcensus::{age, arm_recipes, cardinality_line, own_arm, remedy_for_seat, render_with, summary, Beacons, SeatSide, SENDER};
use crate::beacons as registry;
use fleetd_infra::duty::CliAnswer;
use fleetd_seats::duty::TypeAs;
use fleetd_seats::wake::panewake::{nag_line, wake_line, Ledger, Row};
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::time::Instant;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The cardinality episode latch under `<global>/.state`: {seat: {"episode": id, "alerted": bool}}.
pub const CARDINALITY_STATE: &str = "beacon-cardinality.json";
/// The pane-unread ledger under `<global>/.state`: {seat: the last wake said}.
pub const PANE_UNREAD: &str = "beacons-pane-unread.json";
/// The A2A SLO page ledger under `<global>/.state`: {"seat:row": stamp}, the newest 500.
pub const A2A_SLO: &str = "beacons-a2a-slo-paged.json";

/// The last attended pass's cost by part under `<global>/.state` ([Parts::publish]).
pub const PARTS_STATE: &str = "beacon-pass-parts.json";

/// A waker's answer: gen3 panewake's (status, detail); None when the seat has no record or no line fits the row.
pub type Status = Option<(&'static str, String)>;

/// The newest owed row a line names (gen3 beacons `_pane_offer`): its id, whether it is a DM, whether it is a meld row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub id: String,
    pub dm: bool,
    pub meld: bool,
}

/// What the pass asks of duty 2 to hand a seat its way back; fleetd's front binds it over the seats duty. Unbound
/// (`fleet beacons --post` by hand), the pass types into no pane.
pub trait PaneSide {
    /// The seat's register record, None when it has none.
    fn record(&self, seat: &str) -> Option<Map<String, Value>>;
    /// None when the seat's pane is between turns (gen3 panewake `ordinary_between`), else why not: a line is never typed
    /// into a running turn.
    fn mid_turn(&self, seat: &str, record: &Map<String, Value>) -> Option<String>;
    /// One line through the `fleet seat type` door, marked `[from beacons]` (the hold gate, the empty-box proof, the
    /// presence box): the one typer every fleetd pass shares.
    fn type_line(&self, seat: &str, line: &str) -> TypeAs;
    /// A setting as the front's catalog resolves it, read at each use (`seats.pane_busy_s`, `chat.wake_beaconless`).
    fn setting(&self, key: &str) -> Value;
}

/// What the waker holds between passes (gen3 `_panewake_seen` and `waker_for`'s cooldown maps): the newest owed stamp
/// offered per seat, and when a line last went into each seat's pane on this process's monotonic clock.
#[derive(Debug)]
pub struct PaneHeld {
    seen: BTreeMap<String, f64>,
    last_wake: BTreeMap<String, f64>,
    last_attention: BTreeMap<String, f64>,
    origin: Instant,
}

impl Default for PaneHeld {
    fn default() -> Self {
        PaneHeld { seen: BTreeMap::new(), last_wake: BTreeMap::new(), last_attention: BTreeMap::new(), origin: Instant::now() }
    }
}

/// One re-arm nag (gen3 `wake.nag`'s keywords). `line` is what is typed when no row is offered: the nag, or the registry's
/// reconcile where the census holds a registered waiter that is not the seat's wake path.
pub struct NagAsk<'a> {
    pub reserve: &'a dyn Fn() -> Result<(), String>,
    pub typed: &'a dyn Fn(),
    pub row: Option<&'a Offer>,
    pub room: Option<&'a str>,
    pub line: String,
    pub still_owed: &'a dyn Fn() -> bool,
}

/// One `put`: who, what, and what is recorded once it lands.
struct Put<'a> {
    seat: &'a str,
    line: &'a str,
    row_id: Option<&'a str>,
    reserve: Option<&'a dyn Fn() -> Result<(), String>>,
    typed: Option<&'a dyn Fn()>,
    what: &'a str,
    beaconless: bool,
    respect_attention: bool,
}

fn row_of(offer: &Offer) -> Row {
    Row { dm: offer.dm, text: if offer.meld { "[MELD ".to_owned() } else { String::new() } }
}

fn setting_num(side: &dyn PaneSide, key: &str) -> f64 {
    side.setting(key).as_f64().filter(|f| f.is_finite()).unwrap_or(0.0)
}

fn num(v: Option<&Value>) -> Option<f64> {
    v.filter(|v| !v.is_boolean()).and_then(Value::as_f64).filter(|f| f.is_finite())
}

fn now_epoch() -> f64 {
    fleetd_infra::time::UtcTimestamp::now().map_or(0.0, fleetd_infra::time::UtcTimestamp::as_unix_f64)
}

/// gen3 `alarm_line`.
pub fn alarm_line(seat: &str, att: &Value, now: f64, recipes: &[String], seats: Option<&dyn SeatSide>) -> String {
    let reference = num(att.get("covered")).filter(|v| *v != 0.0).or_else(|| num(att.get("seen")));
    let how_long = reference.map_or_else(|| "never seen answering".to_owned(), |r| format!("unreachable for {}", age(now - r)));
    let why = |default: &str| att.get("why").and_then(Value::as_str).filter(|w| !w.is_empty()).unwrap_or(default).to_owned();
    match field(att, "state") {
        "DEAF-IN-EFFECT" => format!("DEAF-IN-EFFECT SEAT {seat} — {}. Every liveness surface reads healthy and the delivery still did not become a turn, so re-arming the beacon fixes nothing: the pane itself has to take a turn.", why("?")),
        "DEAF" if truthy(att.get("pane")) => format!("UNREACHABLE THROUGH ITS PANE: SEAT {seat} — {}. Only its pane wakes it, so no wait is a remedy: look at the pane itself (`fleet seat where {seat}`).", why("a typed wake went unanswered")),
        "DEAF" => format!("DEAF SEAT {seat} — {how_long}: {}. It must re-arm {} to be reachable here.", why("no live beacon, so fleet cannot wake it"), remedy_for_seat(seat, None, recipes, seats)),
        _ => format!("UNREACHABLE SEAT {seat} — {how_long}: {}. No beacon could be PROVEN live and the seat could not be classified, so this is a POSSIBLE outage, not a clean bill.", why("?")),
    }
}

/// gen3 `edge_body`: the #seats row for one batch of reachability edges. A batch with no alarm leads with the FYI lead and
/// wakes nobody; one alarm line keeps it a wake, addressed to the seats' project leads.
pub fn edge_body(fresh: &[Transition], rep: &Map<String, Value>, now: f64, leads: &[String], recipes: &[String], seats: Option<&dyn SeatSide>) -> String {
    let (mut lines, mut alarm) = (Vec::new(), false);
    for (seat, att, prior) in fresh {
        if truthy(att.get("alarm")) {
            alarm = true;
            lines.push(alarm_line(seat, att, now, recipes, seats));
            continue;
        }
        let what = match field(att, "state") {
            "covered" => "answers again".to_owned(),
            "RESTING" => format!("is RESTING ({}), and nothing is typed into it", att.get("why").and_then(Value::as_str).unwrap_or("None")),
            other => format!("is no longer PROVEN unreachable ({other})"),
        };
        let was = num(prior.get("since")).map_or_else(|| "?".to_owned(), |s| age(now - s));
        lines.push(format!("{seat} {what} — was unreachable for {was}."));
    }
    let mut named: Vec<&str> = Vec::new();
    for lead in leads {
        if !named.contains(&lead.as_str()) {
            named.push(lead);
        }
    }
    let lead = if alarm { named.iter().map(|n| format!("@{n}")).collect::<Vec<_>>().join(" ") } else { String::new() };
    format!("{}{}beacons: seat reachability CHANGED\n{}\n{}", if lead.is_empty() { String::new() } else { format!("{lead} ") },
            if alarm { "" } else { crate::address::FYI_LEAD }, lines.join("\n"), summary(rep))
}

/// gen3 `judged_waits`: the waits a census row judged no wake path, [(pid, start time)]: its ghosts and the registered,
/// running waiters that cannot wake.
pub fn judged_waits(row: &Value) -> Vec<(u64, u64)> {
    ["ghosts", "nonwaking"].iter().flat_map(|k| row.get(*k).and_then(Value::as_array).cloned().unwrap_or_default())
        .filter_map(|item| Some((item.get("pid")?.as_u64()?, item.get("starttime")?.as_u64()?)))
        .collect()
}

/// gen3 chatread/beacons.py `reconcile_line`: where the registry and the wake path disagree, the keyed stop then a fresh arm,
/// the seat's own (`arm`, fleetd-seats `Arm::said`).
pub fn reconcile_line(seat: &str, waiters: &[(u64, u64)], arm: &str) -> String {
    let stops = if waiters.is_empty() {
        format!("`fleet chat wait --down --seat {seat}`")
    } else {
        waiters.iter().map(|(p, s)| format!("`fleet chat wait --down --seat {seat} --waiter {p}:{s}`")).collect::<Vec<_>>().join(", ")
    };
    format!("a waiter of this seat is registered and running but is not waking you: run {stops}, then arm {arm}")
}

/// gen3 `_pane_offer`: (the offered row, its room or None for a DM), or None when the newest owed row names no read.
fn pane_offer(evidence: &Value) -> Option<(Offer, Option<String>)> {
    let row = evidence.get("newest_row").filter(|r| r.is_object())?;
    let id = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())?.to_owned();
    if truthy(row.get("dm")) {
        return Some((Offer { id, dm: true, meld: false }, None));
    }
    let room = row.get("room").and_then(Value::as_str).filter(|s| !s.is_empty())?.to_owned();
    Some((Offer { id, dm: false, meld: truthy(row.get("meld")) }, Some(room)))
}

fn owed_stamps(row: &Value) -> Vec<f64> {
    row.get("undrained_evidence").and_then(|e| e.get("owed_at")).and_then(Value::as_array).into_iter().flatten()
        .filter_map(|v| num(Some(v))).collect()
}

/// A point on this thread's CPU clock and on the wall clock, to charge a part from.
#[derive(Debug, Clone, Copy)]
pub struct Mark {
    cpu: Option<std::time::Duration>,
    wall: Instant,
}

impl Mark {
    pub fn now() -> Mark {
        Mark { cpu: fleetd_infra::time::thread_cpu(), wall: Instant::now() }
    }
}

/// One part of a pass: this thread's CPU and the wall it took, in milliseconds, and how many times it was charged.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub name: String,
    pub cpu_ms: f64,
    pub wall_ms: f64,
    pub calls: u64,
}

/// A pass's cost by part, in the order each part first ran. The bones clock judges a pass by its thread CPU a call
/// (`bones.cost.tick_ms`, `fleet q clock`) and says nothing of where it went; fleetd's beacon pass writes them to
/// `<global>/.state/beacon-pass-parts.json` each run and emits its headline as `beacon.pass.parts` (`fleet q events --type
/// beacon.pass`). A dotted part (`census.walk`) is inside the part
/// its prefix names, so only undotted parts sum to the pass.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Parts {
    pub rows: Vec<Part>,
}

impl Parts {
    fn row(&mut self, name: &str) -> &mut Part {
        if let Some(i) = self.rows.iter().position(|p| p.name == name) {
            return &mut self.rows[i];
        }
        self.rows.push(Part { name: name.to_owned(), cpu_ms: 0.0, wall_ms: 0.0, calls: 0 });
        self.rows.last_mut().expect("just pushed")
    }

    /// Hold `name`'s place before its inner parts run, so the outer part reads first.
    pub fn reserve(&mut self, name: &str) {
        self.row(name);
    }

    /// Charge `name` with the CPU and wall spent since `from`.
    pub fn charge(&mut self, name: &str, from: Mark) {
        let cpu_ms = match (from.cpu, fleetd_infra::time::thread_cpu()) {
            (Some(a), Some(b)) => b.saturating_sub(a).as_secs_f64() * 1000.0,
            _ => 0.0,
        };
        let wall_ms = from.wall.elapsed().as_secs_f64() * 1000.0;
        let row = self.row(name);
        row.cpu_ms += cpu_ms;
        row.wall_ms += wall_ms;
        row.calls += 1;
    }

    /// Run `f`, charged to `name`.
    pub fn time<T>(&mut self, name: &str, f: impl FnOnce() -> T) -> T {
        let from = Mark::now();
        let out = f();
        self.charge(name, from);
        out
    }

    /// The pass's undotted parts summed: its own CPU and wall.
    pub fn total(&self) -> (f64, f64) {
        self.rows.iter().filter(|p| !p.name.contains('.')).fold((0.0, 0.0), |(c, w), p| (c + p.cpu_ms, w + p.wall_ms))
    }

    /// The one line a bones event carries (`bones.event_data_chars` cuts an event at 160): the pass's CPU and wall, its
    /// costliest part and its costliest inner part. The whole table is [Parts::publish]'s file.
    pub fn headline(&self) -> Value {
        let tenth = |v: f64| (v * 10.0).round() / 10.0;
        let (cpu, wall) = self.total();
        let most = |inner: bool| {
            self.rows.iter().filter(|p| p.name.contains('.') == inner).max_by(|a, b| a.cpu_ms.total_cmp(&b.cpu_ms))
                .map_or(Value::Null, |p| json!([p.name, tenth(p.cpu_ms)]))
        };
        json!({"cpu_ms": tenth(cpu), "wall_ms": tenth(wall), "most": most(false), "inner": most(true)})
    }

    /// Write the whole table, stamped `at`, to `<global>/.state/` [PARTS_STATE]: the last pass's cost by part.
    pub fn publish(&self, global: &Path, at: f64) -> Result<(), String> {
        let mut doc = self.value();
        doc["at"] = json!(at);
        write_doc(&global.join(".state").join(PARTS_STATE), &doc)
    }

    /// `{"cpu_ms", "wall_ms", "parts": [{"part", "cpu_ms", "wall_ms", "calls"}]}`, milliseconds to a tenth.
    pub fn value(&self) -> Value {
        let tenth = |v: f64| (v * 10.0).round() / 10.0;
        let (cpu, wall) = self.total();
        json!({
            "cpu_ms": tenth(cpu),
            "wall_ms": tenth(wall),
            "parts": self.rows.iter().map(|p| json!({"part": p.name, "cpu_ms": tenth(p.cpu_ms), "wall_ms": tenth(p.wall_ms), "calls": p.calls})).collect::<Vec<_>>(),
        })
    }
}

/// What one attended pass did (gen3 `post`'s (rep, reg, sent)), and what each part of it cost.
pub struct Posted {
    pub rep: Map<String, Value>,
    pub attended: Attended,
    pub sent: Map<String, Value>,
    pub parts: Parts,
}

impl Posted {
    /// Why the pass itself failed (gen3 `Pass.fire`'s held reason): the roster write, an owed edge or cardinality alarm
    /// whose chat post failed. None when it ran; a fault the census found is a reading, not a failure.
    pub fn failure(&self) -> Option<String> {
        let said = |k: &str| self.sent.get(k).and_then(Value::as_str).map(str::to_owned);
        self.attended.error.clone().or_else(|| said("error")).or_else(|| said("cardinality_error"))
    }

    /// Whether the pass moved anything a reader sees: an edge delivered to #seats, a line typed, a pane-unread notice.
    pub fn moved(&self) -> bool {
        self.sent.get("delivered").and_then(Value::as_array).is_some_and(|d| !d.is_empty())
            || self.sent.contains_key("panewake") || self.sent.contains_key("pane_unread")
    }
}

fn read_doc(path: &Path) -> Result<Option<Value>, String> {
    match fleetd_infra::fs::read_regular(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{} unreadable ({e})", path.display())),
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| format!("{} unreadable ({e})", path.display())),
    }
}

fn write_doc(path: &Path, doc: &Value) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let bytes = serde_json::to_vec(doc).map_err(|e| e.to_string())?;
    crate::store::atomic_write(path, &bytes).map_err(|e| e.to_string())
}

/// Gen3 `Beacons._former_sessions` (`fleetd/seats/beacons.py:889`): every non-empty recent session on `row["sessions"]`
/// that is not the seat's currently bound `bound` session.
pub(crate) fn former_sessions(row: &Map<String, Value>, bound: &str) -> BTreeSet<String> {
    if bound.is_empty() {
        return BTreeSet::new();
    }
    row.get("sessions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty() && *s != bound)
        .map(str::to_owned)
        .collect()
}

impl Beacons {
    /// Stand down every parked beacon whose owning session moved on (gen3 `fleetd/seats/beacons.py:857` `Beacons.reap`,
    /// task/330). Reads the roster checked: an unreadable roster or an unbound row proves no former session stale and
    /// reaps nothing. -> sorted `(seat, kind, pid)` reaped.
    pub(crate) fn reap(&self) -> Vec<(String, Option<String>, u64)> {
        let Some(plane) = self.plane.as_deref() else {
            return Vec::new();
        };
        let (rows, failed) = crate::roster::roster_checked_shared(&self.store);
        if failed {
            return Vec::new();
        }
        let mut reaped = Vec::new();
        for who in plane.parked_seats() {
            let Some(row) = crate::roster::seat_row(&who, &rows) else { continue };
            let Some(bound) = row.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
            let former = former_sessions(row, bound);
            if former.is_empty() {
                continue;
            }
            for (kind, _room, _ambient, pid) in plane.reap_stale(&who, &former, &self.proc_root) {
                reaped.push((who.clone(), kind, pid));
            }
        }
        reaped.sort();
        reaped
    }
    /// The seat's pane-wake ledger (gen3 panewake `_ledger_path`), the one the census's `pane_reach` reads.
    fn ledger_path(&self, seat: &str) -> PathBuf {
        self.store.chat_dir.join("state").join("panewake").join(format!("{}.json", crate::store::slug(seat)))
    }

    /// gen3 `_typed_rows`: lenient, a lost ledger types a row again (the direction that reaches the seat).
    fn ledger_of(&self, seat: &str) -> Ledger {
        Ledger::lenient(match fleetd_infra::fs::read_regular(&self.ledger_path(seat)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        })
    }

    /// gen3 `_record_typed`.
    fn record_typed(&self, seat: &str, row_id: &str) {
        let mut ledger = self.ledger_of(seat);
        ledger.record(row_id, json!(now_epoch()));
        let path = self.ledger_path(seat);
        if let (Some(dir), Ok(bytes)) = (path.parent(), ledger.to_bytes()) {
            let _ = std::fs::create_dir_all(dir);
            let _ = crate::store::atomic_write(&path, &bytes);
        }
    }

    /// gen3 panewake `put`: one line, once per row, off the pane's cooldown (`seats.pane_busy_s`) and, for a line that
    /// names the inbox, off the inbox-attention window (`chat.wake_beaconless_window_s`), through the one typer.
    fn put(&self, side: &dyn PaneSide, p: &Put<'_>) -> Status {
        let mut held = self.pane.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let at = held.origin.elapsed().as_secs_f64();
        if let Some(rid) = p.row_id {
            if self.ledger_of(p.seat).typed(rid) {
                return Some(("already", format!("row {rid} was already typed into its pane")));
            }
        }
        let window = setting_num(side, "chat.wake_beaconless_window_s");
        if let Some(prev) = held.last_attention.get(p.seat).filter(|_| p.beaconless || p.respect_attention) {
            if at - prev < window {
                return Some(("cooldown", format!("idle pane wake naming the inbox already sent {}s ago", (at - prev).max(0.0) as i64)));
            }
        }
        if let Some(prev) = held.last_wake.get(p.seat) {
            if at - prev < setting_num(side, "seats.pane_busy_s") {
                let word = if p.beaconless { "deferred" } else { "cooldown" };
                return Some((word, format!("idle pane send cooldown ({}s since last write)", (at - prev).max(0.0) as i64)));
            }
        }
        if let Some(reserve) = p.reserve {
            if let Err(why) = reserve() {
                return Some(("skipped", why));
            }
        }
        // The door marks the line `[from beacons]`, so the nag's own `[fleet]` mark would say the source twice.
        let line = p.line.strip_prefix("[fleet] ").unwrap_or(p.line);
        match side.type_line(p.seat, line) {
            TypeAs::Sent(_) => {}
            TypeAs::Held(why) => return Some(("held-seat", why)),
            TypeAs::Refused(why) if why.contains(fleetd_seats::duty::HOLDS_TEXT) || why.contains("present") => return Some(("held", why)),
            TypeAs::Refused(why) => return Some(("skipped", why)),
            TypeAs::Usage => return Some(("skipped", "the line was empty".to_owned())),
        }
        held.last_wake.insert(p.seat.to_owned(), at);
        if p.beaconless {
            held.last_attention.insert(p.seat.to_owned(), at);
        }
        // Recorded under the waker's lock, as gen3's `landed()` was: the post door and the beacon pass share this waker,
        // and a row typed by one must read "already" to the other however close the two run.
        if let Some(rid) = p.row_id {
            self.record_typed(p.seat, rid);
        }
        drop(held);
        if let Some(typed) = p.typed {
            typed();
        }
        Some(("sent", format!("typed {} into {}'s pane: {line}", p.what, p.seat)))
    }

    /// gen3 `waker_for`'s callable: the newest owed row's read typed into the seat's idle pane, once per row. The post
    /// door types a pane addressee's row through this same waker (postop.rs `pane_wake_note`, gen3 posttime.py).
    pub(crate) fn wake(&self, side: &dyn PaneSide, seat: &str, row: &Offer, room: Option<&str>) -> Status {
        let record = side.record(seat)?;
        let rearm = !self.seats.hookless(&record);
        let arm = rearm.then(|| own_arm(&self.settings, &record, seat).said());
        let line = wake_line(seat, Some(&row_of(row)), room, arm.as_deref(), true)?;
        if rearm && !side.setting("chat.wake_beaconless").as_bool().unwrap_or(false) {
            return Some(("skipped", "wake disabled by chat.wake_beaconless".to_owned()));
        }
        if let Some(why) = side.mid_turn(seat, &record) {
            return Some(("busy", why));
        }
        self.put(side, &Put { seat, line: &line, row_id: Some(&row.id), reserve: None, typed: None, what: "one read line", beaconless: rearm, respect_attention: false })
    }

    /// gen3 `wake.nag`: the re-arm nag (or the owed row's read, carrying the re-arm) typed into any harness's idle pane.
    fn nag(&self, side: &dyn PaneSide, seat: &str, ask: &NagAsk<'_>) -> Status {
        let record = side.record(seat)?;
        if self.seats.hookless(&record) {
            // A seat only its pane wakes has no wait to arm (ruling 11-25): it is typed its rows' reads, never this.
            return Some(("skipped", "only its pane wakes it, so there is no wait to re-arm".to_owned()));
        }
        let arm = own_arm(&self.settings, &record, seat).said();
        let from_row = ask.row.and_then(|row| wake_line(seat, Some(&row_of(row)), ask.room, Some(&arm), !row.dm).map(|l| (l, Some(row.id.as_str()))));
        let (line, row_id) = from_row.unwrap_or_else(|| (ask.line.clone(), None));
        if let Some(why) = side.mid_turn(seat, &record) {
            return Some(("busy", why));
        }
        if !(ask.still_owed)() {
            return Some(("skipped", "its beacon is live again".to_owned()));
        }
        self.put(side, &Put { seat, line: &line, row_id, reserve: Some(ask.reserve), typed: Some(ask.typed), what: "the re-arm nag", beaconless: false, respect_attention: true })
    }

    fn seen(&self, seat: &str) -> Option<f64> {
        self.pane.lock().unwrap_or_else(std::sync::PoisonError::into_inner).seen.get(seat).copied()
    }
    /// gen3 `home.global_dir / ".state" / name` (fleetd/seats/beacons.py:46, :1034, :1118): the fleet global dir.
    fn state_file(&self, name: &str) -> PathBuf {
        self.store.fleet_global().join(".state").join(name)
    }

    /// The room the pass posts in (gen3 `seatevents.room`, the seats catalog's, default `seats`).
    fn room(&self) -> String {
        self.settings.foreign("seatevents.room").and_then(|v| v.as_str().map(str::to_owned)).filter(|s| !s.is_empty()).unwrap_or_else(|| "seats".to_owned())
    }

    /// One keyed machine row in the pass's room -> delivered. A key already holding a row with other words is an earlier
    /// pass's row whose ack was lost: delivered (gen3 `post.Refused`).
    fn machine_post(&self, text: &str, key: &str) -> Result<bool, String> {
        let seed = crate::agreement::load_machine_seed(&self.store).map_err(|e| format!("the machine key does not read: {e}"))?;
        match crate::post::machine_row(&self.store, &self.room(), SENDER, text, seed.as_ref(), Some(key)) {
            Ok(row) => Ok(row.id.is_some()),
            Err(crate::error::ChatError::KeyReused(_)) => Ok(true),
            Err(e) => Err(e.to_string()),
        }
    }

    fn project_of(&self, seat: &str) -> Option<String> {
        self.seats.record(seat).get("project").and_then(Value::as_str).filter(|p| !p.is_empty()).map(str::to_owned)
    }

    /// gen3 `_lead_for`: the project lead a row about `seat` could name (not the seat itself).
    fn lead_for(&self, seat: &str) -> Option<String> {
        let lead = self.seats.project_lead(&self.project_of(seat)?).ok().flatten()?;
        (lead != seat).then_some(lead)
    }

    /// gen3 `_leads`: THE LEAD PAGING ORDER. Over the whole alarm set, sorted: a seat the row reports unreachable is never
    /// mentioned, a covered or BUSY seat's lead is not woken, and a lead is named only for a seat unreachable for
    /// `beacons.lead_after_samples` passes. An unread lead drops the mention, never the row.
    fn leads(&self, fresh: &[Transition], rep: &Map<String, Value>) -> Vec<String> {
        let rows: BTreeMap<String, &Value> = rep.get("seats").and_then(Value::as_array).into_iter().flatten().map(|r| (field(r, "seat").to_owned(), r)).collect();
        let carried: BTreeMap<&str, &Value> = fresh.iter().filter(|t| truthy(t.1.get("alarm"))).map(|t| (t.0.as_str(), &t.1)).collect();
        let mut alarms: BTreeSet<String> = rows.iter().filter(|(_, r)| edge(r)).map(|(s, _)| s.clone()).collect();
        alarms.extend(carried.keys().map(|s| (*s).to_owned()));
        let working: BTreeSet<&String> = rows.iter().filter(|(_, r)| matches!(field(r, "verdict"), "covered" | "BUSY")).map(|(s, _)| s).collect();
        let after = self.settings.number("beacons.lead_after_samples");
        let mut out = Vec::new();
        for seat in &alarms {
            let count = carried.get(seat.as_str()).and_then(|a| num(a.get("samples"))).filter(|c| *c != 0.0)
                .or_else(|| rows.get(seat).and_then(|r| num(r.get("samples")))).unwrap_or(0.0);
            if working.contains(seat) || count < after {
                continue;
            }
            let Some(project) = self.project_of(seat) else { continue };
            let Ok(Some(lead)) = self.seats.project_lead(&project) else { continue };
            if !alarms.contains(&lead) && !working.contains(&lead) {
                out.push(lead);
            }
        }
        out
    }

    /// gen3 `_post`: the batch's edges in one keyed row; a lead-due delivery is its own row.
    fn post_edges(&self, fresh: &[Transition], rep: &Map<String, Value>) -> bool {
        let text = edge_body(fresh, rep, now_epoch(), &self.leads(fresh, rep), &arm_recipes(&self.settings), Some(self.seats.as_ref()));
        let mut parts: Vec<Value> = fresh.iter().map(|(seat, att, _)| {
            let mut part = vec![json!(seat), att.get("state").cloned().unwrap_or(Value::Null), att.get("since").cloned().unwrap_or(Value::Null)];
            if truthy(att.get("lead_due")) && self.lead_for(seat).is_some() {
                part.push(json!("lead"));
            }
            Value::Array(part)
        }).collect();
        parts.sort_by_key(|p| p.to_string());
        self.machine_post(&text, &py_dumps(&Value::Array(parts))).unwrap_or(false)
    }

    /// gen3 `_post_cardinality`: ONE ROW PER SEAT PER EPISODE; the episode id is minted before the post, so a retry finds the
    /// row its first try wrote. -> posted or held, else nothing owed.
    fn post_cardinality(&self, rep: &Map<String, Value>) -> Result<bool, String> {
        let card = rep.get("cardinality").cloned().unwrap_or(Value::Null);
        let verdict = field(&card, "verdict");
        if verdict != "over" && verdict != "ok" {
            return Ok(false);
        }
        let path = self.state_file(CARDINALITY_STATE);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let lock = path.with_file_name(format!("{CARDINALITY_STATE}.lock"));
        let _held = fleetd_infra::fs::LockGuard::exclusive_until(&lock, std::time::Instant::now() + std::time::Duration::from_secs(10), std::time::Duration::from_millis(5))
            .map_err(|_| "beacon cardinality episode lock refused".to_owned())?;
        let state = match read_doc(&path) {
            Ok(None) => Map::new(),
            Ok(Some(Value::Object(m))) => m,
            _ => return Err("beacon cardinality episode state UNKNOWN; nothing posted".to_owned()),
        };
        let over: Vec<(String, i64)> = if verdict == "over" {
            card.get("over").and_then(Value::as_array).into_iter().flatten()
                .filter_map(|p| Some((p.get(0)?.as_str()?.to_owned(), p.get(1)?.as_i64()?))).collect()
        } else {
            Vec::new()
        };
        let mut episodes = Map::new();
        for (seat, _) in &over {
            let prior = state.get(seat);
            let episode = prior.and_then(|p| p.get("episode")).and_then(Value::as_str).map(str::to_owned);
            let alerted = episode.is_some() && truthy(prior.and_then(|p| p.get("alerted")));
            let id = episode.unwrap_or_else(|| fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>().unwrap_or([0; 8])));
            episodes.insert(seat.clone(), json!({"episode": id, "alerted": alerted}));
        }
        if episodes != state {
            write_doc(&path, &Value::Object(episodes.clone()))?;
        }
        let mut newly: Vec<&(String, i64)> = over.iter().filter(|(s, _)| !truthy(episodes.get(s).and_then(|e| e.get("alerted")))).collect();
        newly.sort();
        if newly.is_empty() {
            return Ok(false);
        }
        let (base, limit) = (num(card.get("baseline")).unwrap_or(0.0), num(card.get("limit")).unwrap_or(0.0));
        for (seat, count) in newly {
            let text = format!("beacons: BEACON CARDINALITY OVER\n{}\n{}", cardinality_line(seat, *count, base, limit), summary(rep));
            let id = episodes.get(seat).and_then(|e| e.get("episode")).cloned().unwrap_or(Value::Null);
            let key = py_dumps(&json!(["cardinality", seat, id]));
            if !self.machine_post(&text, &key)? {
                return Err(format!("cardinality chat delivery for {seat} returned no receipt"));
            }
            if let Some(e) = episodes.get_mut(seat) {
                e["alerted"] = json!(true);
            }
            write_doc(&path, &Value::Object(episodes.clone()))?;
        }
        Ok(true)
    }

    /// gen3 `record_stops`: a stopped-beacon record for every seat this pass PROVED has no live beacon; a seat with a live
    /// beacon (or only a pane) has its record cleared. -> the seats recorded.
    fn record_stops(&self, rep: &Map<String, Value>) -> Vec<String> {
        let (global, now) = (&self.store.global_dir, now_epoch());
        let mut recorded = Vec::new();
        for row in rep.get("seats").and_then(Value::as_array).into_iter().flatten() {
            let seat = field(row, "seat");
            if seat.is_empty() {
                continue;
            }
            if field(row, "verdict") == "covered" || truthy(row.get("pane_woken")) {
                registry::clear_stopped(global, seat);
                continue;
            }
            let ended = |k: &str| row.get(k).and_then(Value::as_array).filter(|a| !a.is_empty()).cloned();
            let ends: Vec<String> = ended("expired").or_else(|| ended("terminal")).unwrap_or_default().iter().map(|i| field(i, "cause").to_owned()).collect();
            let died = field(row, "verdict") == "WAKING" && !ends.is_empty() && !ends.iter().any(|c| registry::ONCE_HOWS.contains(&c.as_str()));
            if field(row, "verdict") != "DEAF" && !died {
                continue;
            }
            let why = row.get("why").and_then(Value::as_str).filter(|w| !w.is_empty()).unwrap_or("no live beacon");
            let how = row.get("terminal").and_then(Value::as_array).into_iter().flatten().map(|i| field(i, "cause"))
                .find(|c| registry::STOPPED_HOWS.contains(c)).unwrap_or("unknown");
            if registry::record_stopped(global, seat, 0, how, Some(why), Some("census"), &judged_waits(row), now).is_ok() {
                recorded.push(seat.to_owned());
            }
        }
        recorded
    }

    /// gen3 `post_pane_unread`: one #seats row per (pane seat, overdue wake) whose answer cannot be read, addressed to the
    /// seat's project lead; said once per wake. -> the seats told.
    fn post_pane_unread(&self, rep: &Map<String, Value>) -> Result<Vec<String>, String> {
        let path = self.state_file(PANE_UNREAD);
        let mut said = match read_doc(&path) {
            Ok(Some(Value::Object(m))) => m,
            _ => Map::new(),
        };
        let (mut told, now) = (Vec::new(), now_epoch());
        for row in rep.get("seats").and_then(Value::as_array).into_iter().flatten() {
            let (Some(unread), seat) = (row.get("pane_unread").filter(|u| u.is_object()), field(row, "seat")) else { continue };
            if seat.is_empty() {
                continue;
            }
            let mark = match unread.get("wake") { Some(Value::String(w)) if !w.is_empty() => w.clone(), _ => "ledger".to_owned() };
            if said.get(seat).and_then(Value::as_str) == Some(mark.as_str()) {
                continue;
            }
            let lead = self.project_of(seat).and_then(|p| self.seats.project_lead(&p).ok().flatten());
            let mention = lead.filter(|l| l != seat).map(|l| format!("@{l} ")).unwrap_or_default();
            let what = match num(unread.get("at")) {
                Some(at) => format!("a wake (row {mark}) was typed into its pane {} ago, past beacons.pane_answer_s", age(now - at)),
                None => "its pane-wake ledger did not read".to_owned(),
            };
            let why = unread.get("why").and_then(Value::as_str).filter(|w| !w.is_empty()).unwrap_or("?");
            let text = format!("{mention}beacons: PANE REACH UNREAD — seat {seat}: {what}, and whether it answered cannot be read: {why}. Only its pane wakes it, so look at the pane (`fleet seat where {seat}`).");
            if !self.machine_post(&text, &format!("pane-unread:{seat}:{mark}")).unwrap_or(false) {
                continue;
            }
            said.insert(seat.to_owned(), json!(mark));
            told.push(seat.to_owned());
        }
        if !told.is_empty() {
            write_doc(&path, &Value::Object(said))?;
        }
        Ok(told)
    }

    /// gen3 `armed`: a waiter of its own in the process census, or a wait parked on this fleetd. An unread census is no beacon.
    fn armed(&self, seat: &str) -> bool {
        if self.plane.as_ref().is_some_and(|p| p.parked(seat)) {
            return true;
        }
        let procs = self.seats.procs();
        procs.waiters.iter().any(|(k, w)| k.eq_ignore_ascii_case(seat) && !w.is_empty())
    }

    /// gen3 `_page_a2a_slo_lead`: the seat's project lead paged ONCE per overdue (seat, ask row).
    fn page_a2a_slo_lead(&self, seat: &str, rid: &str, room: Option<&str>, age_s: f64, now: f64) -> bool {
        let path = self.state_file(A2A_SLO);
        let mut said = match read_doc(&path) {
            Ok(Some(Value::Object(m))) => m,
            _ => Map::new(),
        };
        let key = format!("{seat}:{rid}");
        if said.contains_key(&key) {
            return false;
        }
        let lead = self.lead_for(seat).map(|l| format!("@{l} ")).unwrap_or_default();
        let place = room.map_or_else(|| "DM".to_owned(), |r| format!("room #{r}"));
        let text = format!("{lead}[ACT] beacons: A2A answer SLO — seat {seat} has unanswered ask {rid} ({place}) for {} (past beacons.a2a_page_lead_s). Check the seat (`fleet seat where {seat}`).", age(age_s));
        if !self.machine_post(&text, &format!("a2a-slo:{seat}:{rid}")).unwrap_or(false) {
            return false;
        }
        said.insert(key, json!(now));
        if said.len() > 500 {
            let mut ordered: Vec<(String, Value)> = said.into_iter().collect();
            ordered.sort_by(|a, b| num(Some(&a.1)).unwrap_or(0.0).partial_cmp(&num(Some(&b.1)).unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal));
            said = ordered.split_off(ordered.len() - 500).into_iter().collect();
        }
        write_doc(&path, &Value::Object(said)).is_ok()
    }

    /// gen3 `_a2a_slo_step`: re-deliver an open ask at `beacons.a2a_redeliver_s` and page the lead once at
    /// `beacons.a2a_page_lead_s`, for a non-resting seat. -> a line was typed.
    fn a2a_slo_step(&self, side: &dyn PaneSide, seat: &str, row: &Value, now: f64) -> bool {
        if field(row, "verdict") == "RESTING" || !self.seats.rest(seat, now).0.is_empty() {
            return false;
        }
        let Some(evidence) = row.get("undrained_evidence").filter(|e| e.is_object()) else { return false };
        let owed = owed_stamps(row);
        let Some((offer, room)) = (!owed.is_empty()).then(|| pane_offer(evidence)).flatten() else { return false };
        let (oldest, newest) = (owed.iter().copied().fold(f64::INFINITY, f64::min), owed.iter().copied().fold(f64::NEG_INFINITY, f64::max));
        let age_s = now - oldest;
        let mut did_type = false;
        if age_s >= self.settings.number("beacons.a2a_redeliver_s") && self.seen(seat) != Some(newest) {
            let status = self.wake(side, seat, &offer, room.as_deref()).map(|s| s.0);
            if matches!(status, Some("sent" | "queued" | "cooldown" | "already")) {
                self.mark_seen(seat, newest);
            }
            did_type = matches!(status, Some("sent" | "queued"));
        }
        if age_s >= self.settings.number("beacons.a2a_page_lead_s") {
            self.page_a2a_slo_lead(seat, &offer.id, room.as_deref(), age_s, now);
        }
        did_type
    }

    fn mark_seen(&self, seat: &str, newest: f64) {
        self.pane.lock().unwrap_or_else(std::sync::PoisonError::into_inner).seen.insert(seat.to_owned(), newest);
    }

    /// A seat only its pane wakes is offered the newest row its own inbox lists UNREAD (`Pending::newest_unread`, the
    /// `fleet chat read --dm` reader) and not offered yet. The backlog census's owed rows (`owed_offer`) need the seat's
    /// session bound, and a pane seat whose main files none (a Devin main) reads "session binding UNKNOWN" there once
    /// its one-shot wait has exited (12-15 00:33Z: a room row naming such a seat was never typed into its pane).
    fn inbox_offer(&self, seat: &str) -> Option<((Offer, Option<String>), f64)> {
        let (row, room, at) = crate::pending::Pending { store: &self.store, settings: &self.settings }.newest_unread(seat)?;
        if at <= self.seen(seat).unwrap_or(0.0) {
            return None;
        }
        let id = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())?.to_owned();
        Some(match room {
            None => ((Offer { id, dm: true, meld: false }, None), at),
            Some(room) => ((Offer { id, dm: false, meld: truthy(row.get("meld")) }, Some(room)), at),
        })
    }

    /// gen3 `_owed_offer`: the newest row the seat has not read and has not been offered, with its stamp.
    fn owed_offer(&self, seat: &str, row: &Value) -> Option<((Offer, Option<String>), f64)> {
        let newest = owed_stamps(row).into_iter().reduce(f64::max)?;
        if newest <= self.seen(seat).unwrap_or(0.0) {
            return None;
        }
        Some((pane_offer(row.get("undrained_evidence")?)?, newest))
    }

    /// gen3 `rearm_pass`, THE BEACON KEEPER: every seat with a live agent and no live beacon is handed its way back. A seat only
    /// its pane wakes is typed its newest unread row's read, once per row, and nothing else; a DEAF seat owing a row is typed
    /// that row's read (carrying the re-arm); any other no-beacon seat is typed the re-arm nag, a repair attempt of its
    /// attendance spell (due past `beacons.rearm_verify_s`, at most `beacons.rearm_typed_bound` a spell). -> the seats typed.
    fn rearm_pass(&self, side: &dyn PaneSide, rep: &Map<String, Value>, attendance: &Attendance, images: &BTreeMap<String, Value>) -> Vec<String> {
        let (now, mut typed) = (now_epoch(), Vec::new());
        for row in rep.get("seats").and_then(Value::as_array).into_iter().flatten() {
            let seat = field(row, "seat");
            let verdict = field(row, "verdict");
            let pane = truthy(row.get("pane_woken"));
            if seat.is_empty() || verdict == "RESTING" {
                continue;
            }
            if !NO_BEACON.contains(&verdict) && !pane {
                if self.settings.flag("beacons.a2a_slo_enabled") && self.a2a_slo_step(side, seat, row, now) {
                    typed.push(seat.to_owned());
                }
                continue;
            }
            let image = images.get(seat).filter(|i| i.is_object());
            if pane {
                if let Some(((o, room), newest)) = self.inbox_offer(seat) {
                    let status = self.wake(side, seat, &o, room.as_deref()).map(|s| s.0);
                    if matches!(status, Some("sent" | "queued" | "cooldown" | "already")) {
                        self.mark_seen(seat, newest);
                    }
                    if matches!(status, Some("sent" | "queued")) {
                        typed.push(seat.to_owned());
                    }
                }
                continue;
            }
            let mut offer = self.owed_offer(seat, row);
            if verdict == "DEAF" {
                if let Some(((o, room), newest)) = offer.clone() {
                    let status = self.wake(side, seat, &o, room.as_deref()).map(|s| s.0);
                    // "already" is this row in the waker's ledger; "cooldown" a line typed inside the busy window, which
                    // covers this offer. Anything else is retried, and the nag below may carry it.
                    if matches!(status, Some("sent" | "queued" | "cooldown" | "already")) {
                        self.mark_seen(seat, newest);
                        offer = None;
                    }
                    if matches!(status, Some("sent" | "queued")) {
                        if status == Some("sent") {
                            if let Some(img) = image {
                                if let Some(attempt) = attendance.install(seat, Some(img), now, Some("rearm"), Some(&NO_BEACON)) {
                                    attendance.settle(seat, "typed", &attempt, "", now_epoch());
                                }
                            }
                        }
                        typed.push(seat.to_owned());
                        continue;
                    }
                }
            }
            let Some(img) = image else { continue };
            if row.get("agent") != Some(&Value::Bool(true)) || field(img, "state") != verdict || !repair_due(img, now, &self.settings) {
                continue;
            }
            let held: RefCell<Option<String>> = RefCell::new(None);
            let reserve = || -> Result<(), String> {
                let attempt = attendance.install(seat, None, now_epoch(), Some("rearm"), Some(&NO_BEACON)).ok_or_else(|| "no re-arm nag is due for this seat".to_owned())?;
                *held.borrow_mut() = Some(attempt);
                Ok(())
            };
            let landed = || {
                if let Some(attempt) = held.borrow().as_deref() {
                    attendance.settle(seat, "typed", attempt, "", now_epoch());
                }
            };
            // The census and the seat's wake path disagree only where the census PROVED waiters of the seat registered and
            // running and no wake path of its, on a DEAF seat: the nag is then the registry's reconcile, keyed to those waits.
            let registered = verdict == "DEAF" && (truthy(row.get("ghosts")) || truthy(row.get("nonwaking")));
            let arm = own_arm(&self.settings, &side.record(seat).unwrap_or_default(), seat).said();
            let line = if registered {
                format!("[fleet] {}", reconcile_line(seat, &judged_waits(row), &arm))
            } else {
                nag_line(seat, false, false, &arm)
            };
            let still_owed = || !self.armed(seat);
            let (row_offer, room) = match &offer {
                Some(((o, room), _)) => (Some(o), room.as_deref()),
                None => (None, None),
            };
            let ask = NagAsk { reserve: &reserve, typed: &landed, row: row_offer, room, line, still_owed: &still_owed };
            if matches!(self.nag(side, seat, &ask).map(|s| s.0), Some("sent" | "queued")) {
                typed.push(seat.to_owned());
            }
        }
        typed
    }

    /// gen3 `post`: one attended pass. `side` is fleetd's own clock's pane side; without one nothing is typed. -> what
    /// it read, attended and sent.
    pub fn post(&self, selected: Option<&[String]>, side: Option<&dyn PaneSide>) -> Posted {
        let (mut sent, mut parts) = (Map::new(), Parts::default());
        let now = now_epoch();
        let pruned = parts.time("prune", || registry::prune(&registry::registry_dir(&self.store.global_dir), now, &self.proc_root, &self.settings, true));
        if let Err(e) = pruned {
            sent.insert("prune_error".into(), json!(e.to_string()));
        }
        parts.reserve("census");
        let from = Mark::now();
        let mut rep = self.census_parted(selected, now_epoch(), &mut parts);
        parts.charge("census", from);
        let attendance = Attendance::new(self.store.clone(), self.settings.clone());
        let attended = parts.time("attend", || attendance.attend(&mut rep, now_epoch(), selected.is_none()));
        if attended.error.is_some() {
            return Posted { rep, attended, sent, parts };
        }
        let from = Mark::now();
        // A lead page owed for a seat with no lead to name is spent without a row: it would only repeat the edge.
        let (quiet, transitions): (Vec<Transition>, Vec<Transition>) = attended.transitions.iter().cloned().partition(|t| {
            truthy(t.1.get("lead_due")) && truthy(t.1.get("alarm")) == truthy(t.1.get("alarmed")) && self.lead_for(&t.0).is_none()
        });
        if !quiet.is_empty() {
            if let Ok(_edge) = attendance.edge_lock() {
                if let Ok(pending) = attendance.pending(&quiet) {
                    let _ = attendance.acknowledge(&pending); // still owed when it fails: the next pass spends it
                }
            }
        }
        let delivered = attendance.deliver(&transitions, |fresh| self.post_edges(fresh, &rep));
        parts.charge("deliver", from);
        sent.insert("chat".into(), json!(delivered.chat));
        sent.insert("alarms".into(), json!(delivered.alarms));
        sent.insert("delivered".into(), json!(delivered.delivered));
        sent.insert("error".into(), json!(delivered.error));
        if let Err(e) = parts.time("cardinality", || self.post_cardinality(&rep)) {
            sent.insert("cardinality_error".into(), json!(e));
        }
        parts.time("stops", || {
            let _ = self.reap();
            self.record_stops(&rep);
        });
        match parts.time("pane_unread", || self.post_pane_unread(&rep)) {
            Ok(told) if !told.is_empty() => {
                sent.insert("pane_unread".into(), json!(told));
            }
            Ok(_) => {}
            Err(e) => {
                sent.insert("pane_unread_error".into(), json!(e));
            }
        }
        if let Some(side) = side {
            let woke = parts.time("rearm", || self.rearm_pass(side, &rep, &attendance, &attended.images));
            if !woke.is_empty() {
                sent.insert("panewake".into(), json!(woke));
            }
        }
        Posted { rep, attended, sent, parts }
    }

    /// gen3 `serve`'s `--post` answer: exit 0 clean, 1 the census ran and found faults, 2 the pass itself failed.
    pub fn post_answer(&self, selected: Option<&[String]>, as_json: bool, side: Option<&dyn PaneSide>) -> CliAnswer {
        let posted = self.post(selected, side);
        let shown = if selected.is_some() { posted.rep.clone() } else { crate::beaconcensus::compact(&posted.rep) };
        let lines: Vec<String> = if as_json {
            serde_json::to_string_pretty(&Value::Object(shown)).unwrap_or_default().lines().map(str::to_owned).collect()
        } else {
            render_with(&posted.rep, &arm_recipes(&self.settings), Some(self.seats.as_ref()))
        };
        let mut answer = CliAnswer::out(0, lines);
        if let Some(e) = &posted.attended.error {
            answer.rc = 2;
            answer.notes = vec![format!("fleet beacons: register write failed ({e}) — attendance not recorded")];
            return answer;
        }
        if let Some(c) = &posted.attended.census {
            answer.notes.push(format!("fleet beacons: the attended census was not recorded ({c})"));
        }
        if let Some(e) = posted.sent.get("cardinality_error").and_then(Value::as_str) {
            answer.notes.push(format!("fleet beacons: cardinality chat post failed ({e}) — the alarm stays owed and re-posts next pass"));
        }
        if posted.sent.get("chat") != Some(&Value::Bool(true)) {
            let e = posted.sent.get("error").and_then(Value::as_str).unwrap_or("None");
            answer.notes.push(format!("fleet beacons: chat post failed ({e}) — the edge stays owed and re-posts next pass"));
            answer.rc = 2;
            return answer;
        }
        if posted.sent.contains_key("cardinality_error") {
            answer.rc = 2;
            return answer;
        }
        let rep = &posted.rep;
        let some = |k: &str| rep.get(k).and_then(Value::as_array).is_some_and(|a| !a.is_empty());
        let over = rep.get("cardinality").map(|c| field(c, "verdict") == "over").unwrap_or(false);
        answer.rc = if some("unreachable") || some("vacant") || some("ghosts") || over { 1 } else { 0 };
        answer
    }
}

/// Python's `json.dumps` spelling (", " and ": " separators) for a key gen3's own passes wrote under the same name.
pub fn py_dumps(v: &Value) -> String {
    match v {
        Value::Array(items) => format!("[{}]", items.iter().map(py_dumps).collect::<Vec<_>>().join(", ")),
        Value::Object(map) => format!("{{{}}}", map.iter().map(|(k, v)| format!("{}: {}", Value::from(k.as_str()), py_dumps(v))).collect::<Vec<_>>().join(", ")),
        Value::Number(n) if n.is_f64() => {
            let f = n.as_f64().unwrap_or(0.0);
            if f.fract() == 0.0 && f.abs() < 1e16 { format!("{f:.1}") } else { format!("{f}") }
        }
        other => other.to_string(),
    }
}
