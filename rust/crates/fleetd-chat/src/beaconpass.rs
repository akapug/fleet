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
//! NOT PORTED, NAMED: the pass's give-way to hook bodies in flight (`loopfirst.yielding`).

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

/// The last attended pass's cost by part under `<global>/.state` ([Parts::publish]).
pub const PARTS_STATE: &str = "beacon-pass-parts.json";

/// How fleet's line to an agent on another computer begins after its name (duty 8's lane-fill writes it).
pub const READY_ON: &str = "[fleet] ready on ";

pub type Status = Option<(&'static str, String)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub id: String,
    pub dm: bool,
    pub meld: bool,
    pub owner_line: Option<String>,
}

impl Offer {
    /// Build an offer from a chat row; for the owner's own proven console row, carry its whole rendered delivery line.
    pub(crate) fn from_row(settings: &crate::settings::Settings, seat: &str, row: &Map<String, Value>, room: Option<&str>) -> Option<Self> {
        let id = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())?.to_owned();
        let dm = room.is_none() || truthy(row.get("dm"));
        let meld = !dm && (truthy(row.get("meld")) || row.get("text").and_then(Value::as_str).is_some_and(|t| t.contains("[MELD ")));
        let owner_line = crate::wake::speaker_header(row, settings)
            .starts_with(crate::names::OWNER_HEADER)
            .then(|| {
                let where_ = match room {
                    None => " dm".to_owned(),
                    Some("main") => String::new(),
                    Some(r) if r.starts_with(crate::store::DM_PREFIX) => " dm".to_owned(),
                    Some(r) => format!(" #{r}"),
                };
                crate::wake::delivery_line(row, &where_, seat, &[seat.to_owned()], settings)
            });
        Some(Self { id, dm, meld, owner_line })
    }
}

/// What the pass asks of duty 2 to hand a seat its way back; fleetd's front binds it over the seats duty. Unbound
/// (`fleet beacons --post` by hand), the pass types into no pane.
pub trait PaneSide {
    /// The seat's register record, None when it has none.
    fn record(&self, seat: &str) -> Option<Map<String, Value>>;
    /// Why no agent of the seat runs in its pane, or None: a line typed there would go to a bare shell.
    fn no_agent(&self, seat: &str) -> Option<String>;
    /// One line through the `fleet seat type` door, marked `[from beacons]` (the hold gate, the empty-box proof, the
    /// presence box): the one typer every fleetd pass shares.
    fn type_line(&self, seat: &str, line: &str) -> TypeAs;
    /// A setting as the front's catalog resolves it, read at each use (`chat.wake_beaconless`, `seats.box_stuck_s`).
    fn setting(&self, key: &str) -> Value;
}

#[derive(Debug)]
pub struct PaneHeld {
    seen: BTreeMap<String, f64>,
    last_attention: BTreeMap<String, f64>,
    box_since: BTreeMap<String, f64>,
    box_told: BTreeSet<String>,
    origin: Instant,
}

impl Default for PaneHeld {
    fn default() -> Self {
        PaneHeld {
            seen: BTreeMap::new(),
            last_attention: BTreeMap::new(),
            box_since: BTreeMap::new(),
            box_told: BTreeSet::new(),
            origin: fleetd_infra::time::instant_now(),
        }
    }
}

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

use fleetd_infra::time::now_epoch;

pub fn alarm_line(seat: &str, att: &Value, now: f64, recipes: &[String], seats: Option<&dyn SeatSide>) -> String {
    let reference = num(att.get("covered")).filter(|v| *v != 0.0).or_else(|| num(att.get("seen")));
    let how_long = reference.map_or_else(|| "never seen answering".to_owned(), |r| format!("unreachable for {}", age(now - r)));
    let why = |default: &str| att.get("why").and_then(Value::as_str).filter(|w| !w.is_empty()).unwrap_or(default).to_owned();
    match field(att, "state") {
        "DEAF-IN-EFFECT" => format!("DEAF-IN-EFFECT SEAT {seat} — {}. Every liveness surface reads healthy and the delivery still did not become a turn, so re-arming the beacon fixes nothing: the pane itself has to take a turn.", why("?")),
        "DEAF" if truthy(att.get("pane")) => format!("UNREACHABLE THROUGH ITS PANE: SEAT {seat} — {}. Only its pane wakes it, so no wait is a remedy: look at the pane itself (`fleet seat where {seat}`).", why("a typed wake went unanswered")),
        "DEAF" => {
            let typed = att.get("repair").filter(|e| field(e, "outcome") == "typed").and_then(|e| num(e.get("closed_at")))
                .map_or_else(String::new, |at| format!(" Fleet typed it its re-arm {} ago, and it has not armed.", age(now - at)));
            format!("DEAF SEAT {seat} — {how_long}: {}. It must re-arm {} to be reachable here.{typed}", why("no live beacon, so fleet cannot wake it"), remedy_for_seat(seat, None, recipes, seats))
        }
        _ => format!("UNREACHABLE SEAT {seat} — {how_long}: {}. No beacon could be PROVEN live and the seat could not be classified, so this is a POSSIBLE outage, not a clean bill.", why("?")),
    }
}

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
            "RESTING" if fleetd_seats::wake::rest::says_answers(field(att, "why")) => format!("rests for pace: {}", field(att, "why")),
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

pub fn judged_waits(row: &Value) -> Vec<(u64, u64)> {
    ["ghosts", "nonwaking"].iter().flat_map(|k| row.get(*k).and_then(Value::as_array).cloned().unwrap_or_default())
        .filter_map(|item| Some((item.get("pid")?.as_u64()?, item.get("starttime")?.as_u64()?)))
        .collect()
}

pub fn reconcile_line(seat: &str, waiters: &[(u64, u64)], arm: &str) -> String {
    let stops = if waiters.is_empty() {
        format!("`fleet chat wait --down --seat {seat}`")
    } else {
        waiters.iter().map(|(p, s)| format!("`fleet chat wait --down --seat {seat} --waiter {p}:{s}`")).collect::<Vec<_>>().join(", ")
    };
    format!("a waiter of this seat is registered and running but is not waking you: run {stops}, then arm {arm}")
}

fn pane_offer(evidence: &Value) -> Option<(Offer, Option<String>)> {
    let row = evidence.get("newest_row").filter(|r| r.is_object())?;
    let id = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())?.to_owned();
    if truthy(row.get("dm")) {
        return Some((Offer { id, dm: true, meld: false, owner_line: None }, None));
    }
    let room = row.get("room").and_then(Value::as_str).filter(|s| !s.is_empty())?.to_owned();
    Some((Offer { id, dm: false, meld: truthy(row.get("meld")), owner_line: None }, Some(room)))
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

    /// The one line a bones event carries (its data is cut at 160 chars on the line): the pass's CPU and wall, its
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

pub struct Posted {
    pub rep: Map<String, Value>,
    pub attended: Attended,
    pub sent: Map<String, Value>,
    pub parts: Parts,
}

impl Posted {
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

fn offer_wake_line(seat: &str, row: &Offer, room: Option<&str>, arm: Option<&str>, say_read: bool) -> Option<String> {
    match row.owner_line.as_deref() {
        Some(whole) => Some(match arm {
            Some(arm) => format!("{whole}; then re-arm your waiter: {arm}"),
            None => whole.to_owned(),
        }),
        None => wake_line(seat, Some(&row_of(row)), room, arm, say_read),
    }
}

impl Beacons {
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
    fn ledger_path(&self, seat: &str) -> PathBuf {
        self.store.chat_dir.join("state").join("panewake").join(format!("{}.json", crate::store::slug(seat)))
    }

    fn ledger_of(&self, seat: &str) -> Ledger {
        Ledger::lenient(match fleetd_infra::fs::read_regular(&self.ledger_path(seat)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        })
    }

    fn record_typed(&self, seat: &str, row_id: &str) {
        let mut ledger = self.ledger_of(seat);
        ledger.record(row_id, json!(now_epoch()));
        let path = self.ledger_path(seat);
        if let (Some(dir), Ok(bytes)) = (path.parent(), ledger.to_bytes()) {
            let _ = std::fs::create_dir_all(dir);
            let _ = crate::store::atomic_write(&path, &bytes);
        }
    }

    fn put(&self, side: &dyn PaneSide, p: &Put<'_>) -> Status {
        let mut held = self.pane.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let at = fleetd_infra::time::instant_now().saturating_duration_since(held.origin).as_secs_f64();
        if let Some(rid) = p.row_id {
            if self.ledger_of(p.seat).typed(rid) {
                return Some(("already", format!("row {rid} was already typed into its pane")));
            }
        }
        const WAKE_BEACONLESS_WINDOW_S: f64 = 600.0;
        let window = WAKE_BEACONLESS_WINDOW_S;
        if let Some(prev) = held.last_attention.get(p.seat).filter(|_| p.beaconless || p.respect_attention) {
            if at - prev < window {
                return Some(("cooldown", format!("a line naming its inbox went in {}s ago", (at - prev).max(0.0) as i64)));
            }
        }
        if let Some(reserve) = p.reserve {
            if let Err(why) = reserve() {
                return Some(("skipped", why));
            }
        }
        // The door marks the line `[from beacons]`, so the nag's own `[fleet]` mark would say the source twice.
        let line = p.line.strip_prefix("[fleet] ").unwrap_or(p.line);
        let receipt = match side.type_line(p.seat, line) {
            TypeAs::Sent(receipt) => {
                held.box_since.remove(p.seat);
                held.box_told.remove(p.seat);
                receipt
            }
            TypeAs::Held(why) => return Some(("held-seat", why)),
            TypeAs::Refused(why) if why.contains(fleetd_seats::host::PERSONS_LINE) => {
                let since = *held.box_since.entry(p.seat.to_owned()).or_insert(at);
                let span = setting_num(side, "seats.box_stuck_s");
                let tell = span > 0.0 && at - since >= span && held.box_told.insert(p.seat.to_owned());
                drop(held);
                if tell && !self.tell_box_stuck(p.seat, at - since) {
                    self.pane.lock().unwrap_or_else(std::sync::PoisonError::into_inner).box_told.remove(p.seat);
                }
                return Some(("held", why));
            }
            TypeAs::Refused(why) if [fleetd_seats::duty::HOLDS_TEXT, "present", fleetd_seats::host::BOX_UNKNOWN].iter().any(|word| why.contains(word)) => return Some(("held", why)),
            TypeAs::Refused(why) => return Some(("skipped", why)),
            TypeAs::Usage => return Some(("skipped", "the line was empty".to_owned())),
        };
        if p.beaconless {
            held.last_attention.insert(p.seat.to_owned(), at);
        }
        if let Some(rid) = p.row_id {
            self.record_typed(p.seat, rid);
        }
        drop(held);
        if let Some(typed) = p.typed {
            typed();
        }
        // A guest seat has no pane: its row started a session (fleetd-seats guestdoor.rs), and the receipt says so.
        if receipt.starts_with(fleetd_seats::duty::GUEST_STARTED) {
            return Some(("sent", receipt));
        }
        Some(("sent", format!("typed {} into {}'s pane: {line}", p.what, p.seat)))
    }

    pub(crate) fn wake(&self, side: &dyn PaneSide, seat: &str, row: &Offer, room: Option<&str>) -> Status {
        let record = side.record(seat)?;
        let rearm = !self.seats.guest(seat) && !self.seats.hookless(&record);
        let arm = rearm.then(|| own_arm(&self.settings, &record, seat).said());
        let line = offer_wake_line(seat, row, room, arm.as_deref(), true)?;
        const WAKE_BEACONLESS: bool = true;
        if rearm && !WAKE_BEACONLESS {
            return Some(("skipped", "wake disabled".to_owned()));
        }
        if let Some(why) = side.no_agent(seat) {
            return Some(("skipped", why));
        }
        self.put(side, &Put { seat, line: &line, row_id: Some(&row.id), reserve: None, typed: None, what: "one read line", beaconless: rearm, respect_attention: false })
    }

    /// A person's line has stood in `seat`'s input box for `stood_s`, past `seats.box_stuck_s`, and every line fleet owes
    /// the seat waits behind it: one row in the pass's room, addressed to its project lead, once a standing (the waker
    /// forgets it once a line goes in). Nothing is ever typed over the line. -> the row was delivered.
    fn tell_box_stuck(&self, seat: &str, stood_s: f64) -> bool {
        let mention = self.lead_for(seat).map(|lead| format!("@{lead} ")).unwrap_or_default();
        let text = format!(
            "{mention}beacons: A LINE STANDS IN THE BOX — seat {seat}: a person's line has stood in its input box for {}, past seats.box_stuck_s. Fleet types nothing over it, so the lines it owes the seat wait until the box is empty or the line is sent. Look at the pane (`fleet seat where {seat}`).",
            age(stood_s)
        );
        let key = format!("box-stuck:{seat}:{}", (now_epoch() - stood_s) as i64);
        self.machine_post(&text, &key).unwrap_or(false)
    }

    fn nag(&self, side: &dyn PaneSide, seat: &str, ask: &NagAsk<'_>) -> Status {
        let record = side.record(seat)?;
        if self.seats.guest(seat) || self.seats.hookless(&record) {
            // A seat only its pane wakes has no wait to arm: it is typed its rows' reads, never this.
            return Some(("skipped", "only its pane wakes it, so there is no wait to re-arm".to_owned()));
        }
        let arm = own_arm(&self.settings, &record, seat).said();
        let from_row = ask.row.and_then(|row| offer_wake_line(seat, row, ask.room, Some(&arm), !row.dm).map(|l| (l, Some(row.id.as_str()))));
        let (line, row_id) = from_row.unwrap_or_else(|| (ask.line.clone(), None));
        if let Some(why) = side.no_agent(seat) {
            return Some(("skipped", why));
        }
        if !(ask.still_owed)() {
            return Some(("skipped", "its beacon is live again".to_owned()));
        }
        self.put(side, &Put { seat, line: &line, row_id, reserve: Some(ask.reserve), typed: Some(ask.typed), what: "the re-arm nag", beaconless: false, respect_attention: true })
    }

    fn seen(&self, seat: &str) -> Option<f64> {
        self.pane.lock().unwrap_or_else(std::sync::PoisonError::into_inner).seen.get(seat).copied()
    }
    fn state_file(&self, name: &str) -> PathBuf {
        self.store.fleet_global().join(".state").join(name)
    }

    /// The room the pass posts in (default `seats`).
    fn room(&self) -> String {
        "seats".to_owned()
    }

    /// One keyed machine row in the pass's room -> delivered.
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

    fn lead_for(&self, seat: &str) -> Option<String> {
        // Substitute only for pages. guest_row checks the authored lead before starting a guest.
        let project = self.project_of(seat)?;
        let lead = self.seats.project_lead(&project).ok().flatten()?;
        let lead = fleetd_seats::team::instead(self.store.fleet_global(), &project, lead, now_epoch());
        (lead != seat).then_some(lead)
    }

    fn leads(&self, fresh: &[Transition], rep: &Map<String, Value>) -> Vec<String> {
        let rows: BTreeMap<String, &Value> = rep.get("seats").and_then(Value::as_array).into_iter().flatten().map(|r| (field(r, "seat").to_owned(), r)).collect();
        let carried: BTreeMap<&str, &Value> = fresh.iter().filter(|t| truthy(t.1.get("alarm"))).map(|t| (t.0.as_str(), &t.1)).collect();
        let mut alarms: BTreeSet<String> = rows.iter().filter(|(_, r)| edge(r)).map(|(s, _)| s.clone()).collect();
        alarms.extend(carried.keys().map(|s| (*s).to_owned()));
        let working: BTreeSet<&String> = rows.iter().filter(|(_, r)| matches!(field(r, "verdict"), "covered" | "BUSY")).map(|(s, _)| s).collect();
        let after = crate::attendance::LEAD_AFTER_SAMPLES;
        let mut out = Vec::new();
        for seat in &alarms {
            let count = carried.get(seat.as_str()).and_then(|a| num(a.get("samples"))).filter(|c| *c != 0.0)
                .or_else(|| rows.get(seat).and_then(|r| num(r.get("samples")))).unwrap_or(0.0);
            if working.contains(seat) || count < after {
                continue;
            }
            let Some(lead) = self.lead_for(seat) else { continue };
            if !alarms.contains(&lead) && !working.contains(&lead) {
                out.push(lead);
            }
        }
        out
    }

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
            .map_err(|e| fleetd_infra::fs::lock_refusal(&lock, &e, "beacon cardinality episode lock refused"))?;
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

    fn record_stops(&self, rep: &Map<String, Value>) -> Vec<String> {
        let (global, now) = (&self.store.global_dir, now_epoch());
        let mut recorded = Vec::new();
        let mut ended_seats: BTreeSet<(String, String)> = BTreeSet::new();
        for row in rep.get("seats").and_then(Value::as_array).into_iter().flatten() {
            let seat = field(row, "seat");
            if seat.is_empty() {
                continue;
            }
            if field(row, "verdict") == "covered" || truthy(row.get("pane_woken")) {
                registry::clear_stopped(global, seat);
                continue;
            }
            // A retired seat is an end at once, whatever its beacon reads; a restart asked and still promised is not one.
            let record = self.seats.record(seat);
            let retired = truthy(record.get("retired"));
            let restart_pending = crate::look::restarting(&self.store, seat);
            let ended = |k: &str| row.get(k).and_then(Value::as_array).filter(|a| !a.is_empty()).cloned();
            let ends: Vec<String> = ended("expired").or_else(|| ended("terminal")).unwrap_or_default().iter().map(|i| field(i, "cause").to_owned()).collect();
            let died = field(row, "verdict") == "WAKING" && !ends.is_empty() && !ends.iter().any(|c| registry::ONCE_HOWS.contains(&c.as_str()));
            let deaf = field(row, "verdict") == "DEAF" || died;
            // A reading proves the seat's program GONE only when the census read `agent` false (never null: an unknown
            // reading proves nothing) — or the seat is retired on purpose.
            let gone = row.get("agent").and_then(Value::as_bool) == Some(false);
            // This reading's proof about the program: retired or agent false is GONE (stamps gone_at), agent true is
            // ALIVE (removes a stale gone_at), agent null is UNKNOWN (leaves gone_at as it is).
            let agent_proof = if retired { Some(false) } else { row.get("agent").and_then(Value::as_bool) };
            if deaf {
                let why = row.get("why").and_then(Value::as_str).filter(|w| !w.is_empty()).unwrap_or("no live beacon");
                let how = row.get("terminal").and_then(Value::as_array).into_iter().flatten().map(|i| field(i, "cause"))
                    .find(|c| registry::STOPPED_HOWS.contains(c)).unwrap_or("unknown");
                if registry::record_stopped(global, seat, 0, how, Some(why), Some("census"), &judged_waits(row), now, agent_proof).is_ok() {
                    recorded.push(seat.to_owned());
                }
            } else if agent_proof == Some(true) {
                if let Some(mut held) = registry::stopped(global, seat, now) {
                    if held.as_object_mut().is_some_and(|m| m.remove("gone_at").is_some()) {
                        let _ = crate::store::atomic_write(&registry::stopped_path(global, seat), &serde_json::to_vec(&held).unwrap_or_default());
                    }
                }
            }
            if restart_pending {
                continue;
            }
            // DEAF alone is not an end: a seat whose program is still ALIVE (the census read `agent` true) has no live
            // beacon this pass and may answer any moment, so live work is never reassigned on a deaf spell. Only a
            // program PROVEN GONE (the census read `agent` false) or a seat retired on purpose is an end.
            if !gone && !retired {
                continue;
            }
            let retired_at = record.get("retired_at").and_then(Value::as_f64);
            if !retired {
                let Some(s) = registry::stopped(global, seat, now) else {
                    continue;
                };
                let Some(t) = s.get("gone_at").and_then(Value::as_f64) else {
                    continue;
                };
                if now - t < registry::ENDED_AFTER_S {
                    continue;
                }
            }
            // The stamp the notice is keyed to: the seat's own retired stamp when its record holds one, else the seat's
            // own name. Neither moves while the seat stays ended, so one end speaks once. `now` never keys a notice, and
            // neither does a stopped record's `at`: the record expires after STOPPED_TTL_S and is written again at a
            // new `at`, which would speak again every TTL.
            let stamp = retired_at.map(|t| format!("ended:{}", t as i64)).unwrap_or_else(|| format!("ended:{seat}"));
            ended_seats.insert((seat.to_owned(), stamp));
        }
        if !ended_seats.is_empty() {
            self.tell_ended(&ended_seats);
        }
        recorded
    }

    /// One notice per asker of an ended seat: every open [ACT] row it still owes that asker, in ONE keyed notice naming
    /// the count, so an asker of a seat with no program and no start pending stops waiting on an answer nobody can give.
    /// [`crate::ackop::tell_ask_state`] keys the row to (ask, transition, by, stamp), and the stamp is a record that does
    /// not move while the seat stays ended, so a later pass of the same end writes nothing.
    fn tell_ended(&self, ended: &BTreeSet<(String, String)>) {
        let pending = crate::pending::Pending { store: &self.store, settings: &self.settings };
        for (seat, stamp) in ended {
            let Ok(asks) = pending.open_asks(seat) else { continue };
            // (asker) -> (how many open [ACT] rows it owes this seat, one of their ids)
            let mut owed: BTreeMap<String, (usize, String)> = BTreeMap::new();
            for ask in &asks {
                if !ask.act {
                    continue;
                }
                let held = owed.entry(ask.from.clone()).or_insert((0, String::new()));
                held.0 += 1;
                if held.1.is_empty() {
                    held.1 = ask.id.clone();
                }
            }
            for (asker, (count, ask_id)) in owed {
                let plural = count != 1;
                let reason = format!(
                    "{seat} has ended; give its {} open {} to somebody else or withdraw {}",
                    count,
                    if plural { "asks" } else { "ask" },
                    if plural { "them" } else { "it" }
                );
                let _ = crate::ackop::tell_ask_state(
                    &self.store,
                    &crate::ackop::AskStateChange {
                        ask_id: &ask_id,
                        asker: &asker,
                        from_state: "open",
                        to_state: "nobody there",
                        by: "fleet",
                        reason: &reason,
                        key_detail: Some(stamp),
                    },
                    self.plane.as_deref(),
                );
            }
        }
    }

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
            let guest = truthy(unread.get("guest"));
            if guest && field(row, "verdict") == "RESTING" {
                continue;
            }
            let mark = match unread.get("wake") { Some(Value::String(w)) if !w.is_empty() => w.clone(), _ => "ledger".to_owned() };
            if said.get(seat).and_then(Value::as_str) == Some(mark.as_str()) {
                continue;
            }
            let mention = self.lead_for(seat).map(|l| format!("@{l} ")).unwrap_or_default();
            let what = match num(unread.get("at")) {
                Some(at) => format!("a wake (row {mark}) was typed into its pane {} ago, past beacons.pane_answer_s", age(now - at)),
                None => "its pane-wake ledger did not read".to_owned(),
            };
            let why = unread.get("why").and_then(Value::as_str).filter(|w| !w.is_empty()).unwrap_or("?");
            let text = format!("{mention}beacons: PANE REACH UNREAD — seat {seat}: {what}, and whether it answered cannot be read: {why}. Only its pane wakes it, so look at the pane (`fleet seat where {seat}`).");
            let text = if guest {
                format!("{mention}beacons: A GUEST GAVE NO ANSWER — seat {seat}: {why}. The row still waits in its inbox and starts nothing more by itself. Look at the log of its sessions on its own machine.")
            } else {
                text
            };
            if !self.machine_post(&text, &format!("pane-unread:{seat}:{mark}")).unwrap_or(false) {
                continue;
            }
            if guest {
                self.record_typed(seat, &format!("{}{mark}", crate::beaconcensus::GUEST_TOLD));
            }
            said.insert(seat.to_owned(), json!(mark));
            told.push(seat.to_owned());
        }
        if !told.is_empty() {
            write_doc(&path, &Value::Object(said))?;
        }
        Ok(told)
    }

    fn armed(&self, seat: &str) -> bool {
        if self.plane.as_ref().is_some_and(|p| p.parked(seat)) {
            return true;
        }
        let procs = self.seats.procs();
        procs.waiters.iter().any(|(k, w)| k.eq_ignore_ascii_case(seat) && !w.is_empty())
    }

    fn mark_seen(&self, seat: &str, newest: f64) {
        self.pane.lock().unwrap_or_else(std::sync::PoisonError::into_inner).seen.insert(seat.to_owned(), newest);
    }

    pub(crate) fn guest_row(&self, seat: &str, row: &Map<String, Value>, room: Option<&str>) -> bool {
        let text = |m: &Map<String, Value>, k: &str| m.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        let ready = format!("@{seat} {READY_ON}");
        if text(row, "from").as_deref() == Some("bones") && text(row, "text").is_some_and(|t| t.contains(&ready)) {
            return self.seats.guest_on_our_key(seat);
        }
        let guest = self.seats.record(seat);
        let (Some(own), Some(project), Some(from)) = (text(&guest, "room"), text(&guest, "project"), text(row, "from")) else { return false };
        if room != Some(own.as_str()) || from.eq_ignore_ascii_case(seat) || crate::wait::is_service_sender(&self.settings, row)
            || crate::address::declared_fyi(&text(row, "text").unwrap_or_default()) {
            return false;
        }
        text(&self.seats.record(&from), "project").as_deref() == Some(project.as_str())
            || self.seats.project_lead(&project).ok().flatten().is_some_and(|lead| lead.eq_ignore_ascii_case(&from))
    }

    /// Whether `seat` is a guest a post's row starts no session of ([`Self::guest_row`]).
    pub(crate) fn guest_keeps(&self, seat: &str, row: &Map<String, Value>, room: Option<&str>) -> bool {
        self.seats.guest(seat) && (self.guest_reads_itself(seat) || !self.guest_row(seat, row, room))
    }

    pub(crate) fn guest_reads_itself(&self, seat: &str) -> bool { self.seats.guest_reads_itself(seat) }

    /// One more session for a row whose first gave no answer. -> it started, and the row's ledger holds both starts.
    fn guest_again(&self, side: &dyn PaneSide, seat: &str, id: &str) -> bool {
        let _held = self.pane.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !matches!(side.type_line(seat, "read your inbox"), TypeAs::Sent(_)) {
            return false;
        }
        self.record_typed(seat, id);
        self.record_typed(seat, &format!("{}{id}", crate::beaconcensus::GUEST_AGAIN));
        true
    }

    /// A seat only its pane wakes is offered the newest row its own inbox lists UNREAD (`Pending::newest_unread`, the
    /// `fleet chat read --dm` reader) and not offered yet. The backlog census's owed rows (`owed_offer`) need the
    /// seat's session bound, and a pane seat whose main files none (a Devin main) reads "session binding UNKNOWN" there
    /// once its one-shot wait has exited.
    fn inbox_offer(&self, seat: &str) -> Option<((Offer, Option<String>), f64)> {
        let may = |row: &Map<String, Value>, room: Option<&str>| !self.guest_keeps(seat, row, room);
        let (row, room, at) = crate::pending::Pending { store: &self.store, settings: &self.settings }.newest_unread(seat, &may)?;
        if at <= self.seen(seat).unwrap_or(0.0) {
            return None;
        }
        let offer = Offer::from_row(&self.settings, seat, &row, room.as_deref())?;
        Some(((offer, room), at))
    }

    fn owed_offer(&self, seat: &str, row: &Value) -> Option<((Offer, Option<String>), f64)> {
        let newest = owed_stamps(row).into_iter().reduce(f64::max)?;
        if newest <= self.seen(seat).unwrap_or(0.0) {
            return None;
        }
        let (mut offer, room) = pane_offer(row.get("undrained_evidence")?)?;
        let room_key = room.as_deref().map(crate::store::slug).unwrap_or_else(|| crate::store::dm_room(seat));
        let path = self.store.room_key_path(&room_key);
        let full = match crate::span_index::read_single_row_for_display_path(&path, &offer.id) {
            Ok(Some(Some(view))) => Some(view.row),
            _ => crate::rows::read_checked_path(&self.store, &path)
                .rows
                .iter()
                .find(|m| m.get("id").and_then(Value::as_str) == Some(offer.id.as_str()))
                .cloned(),
        };
        if let Some(full) = full {
            if let Some(rich) = Offer::from_row(&self.settings, seat, &full, room.as_deref()) {
                offer.owner_line = rich.owner_line;
            }
        }
        Some(((offer, room), newest))
    }

    fn rearm_pass(&self, side: &dyn PaneSide, rep: &Map<String, Value>, attendance: &Attendance, images: &BTreeMap<String, Value>, heard: &mut Option<(&'static str, String)>) -> Vec<String> {
        let (now, mut typed) = (now_epoch(), Vec::new());
        for row in rep.get("seats").and_then(Value::as_array).into_iter().flatten() {
            let seat = field(row, "seat");
            let verdict = field(row, "verdict");
            let pane = truthy(row.get("pane_woken"));
            if seat.is_empty() || verdict == "RESTING" {
                continue;
            }
            if !NO_BEACON.contains(&verdict) && !pane {
                continue;
            }
            let image = images.get(seat).filter(|i| i.is_object());
            if let Some(id) = row.get("guest_again").and_then(Value::as_str) {
                if self.guest_again(side, seat, id) {
                    typed.push(seat.to_owned());
                }
                continue;
            }
            if pane {
                if let Some(((o, room), newest)) = self.inbox_offer(seat) {
                    let status = self.wake(side, seat, &o, room.as_deref()).map(|s| s.0);
                    if matches!(status, Some("sent" | "already")) {
                        self.mark_seen(seat, newest);
                    }
                    if status == Some("sent") {
                        typed.push(seat.to_owned());
                    }
                }
                continue;
            }
            // A BUSY seat reads its rows at its next hook, so none is typed to it a second time: it is typed its re-arm alone.
            let mut offer = None;
            if verdict == "DEAF" {
                offer = self.owed_offer(seat, row);
                if let Some(((o, room), newest)) = offer.clone() {
                    let status = self.wake(side, seat, &o, room.as_deref()).map(|s| s.0);
                    // "already" is this row in the waker's ledger; "cooldown" a line that sent it to its inbox inside
                    // chat.wake_beaconless_window_s, which covers peer read pointers (not an untyped proven console owner
                    // row). Anything else is offered again, and the nag below may carry it.
                    let covered = matches!(status, Some("sent" | "already"))
                        || (status == Some("cooldown") && o.owner_line.is_none());
                    if covered {
                        self.mark_seen(seat, newest);
                        offer = None;
                    }
                    if status == Some("sent") {
                        if let Some(img) = image {
                            if let Some(attempt) = attendance.install(seat, Some(img), now, Some("rearm"), Some(&NO_BEACON)) {
                                attendance.settle(seat, "typed", &attempt, "", now_epoch());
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
            let arm = own_arm(&self.settings, &side.record(seat).unwrap_or_default(), seat);
            // What a working seat lacks: a follower lives through its turns, so one gone for beacons.rearm_grace_s is owed its
            // re-arm. A one-shot's wait ended by ringing it into this turn, and its turn end arms the next: nothing is owed.
            let grace = crate::beacons::REARM_GRACE_S;
            if verdict == "BUSY" && !(arm.warm && num(img.get("since")).is_some_and(|at| now - at >= grace)) {
                continue;
            }
            let line = if registered {
                format!("[fleet] {}", reconcile_line(seat, &judged_waits(row), &arm.said()))
            } else {
                let shell = ", as this tool call and not in a shell,";
                nag_line(seat, false, false, &if arm.warm { format!("{}{shell}", arm.said()) } else { arm.said() })
            };
            let still_owed = || !self.armed(seat);
            let (row_offer, room) = match offer.as_ref() {
                Some(((o, room), _)) => (Some(o), room.as_deref()),
                None => (None, None),
            };
            let ask = NagAsk { reserve: &reserve, typed: &landed, row: row_offer, room, line, still_owed: &still_owed };
            *heard = self.nag(side, seat, &ask);
            if matches!(heard, Some(("sent", _))) {
                typed.push(seat.to_owned());
            }
        }
        typed
    }

    /// THE KEEPER ASKED FOR ONE SEAT, off its clock (fleetd-seats seatdots.rs, at its first look at a dead beacon): the
    /// same census, attendance and `rearm_pass`, so the same reservation and spell bound, over that
    /// seat's row alone. -> (whether that was a try: false while it only waits; what it did, and the command by hand).
    pub fn rearm_one(&self, seat: &str, side: &dyn PaneSide) -> (bool, String) {
        let arm = own_arm(&self.settings, &side.record(seat).unwrap_or_default(), seat);
        let (counts, what) = self.rearm_asked(seat, side, arm.warm);
        (counts, format!("{what}; by hand: fleet seat type {seat} --text 'arm your inbox beacon now: {}'", arm.call))
    }

    fn rearm_asked(&self, seat: &str, side: &dyn PaneSide, warm: bool) -> (bool, String) {
        if !crate::attendance::PASS_ENABLED {
            return (true, "the beacon keeper is off, so nothing was typed".into());
        }
        let mut rep = self.census(Some(&[seat.to_owned()]));
        let attendance = Attendance::new(self.store.clone(), self.settings.clone()).off_clock();
        let attended = attendance.attend(&mut rep, now_epoch(), false);
        if let Some(why) = attended.error {
            return (true, format!("the beacon keeper could not record its reading: {why}"));
        }
        let mut heard = None;
        if !self.rearm_pass(side, &rep, &attendance, &attended.images, &mut heard).is_empty() {
            return (true, "the beacon keeper typed it its way back".into());
        }
        let verdict = rep.get("seats").and_then(Value::as_array).and_then(|rows| rows.first()).map_or("", |row| field(row, "verdict"));
        let typed = attended.images.values().any(|img| img["repair"]["outcome"] == "typed");
        match heard {
            Some((_, why)) => (true, format!("the beacon keeper did not type it: {why}")),
            None if verdict == "WAKING" => (false, "it is arming itself (WAKING), so the beacon keeper waits".into()),
            None if verdict == "BUSY" && !warm => (typed, "the beacon keeper does not re-arm a one-shot beacon while the seat is BUSY".into()),
            None if typed => {
                (true, "the beacon keeper had typed its re-arm already, and types it again after beacons.rearm_verify_s, at most beacons.rearm_typed_bound times".into())
            }
            None if verdict == "BUSY" => (false, "it reads its rows at its next hook, and the beacon keeper types its re-arm once its beacon is gone for beacons.rearm_grace_s".into()),
            None => (true, format!("the beacon keeper typed nothing: its census reads it {verdict}")),
        }
    }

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
        // Typed before the edges are told: a seat typed its way back in this pass is one its alarm waits for.
        if let Some(side) = side {
            let woke = parts.time("rearm", || self.rearm_pass(side, &rep, &attendance, &attended.images, &mut None));
            if !woke.is_empty() {
                sent.insert("panewake".into(), json!(woke));
            }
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
        Posted { rep, attended, sent, parts }
    }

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

#[cfg(test)]
mod nag_owner_tests {
    use super::*;

    // danger: login: pane wake/nag could drop proven owner console words or expand a peer row past the read pointer
    #[test]
    fn offer_wake_line_carries_proven_owner_whole_and_keeps_peer_pointer() {
        let whole = format!("[fleet chat dm \u{2192} seat-a @2026-12-24T17:00:00Z] robin: {}12345678) {}NAG_2000_TAIL", crate::names::OWNER_HEADER, "n".repeat(1980));
        let owner = Offer { id: "row1".into(), dm: true, meld: false, owner_line: Some(whole) };
        let got = offer_wake_line("seat-a", &owner, None, Some("fleet chat wait --seat seat-a"), false).unwrap();
        assert!(got.contains("NAG_2000_TAIL") && got.ends_with("then re-arm your waiter: fleet chat wait --seat seat-a"), "{got}");
        let peer = Offer { id: "row2".into(), dm: true, meld: false, owner_line: None };
        let peer_got = offer_wake_line("seat-a", &peer, None, Some("fleet chat wait --seat seat-a"), false).unwrap();
        assert!(peer_got.contains("fleet chat read --dm") && !peer_got.contains("NAG_2000_TAIL"), "{peer_got}");
    }
}
