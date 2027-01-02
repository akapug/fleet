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
use crate::beaconcensus::{age, arm_recipes, cardinality_line, hook_waited, own_arm, remedy_for_seat, render_with, summary, Beacons, SeatSide, SENDER, STARTS_AGAIN};
use crate::beacons as registry;
use crate::settings::Settings;
use fleetd_infra::duty::CliAnswer;
use fleetd_seats::duty::{TypeAs, TURN_RUNS};
use fleetd_seats::wake::panewake::{nag_line, wake_line, Ledger, Row};
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::time::Instant;
use std::collections::{btree_map::Entry, BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The cardinality episode latch under `<global>/.state`: {seat: {"episode": id, "alerted": bool}}.
pub const CARDINALITY_STATE: &str = "beacon-cardinality.json";
/// The pane-unread ledger under `<global>/.state`: {seat: the last wake said}.
pub const PANE_UNREAD: &str = "beacons-pane-unread.json";

/// The last attended pass's cost by part under `<global>/.state` ([Parts::publish]).
pub const PARTS_STATE: &str = "beacon-pass-parts.json";

/// How fleet's line to an agent on another computer begins after its name (duty 8's lane-fill writes it).
pub const READY_ON: &str = "[fleet] ready on ";

/// Match the signed project in the opening ask, not a mention or command quoted later.
/// stand::untaken wraps the flagged ask; land::next posts it directly. A notice
/// without a runnable full tip, a read-first ask or an area read is not for a guest.
fn landing_read(body: &str, seat: &str, project: &str) -> bool {
    let Some(ask) = body.strip_prefix(&format!("[ACT] @{seat} ")) else { return false };
    let rank = match ask.strip_prefix(&format!("fleet land, {project}: [ACT] ")) {
        Some(inner) => inner.strip_prefix("URGENT (deletes/migration — read before live) ").unwrap_or(inner),
        None => ask.strip_prefix("URGENT ").unwrap_or(ask),
    };
    let Some((_, subject)) = rank.strip_prefix("first-rank read (").and_then(|s| s.split_once("), ")) else { return false };
    let Some(change) = subject.strip_prefix(&format!("{project}: ")) else { return false };
    let Some((notice, run)) = change.split_once(" — run: fleet land read ") else { return false };
    notice.contains(" landed flagged unread (") && run.split_once(' ').is_some_and(|(tip, args)| {
        tip.len() == 40 && tip.bytes().all(|b| b.is_ascii_hexdigit()) && args.split_whitespace().next() == Some("WORDS")
    })
}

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
        let meld = !dm && (truthy(row.get("meld")) || fleetd_infra::chat_lead::heard(row).is_some_and(|t| t.contains("[MELD ")));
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
    /// Whether a line with a stranger's words in it reaches the agent as a message, whatever stands in it: typed key by key, a `!`
    /// in it makes OpenCode run the line as a command (fleetd-seats `PaneHost::pastes`).
    fn pastes(&self, _seat: &str) -> bool {
        false
    }
    /// A setting as the front's catalog resolves it, read at each use.
    fn setting(&self, key: &str) -> Value;
    /// Whether a turn of `seat`, which has no window, runs now; None when that did not read.
    fn turn_runs(&self, seat: &str) -> Option<bool> {
        Some(self.no_agent(seat).is_none())
    }
    /// How long a person's line may stand in a pane's input box before the waker tells its project lead (default 600 s).
    fn box_stuck_s(&self) -> f64 {
        BOX_STUCK_DEFAULT_S
    }
}

/// The most messages one turn's line names, as a ring's (doorbell.rs).
const TURN_ROWS_MAX: usize = 24;
/// How old a row's second turn is before its end is judged: the process census is that long behind a start.
const TURN_SETTLE_S: f64 = 60.0;

/// The turn a windowless seat is started on: every message that waits, oldest first, and how it ends.
fn turn_line(ids: &[String]) -> String {
    let (count, them) = if ids.len() == 1 { ("A message waits".to_owned(), "it") } else { (format!("{} messages wait", ids.len()), "each, oldest first") };
    format!("[from {SENDER}] {count} for you: fleet chat read --id {} \u{b7} read {them} whole (--full) and answer where it was asked (--reply-to its id); where no answer is needed, `fleet chat ack ID done`. Then end your turn: a later message starts your next one, in this same session.", ids.join(","))
}

/// How long a person's line may stand at rest in a pane's input box before telling its project lead (600 s).
pub const BOX_STUCK_DEFAULT_S: f64 = 600.0;

/// So long after it was asked an agent that has not answered yet is told again of its row ([`Beacons::ring`]): three times.
const RING_AGAIN_S: [f64; 3] = [300.0, 1800.0, 10_800.0];

#[derive(Debug)]
pub struct PaneHeld {
    seen: BTreeMap<String, f64>,
    last_attention: BTreeMap<String, f64>,
    box_since: BTreeMap<String, f64>,
    box_told: BTreeSet<String>,
    /// The rows of each seat whose wake was held: their senders were told that they go in by themselves.
    owed: BTreeMap<String, BTreeSet<String>>,
    /// The windowless seats whose waiting rows could not start a turn yet, and those a turn is being started for now, with
    /// whether another row asked meanwhile.
    turns_owed: BTreeSet<String>,
    turns_starting: BTreeMap<String, bool>,
    origin: Instant,
}

impl Default for PaneHeld {
    fn default() -> Self {
        PaneHeld {
            seen: BTreeMap::new(),
            last_attention: BTreeMap::new(),
            box_since: BTreeMap::new(),
            box_told: BTreeSet::new(),
            owed: BTreeMap::new(),
            turns_owed: BTreeSet::new(),
            turns_starting: BTreeMap::new(),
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

fn num(v: Option<&Value>) -> Option<f64> {
    v.filter(|v| !v.is_boolean()).and_then(Value::as_f64).filter(|f| f.is_finite())
}

use fleetd_infra::time::now_epoch;

pub fn alarm_line(seat: &str, att: &Value, now: f64, recipes: &[String], seats: Option<&dyn SeatSide>, settings: Option<&Settings>) -> String {
    let reference = num(att.get("covered")).filter(|v| *v != 0.0).or_else(|| num(att.get("seen")));
    let how_long = reference.map_or_else(|| "never seen answering".to_owned(), |r| format!("unreachable for {}", age(now - r)));
    let why = |default: &str| att.get("why").and_then(Value::as_str).filter(|w| !w.is_empty()).unwrap_or(default).to_owned();
    match field(att, "state") {
        "DEAF-IN-EFFECT" => format!("DEAF-IN-EFFECT SEAT {seat} — {}. Every liveness surface reads healthy and the delivery still did not become a turn, so re-arming the beacon fixes nothing: the pane itself has to take a turn.", why("?")),
        "DEAF" if truthy(att.get("pane")) => format!("UNREACHABLE THROUGH ITS PANE: SEAT {seat} — {}. Only its pane wakes it, so no wait is a remedy: look at the pane itself (`fleet seat where {seat}`).", why("a typed wake went unanswered")),
        "DEAF" => {
            let waited = hook_waited(seat, seats, settings);
            let typed = att.get("repair").filter(|e| field(e, "outcome") == "typed").and_then(|e| num(e.get("closed_at")))
                .map_or_else(String::new, |at| if waited {
                    format!(" Fleet typed it a line {} ago, and no wait of it stands yet.", age(now - at))
                } else {
                    format!(" Fleet typed it its re-arm {} ago, and it has not armed.", age(now - at))
                });
            let remedy = if waited {
                STARTS_AGAIN.to_owned()
            } else {
                format!("It must re-arm {} to be reachable here.", remedy_for_seat(seat, None, recipes, seats))
            };
            format!("DEAF SEAT {seat} — {how_long}: {}. {remedy}{typed}", why("no live beacon, so fleet cannot wake it"))
        }
        _ => format!("UNREACHABLE SEAT {seat} — {how_long}: {}. No beacon could be PROVEN live and the seat could not be classified, so this is a POSSIBLE outage, not a clean bill.", why("?")),
    }
}

pub fn edge_body(fresh: &[Transition], rep: &Map<String, Value>, now: f64, leads: &[String], recipes: &[String], seats: Option<&dyn SeatSide>, settings: Option<&Settings>) -> String {
    let (mut lines, mut alarm) = (Vec::new(), false);
    for (seat, att, prior) in fresh {
        if truthy(att.get("alarm")) {
            alarm = true;
            lines.push(alarm_line(seat, att, now, recipes, seats, settings));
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
    let then = if arm.is_empty() { "; Fleet's own wait starts again with this line".to_owned() } else { format!(", then arm {arm}") };
    format!("a waiter of this seat is registered and running but is not waking you: run {stops}{then}")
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
    /// A seat's verdict is a reading, not a failed pass. A registry the pass could not list is a failure even
    /// when the affected seats read UNPROVEN and therefore owe no alarm.
    pub fn failure(&self) -> Option<String> {
        self.attended.error.clone().or_else(|| {
            ["error", "cardinality_error", "prune_error"].iter().find_map(|k| self.sent.get(*k)?.as_str().map(str::to_owned))
        })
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
            Some(arm) if !arm.is_empty() => format!("{whole}; then re-arm your waiter: {arm}"),
            _ => whole.to_owned(),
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
        self.record_all(seat, [row_id.to_owned()]);
    }

    fn record_all(&self, seat: &str, keys: impl IntoIterator<Item = String>) {
        let mut ledger = self.ledger_of(seat);
        for key in keys { ledger.record(&key, json!(now_epoch())); }
        self.keep_ledger(seat, &ledger);
    }

    fn keep_ledger(&self, seat: &str, ledger: &Ledger) {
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
        let typed = match p.row_id {
            Some(id) => crate::delivery::typing_row(&self.store, p.seat, id, || side.type_line(p.seat, line)),
            None => side.type_line(p.seat, line),
        };
        let receipt = match typed {
            TypeAs::Sent(receipt) => {
                held.box_since.remove(p.seat);
                held.box_told.remove(p.seat);
                receipt
            }
            TypeAs::Held(why) => return Some(("held-seat", why)),
            TypeAs::Refused(why) if [fleetd_seats::host::PERSONS_LINE, fleetd_seats::host::UNTOLD_BOX].iter().any(|word| why.contains(word)) => {
                let since = *held.box_since.entry(p.seat.to_owned()).or_insert(at);
                let span = side.box_stuck_s();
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
        if !self.seats.guest(seat) && fleetd_seats::recipe::headless(&record) {
            return self.turn(side, seat, Some(&row.id));
        }
        let rearm = !self.seats.guest(seat) && !self.seats.hookless(&record);
        let arm = rearm.then(|| own_arm(&self.settings, &record, seat).typed());
        let whole = room.filter(|_| !rearm && !self.seats.guest(seat) && row.owner_line.is_none() && !row.dm).and_then(|room| self.question_whole(seat, &row.id, room)).filter(|_| side.pastes(seat));
        let line = match &whole {
            Some(line) => line.clone(),
            None => offer_wake_line(seat, row, room, arm.as_deref(), true)?,
        };
        // The owner's page reads what an agent with hooks says in its window; of this one it may see the answer that is sent alone.
        let line = if row.owner_line.is_some() && !rearm && !self.seats.guest(seat) { format!("{line} [{}]", crate::render::answer_him(&row.id)) } else { line };
        if rearm && !side.setting("chat.wake_beaconless").as_bool().unwrap_or(true) {
            return Some(("skipped", "wake disabled by chat.wake_beaconless".to_owned()));
        }
        if let Some(why) = side.no_agent(seat) {
            return Some(("skipped", why));
        }
        // Before the first key: the agent's first tool call can come before this door knows that the line went in, and would say the
        // question a second time, which an agent takes for a new one. A note left by a kill in between costs one read.
        if whole.is_some() {
            if let Err(why) = crate::delivery::record_handed(&self.store, seat, &[(room.unwrap_or_default().to_owned(), row.id.clone())]) {
                return Some(("skipped", format!("that it is handed over could not be noted: {why}")));
            }
        }
        let status = self.put(side, &Put { seat, line: &line, row_id: Some(&row.id), reserve: None, typed: None, what: "one read line", beaconless: rearm, respect_attention: false });
        if whole.is_some() && !matches!(status, Some(("sent", _))) {
            if let Err(why) = crate::delivery::take_back_handed(&self.store, seat, &row.id) {
                eprintln!("fleetd: the row {} was not typed into {seat}'s pane, and stays noted as handed over: {why}", row.id);
            }
        }
        // The owner's row, or a question from elsewhere, stands whole in that line: its agent has been shown it, as by a read.
        if let (Some(("sent", _)), true) = (&status, whole.is_some() || row.owner_line.is_some()) {
            let room = room.map_or_else(|| crate::store::dm_room(seat), str::to_owned);
            if let Err(why) = crate::delivery::record_whole(&self.store, &room, seat, std::slice::from_ref(&row.id)) {
                eprintln!("fleetd: the row {} typed whole into {seat}'s pane was not kept as shown: {why}", row.id);
            }
        }
        let mut held = self.pane.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match status.as_ref().map(|s| s.0) {
            Some("held" | "held-seat") => { held.owed.entry(seat.to_owned()).or_default().insert(row.id.clone()); }
            Some("sent" | "already") => if held.owed.get_mut(seat).is_some_and(|ids| { ids.remove(&row.id); ids.is_empty() }) { held.owed.remove(seat); },
            _ => {}
        }
        status
    }

    fn question_whole(&self, seat: &str, id: &str, room: &str) -> Option<String> {
        let (at, row) = crate::locate::row_by_id_for_seat(&self.store, id, seat)?;
        let text = row.get("text").and_then(Value::as_str)?;
        if at != crate::store::slug(room) || !crate::post::brings_a_person(&row) || text.len() > crate::wake::act_row_bytes(&self.settings)
            || crate::delivery::whole_ids(&self.store, seat)?.contains(id) || crate::delivery::handed_ids(&self.store, seat).contains(id)
            || (crate::pending::Pending { store: &self.store, settings: &self.settings }).others_wait(seat, room, id) {
            return None;
        }
        let (line, whole) = crate::wake::render_delivery(&row, &format!(" #{room}"), seat, &[seat.to_owned()], &self.settings);
        whole.then(|| line + &crate::render::foreign_note(&row))
    }

    /// THE WAKE OF A SEAT WITH NO WINDOW: one turn for every message that waits, started where a pane seat's line would be
    /// typed (fleetd-seats turndoor.rs), in the session the seat had. A message that comes while a turn runs stays owed and
    /// goes with the others into the next. A turn that ended and left its row unanswered (it was killed, its provider refused
    /// it) is started once more for that row, never a third time: its lead is told, as of a start that failed
    /// `RESUME_TRIES_PER_BOOT` times. Every step stands in the seat's ledger, so a restart of fleet repeats none.
    /// `offered`: the row a post just wrote. None when nothing waits.
    fn turn(&self, side: &dyn PaneSide, seat: &str, offered: Option<&str>) -> Status {
        let held = || self.pane.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // The start runs outside the waker's lock: it takes seconds, and may itself post a row that asks this waker.
        match held().turns_starting.entry(seat.to_owned()) {
            Entry::Occupied(mut asked) => {
                asked.insert(true);
                return Some(("held-seat", "a turn of it is being started, and this message goes into the next one".to_owned()));
            }
            Entry::Vacant(free) => { free.insert(false); }
        }
        let (status, owed) = self.turn_started(side, seat, offered);
        let mut held = held();
        let asked = held.turns_starting.remove(seat).unwrap_or(false);
        if owed || asked { held.turns_owed.insert(seat.to_owned()); } else { held.turns_owed.remove(seat); }
        status
    }

    /// [`Self::turn`]'s one look. -> what it came to, and whether the seat is still owed a turn.
    fn turn_started(&self, side: &dyn PaneSide, seat: &str, offered: Option<&str>) -> (Status, bool) {
        use crate::beaconcensus::{GUEST_AGAIN, GUEST_TOLD, TURN, TURN_FAILED};
        // One small file answers for a seat at rest, however long its messages wait.
        let (rests, why) = self.seats.rest(seat, now_epoch());
        if !rests.is_empty() {
            return (Some(("held-seat", why)), true);
        }
        match side.turn_runs(seat) {
            Some(false) => {}
            Some(true) => return (Some(("held-seat", format!("{TURN_RUNS}, and this message goes into the next one"))), true),
            None => return (Some(("held-seat", "whether a turn of it runs did not read, so it is asked again".to_owned())), true),
        }
        let (now, ledger) = (now_epoch(), self.ledger_of(seat));
        let stamp = |lead: &str, id: &str| num(ledger.rows.get(&format!("{lead}{id}")));
        let mut rows = crate::pending::Pending { store: &self.store, settings: &self.settings }.turn_rows(seat);
        if let Some(id) = offered.filter(|id| !rows.iter().any(|r| r.id == **id)) {
            rows.push(crate::inbox::TurnRow { id: id.to_owned(), room: crate::store::dm_room(seat), from: String::new(), waits: true });
        }
        let (mut due, mut lost) = (Vec::new(), Vec::new());
        for row in rows.iter().filter(|r| stamp(GUEST_TOLD, &r.id).is_none()) {
            let Some(at) = stamp(TURN, &row.id) else {
                if row.waits { due.push(row.id.clone()); }
                continue;
            };
            // Read, asking nothing, and the seat spoke there since: said is done, whether or not it named the row.
            if !row.waits && self.spoke_since(seat, row, at) {
                continue;
            }
            match stamp(GUEST_AGAIN, &row.id) {
                None => due.push(row.id.clone()),
                Some(at) if now - at >= TURN_SETTLE_S => lost.push(row),
                Some(_) => {}
            }
        }
        if !lost.is_empty() {
            let waits: Vec<String> = lost.iter().filter(|r| r.waits).map(|r| r.id.clone()).collect();
            if waits.is_empty() || self.tell_turn_lost(seat, &waits, "two turns were started for it and neither answered") {
                self.record_all(seat, lost.iter().map(|r| format!("{GUEST_TOLD}{}", r.id)));
            }
        }
        // What somebody outside asks opens a turn of its own, after the one of ours, and is marked before it starts.
        let own_turns = crate::delivery::outside_turn(&self.store, &self.settings, seat).is_some_and(|turn| {
            let theirs = |id: &String| crate::delivery::from_outside(&self.store, &self.settings, seat, id);
            if turn.direct && !due.iter().all(theirs) { due.retain(|id| !theirs(id)); }
            turn.direct
        });
        // One asker from outside in a turn; the next one's is the turn after it.
        if fleetd_infra::outside::reached(self.store.fleet_global(), &|key| self.settings.lookup(key)) {
            due = crate::delivery::first_asker(&self.settings, due, |id| crate::locate::row_by_id_for_seat(&self.store, id, seat).map(|(_, row)| row)).0;
        }
        // What one line can name; the rest starts the turn after it.
        due.truncate(TURN_ROWS_MAX);
        if due.is_empty() {
            return (Some(("already", "a turn was already started for every message that waits".to_owned())), false);
        }
        let start = || side.type_line(seat, &turn_line(&due));
        match if own_turns { crate::delivery::typing_rows(&self.store, seat, &due, start) } else { start() } {
            TypeAs::Sent(receipt) => {
                self.record_all(seat, due.iter().flat_map(|id| {
                    let lead = if stamp(TURN, id).is_some() { GUEST_AGAIN } else { TURN };
                    [id.clone(), format!("{lead}{id}")]
                }));
                let with = if due.len() == 1 { "its message".to_owned() } else { format!("the {} messages that wait", due.len()) };
                // Owed until its end is seen: a turn that was killed is started once more then, not at the next whole pass.
                (Some(("sent", format!("{receipt} on {with}"))), true)
            }
            TypeAs::Held(why) => (Some(("held-seat", why)), true),
            TypeAs::Refused(why) => {
                // As often as the boot pass starts an agent again: what fails twice fails for a cause somebody must cure.
                let tries = fleetd_seats::wake::boot::RESUME_TRIES_PER_BOOT as u64;
                let failed = |id: &str| (1..tries).take_while(|n| stamp(&format!("{TURN_FAILED}{n}/"), id).is_some()).count() as u64 + 1;
                let (over, again): (Vec<String>, Vec<String>) = due.into_iter().partition(|id| failed(id) >= tries);
                self.record_all(seat, again.iter().map(|id| format!("{TURN_FAILED}{}/{id}", failed(id))));
                if !over.is_empty() && self.tell_turn_lost(seat, &over, &format!("its next turn did not start in {tries} tries: {why}")) {
                    self.record_all(seat, over.iter().map(|id| format!("{GUEST_TOLD}{id}")));
                }
                (Some(("skipped", format!("its next turn did not start: {why}"))), !again.is_empty())
            }
            TypeAs::Usage => (Some(("skipped", "the line was empty".to_owned())), false),
        }
    }

    /// Whether `seat` wrote a row where `row` was asked, or to its writer, at `since` or later.
    fn spoke_since(&self, seat: &str, row: &crate::inbox::TurnRow, since: f64) -> bool {
        [row.room.clone(), crate::store::dm_room(&row.from)].iter().any(|room| {
            crate::rows::read_checked_path_render(&self.store, &self.store.room_key_path(room)).rows.iter().any(|m| {
                m.get("from").and_then(Value::as_str).is_some_and(|from| from.eq_ignore_ascii_case(seat))
                    && num(m.get("ts")).or_else(|| m.get("ts").and_then(Value::as_str).and_then(fleetd_seats::fold::parse_iso8601)).is_some_and(|at| at >= since.floor())
            })
        })
    }

    /// `rows` of a windowless seat that no turn will answer by itself: one row in the pass's room, addressed to its project
    /// lead. -> the row was delivered.
    fn tell_turn_lost(&self, seat: &str, rows: &[String], why: &str) -> bool {
        let mention = self.lead_for(seat).map(|lead| format!("@{lead} ")).unwrap_or_default();
        let text = format!(
            "{mention}beacons: A MESSAGE GOT NO ANSWER: seat {seat} has no window, and {why}. Fleet starts no further turn for it. The {}: `fleet chat read --id {}`. What its last turn printed: `fleet seat peek {seat}`. By hand: `fleet seat resume {seat}`.",
            if rows.len() == 1 { "message" } else { "messages" }, rows.join(","),
        );
        self.machine_post(&text, &format!("turn-lost:{seat}:{}", rows.join(","))).unwrap_or(false)
    }

    /// The read of row `id` of `room`, which waits for an answer of `seat`, typed into its pane: once in each run of its
    /// program, for what was typed before the program started anew was read by nobody, and once more at each of
    /// [`RING_AGAIN_S`] after `asked`, for an agent can end its turn and forget it. To be asked again and again while the answer
    /// is out. None for a seat that something else than its pane wakes.
    pub fn ring(&self, side: &dyn PaneSide, seat: &str, room: &str, id: &str, asked: f64) -> Status {
        let record = side.record(seat).filter(|record| self.seats.hookless(record) && !self.seats.guest(seat))?;
        if fleetd_seats::recipe::headless(&record) {
            return self.turn(side, seat, Some(id));
        }
        let mut ledger = self.ledger_of(seat);
        if let Some(typed) = ledger.rows.get(id).and_then(|at| num(Some(at))) {
            let forgotten = RING_AGAIN_S.iter().any(|s| typed < asked + s && asked + s <= now_epoch());
            if !forgotten && !self.seats.process_start(seat, &record).is_ok_and(|started| started > typed) {
                return Some(("already", format!("row {id} was already typed into its pane")));
            }
            ledger.rows.remove(id);
            self.keep_ledger(seat, &ledger);
        }
        self.wake(side, seat, &Offer { id: id.to_owned(), dm: false, meld: false, owner_line: None }, Some(room))
    }

    /// A person's line has stood in `seat`'s input box for `stood_s`, past [`BOX_STUCK_DEFAULT_S`] (600 s), and every line fleet owes
    /// the seat waits behind it: one row in the pass's room, addressed to its project lead, once a standing (the waker
    /// forgets it once a line goes in). Nothing is ever typed over the line. -> the row was delivered.
    fn tell_box_stuck(&self, seat: &str, stood_s: f64) -> bool {
        let mention = self.lead_for(seat).map(|lead| format!("@{lead} ")).unwrap_or_default();
        let text = format!(
            "{mention}beacons: A LINE STANDS IN THE BOX — seat {seat}: text, perhaps a person's line, has stood in its input box for {} (limit {} s). Fleet types nothing over it, so the lines it owes the seat wait until the box is empty or the line is sent. Look at the pane (`fleet seat where {seat}`).",
            age(stood_s),
            BOX_STUCK_DEFAULT_S as i64,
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
        let arm = own_arm(&self.settings, &record, seat).typed();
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

    fn held_rows(&self, seat: &str) -> BTreeSet<String> {
        self.pane.lock().unwrap_or_else(std::sync::PoisonError::into_inner).owed.get(seat).cloned().unwrap_or_default()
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
        let text = edge_body(fresh, rep, now_epoch(), &self.leads(fresh, rep), &arm_recipes(&self.settings), Some(self.seats.as_ref()), Some(&self.settings));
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
            // (asker) -> (how many open [ACT] rows it owes this seat, the one standing EARLIEST in its room)
            let mut owed: BTreeMap<String, (usize, Option<&crate::inbox::OpenAsk>)> = BTreeMap::new();
            for ask in &asks {
                if !ask.act {
                    continue;
                }
                let held = owed.entry(ask.from.clone()).or_insert((0, None));
                held.0 += 1;
                if held.1.is_none_or(|held| (held.room.as_str(), held.start) > (ask.room.as_str(), ask.start)) {
                    held.1 = Some(ask);
                }
            }
            for (asker, (count, ask)) in owed {
                let Some(ask) = ask else { continue };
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
                        ask_id: ask.id.as_str(),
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
        let mut held = self.pane.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let seen = held.seen.entry(seat.to_owned()).or_insert(newest);
        *seen = seen.max(newest);
    }

    fn guest_row(&self, seat: &str, row: &Map<String, Value>, room: Option<&str>, verifier: Option<&crate::render::Verifier<'_>>) -> bool {
        let text = |m: &Map<String, Value>, k: &str| m.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        let body = fleetd_infra::chat_lead::heard(row).unwrap_or_default();
        let ready = format!("@{seat} {READY_ON}");
        if text(row, "from").as_deref() == Some("bones") && body.contains(&ready) {
            return self.seats.guest_on_our_key(seat);
        }
        let guest = self.seats.record(seat);
        let (Some(own), Some(project), Some(from)) = (text(&guest, "room"), text(&guest, "project"), text(row, "from")) else { return false };
        if room != Some(own.as_str()) || from.eq_ignore_ascii_case(seat) || crate::address::declared_fyi(body) {
            return false;
        }
        if from == "auto-land" {
            if row.contains_key("dm") || row.contains_key("closes") || !self.seats.guest_on_our_key(seat)
                || !landing_read(body, seat, &project) {
                return false;
            }
            // The pass already holds a verifier. At post time load one only for this candidate.
            let (state, signer) = verifier.map_or_else(|| crate::render::Verifier::new(&self.store).verify(row), |v| v.verify(row));
            return state == crate::store::STATE_VERIFIED && signer.as_deref() == Some("machine:auto-land");
        }
        if crate::wait::is_service_sender(&self.settings, row) {
            return false;
        }
        if !crate::address::mentions(&body, seat) {
            return false;
        }
        text(&self.seats.record(&from), "project").as_deref() == Some(project.as_str())
            || self.seats.project_lead(&project).ok().flatten().is_some_and(|lead| lead.eq_ignore_ascii_case(&from))
    }

    /// Whether `seat` is a guest a post's row starts no session of ([`Self::guest_row`]).
    pub(crate) fn guest_keeps(&self, seat: &str, row: &Map<String, Value>, room: Option<&str>, verifier: Option<&crate::render::Verifier<'_>>) -> bool {
        self.seats.guest(seat) && (self.guest_reads_itself(seat) || !self.guest_row(seat, row, room, verifier))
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

    /// A seat only its pane wakes is offered the newest row its own inbox lists UNREAD (`Pending::unread_newest_first`,
    /// the `fleet chat read --dm` reader) and not offered yet. The backlog census's owed rows (`owed_offer`) need the
    /// seat's session bound, and a pane seat whose main files none (a Devin main) reads "session binding UNKNOWN" there
    /// once its one-shot wait has exited.
    fn inbox_offer(&self, seat: &str) -> Option<((Offer, Option<String>), f64)> {
        let may = |row: &Map<String, Value>, room: Option<&str>, verifier: &crate::render::Verifier| !self.guest_keeps(seat, row, room, Some(verifier));
        let rows = crate::pending::Pending { store: &self.store, settings: &self.settings }.unread_newest_first(seat, &self.held_rows(seat), &may);
        let id = |row: &Map<String, Value>| row.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
        if !rows.is_empty() {
            if let Some(owed) = self.pane.lock().unwrap_or_else(std::sync::PoisonError::into_inner).owed.get_mut(seat) { owed.retain(|held| rows.iter().any(|(row, ..)| id(row) == *held)); }
        }
        let seen = self.seen(seat).unwrap_or(0.0);
        let outside = |row: &Map<String, Value>| fleetd_infra::outside::marks(row).is_some();
        // No read shows a question that waited for another's ([`crate::delivery::AskedFirst`]), so a newer row does not stand for it:
        // each is typed, the oldest first, and after what is new of ours.
        let waited = (!rows.first().is_some_and(|(row, _, at)| *at > seen && !outside(row)) && rows.iter().any(|(row, ..)| outside(row))).then(|| {
            let (ledger, first) = (self.ledger_of(seat), crate::delivery::AskedFirst::of(&self.store, &self.settings, seat));
            rows.iter().rposition(|(row, ..)| outside(row) && !ledger.typed(&id(row)) && !first.as_ref().is_some_and(|first| first.before(&self.settings, row))
                && crate::delivery::from_outside(&self.store, &self.settings, seat, &id(row)))
        }).flatten();
        let (row, room, at) = rows.into_iter().nth(waited.unwrap_or(0))?;
        if waited.is_none() && at <= seen {
            return None;
        }
        let offer = Offer::from_row(&self.settings, seat, &row, room.as_deref())?;
        Some(((offer, room), at))
    }

    /// The newest unread row of a seat only its pane wakes, typed into it. -> it went in now.
    fn offer_unread(&self, side: &dyn PaneSide, seat: &str) -> bool {
        let Some(((offer, room), newest)) = self.inbox_offer(seat) else { return false };
        let status = self.wake(side, seat, &offer, room.as_deref()).map(|s| s.0);
        if matches!(status, Some("sent" | "already")) {
            self.mark_seen(seat, newest);
        }
        status == Some("sent")
    }

    /// Is a wake held, whose sender was told that it goes in by itself?
    pub fn wakes_held(&self) -> bool {
        let held = self.pane.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        !held.owed.is_empty() || !held.turns_owed.is_empty()
    }

    /// Every held wake of a seat only its pane wakes, offered again, whatever the census lists: an agent that has not used chat yet is on no roster, and a message from before its first turn was offered to it never again.
    pub fn offer_held(&self, side: &dyn PaneSide) -> Vec<String> {
        let (held, turns) = {
            let held = self.pane.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (held.owed.keys().cloned().collect::<Vec<_>>(), held.turns_owed.clone())
        };
        let typed = held.into_iter()
            .filter(|seat| side.record(seat).is_some_and(|record| self.seats.hookless(&record)) && self.offer_unread(side, seat));
        let started = turns.into_iter().filter(|seat| matches!(self.turn(side, seat, None), Some(("sent", _))));
        typed.chain(started).collect()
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
            _ => crate::rows::read_checked_path_render(&self.store, &path)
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
            if pane && fleetd_seats::recipe::headless(&self.seats.record(seat)) && !self.seats.guest(seat) {
                if matches!(self.turn(side, seat, None), Some(("sent", _))) {
                    typed.push(seat.to_owned());
                }
                continue;
            }
            if pane {
                if self.offer_unread(side, seat) {
                    typed.push(seat.to_owned());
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
            if verdict == "BUSY" {
                continue;
            }
            let line = if registered {
                format!("[fleet] {}", reconcile_line(seat, &judged_waits(row), &arm.typed()))
            } else {
                nag_line(seat, false, false, &arm.typed())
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
        let (counts, what) = self.rearm_asked(seat, side);
        let text = if arm.by_hook { "fleet chat read".to_owned() } else { format!("arm your inbox beacon now: {}", arm.call) };
        (counts, format!("{what}; by hand: fleet seat type {seat} --text '{text}'"))
    }

    fn rearm_asked(&self, seat: &str, side: &dyn PaneSide) -> (bool, String) {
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
            None if verdict == "BUSY" => (typed, "the beacon keeper does not re-arm a one-shot beacon while the seat is BUSY".into()),
            None if typed => {
                (true, "the beacon keeper had typed its re-arm already, and types it again after beacons.rearm_verify_s, at most beacons.rearm_typed_bound times".into())
            }
            None => (true, format!("the beacon keeper typed nothing: its census reads it {verdict}")),
        }
    }

    pub fn post(&self, selected: Option<&[String]>, side: Option<&dyn PaneSide>) -> Posted {
        let (mut sent, mut parts) = (Map::new(), Parts::default());
        let now = now_epoch();
        let pruned = parts.time("prune", || registry::prune(&registry::registry_dir(&self.store.global_dir), now, &self.proc_root, &self.settings, true));
        if let Err(e) = pruned {
            sent.insert("prune_error".into(), json!(format!("cannot read the beacon registry: {e}")));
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
            render_with(&posted.rep, &arm_recipes(&self.settings), Some(self.seats.as_ref()), Some(&self.settings))
        };
        let mut answer = CliAnswer::out(0, lines);
        if let Some(e) = posted.sent.get("prune_error").and_then(Value::as_str) {
            answer.notes.push(format!("fleet beacons: {e}"));
        }
        if let Some(e) = &posted.attended.error {
            answer.rc = 2;
            answer.notes.push(format!("fleet beacons: register write failed ({e}) — attendance not recorded"));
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
        if posted.failure().is_some() {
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
