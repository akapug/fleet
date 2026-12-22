//!   tick `auto-queue`   every `land.autoqueue_look_s` (default 120 s): for each seat listed in `land.autoqueue_seats`
//!   (default [] = off), each of its pushed lane tips (`Binds.surfaces`), the pure
//!   `lane_passes::autoqueue_decide`; at most one tip per seat per pass is queued through
//!   `Binds.queue` (the door scripts/land --queue uses), and the ticket id is posted in the
//!   seat's standing room (one keyed row per tip; a tip the queue refuses is retried next look).
//!
//! The pass runs on its own worker thread, never on duty 5's one clock (a `--queue` caller waits minutes for its ticket):
//! a look books the last worker's answer and starts the next only when none runs.
//!
//! OFF by default: `land.autoqueue_seats` names the seats, and nothing else turns the queueing on. The same worker also
//! runs the agreed-but-not-landed leg ([`super::agreedowed`], `land.agreed_owed.*`, on by default), which only asks.

use super::agreedowed::{Agreed, Knobs as OwedKnobs, Leg};
use super::{secs, Tell};
use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_bones::lane_passes::{autoqueue_decide, AutoQueueCommit, AutoQueueDecision};
use fleetd_bones::threads::Queued;
use fleetd_bones::Bones;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const TICK: &str = "timer:kernel:tick:auto-queue";

/// One pushed lane tip of a seat: its lane (`lane/<name>`), its sha and its commits over base (newest first).
#[derive(Clone, Debug, Default)]
pub struct Surface {
    pub lane: String,
    pub tip: String,
    pub commits: Vec<AutoQueueCommit>,
}

/// The listed seats' pushed lane surfaces: seat -> its surfaces, newest tip first.
pub type Surfaces = Arc<dyn Fn(&[String]) -> Result<Vec<(String, Surface)>, String> + Send + Sync>;

/// What the decision reads besides the surfaces: fab's job rows, the open tickets, and `land_runs.jsonl`'s rows.
pub struct Snapshot {
    pub jobs: Vec<Value>,
    pub queued: Queued,
    pub land_runs: Vec<Value>,
}
pub type Read = Arc<dyn Fn() -> Result<Snapshot, String> + Send + Sync>;

/// What the land door answered for one queued tip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueOutcome {
    /// Admitted (`QUEUED <sha> <ticket>`), already answered (`RESULT already|pushed`), or waiter still writing (`""`).
    Queued(String),
    /// Held at the door by admission backpressure (`land: queue full:` / `land.admit.backlog_minutes` or
    /// `land.admit_p0_only_until`, exit 2): the door is doing its job, so the pass succeeds cleanly without
    /// recording the tip in the ledger or posting a queued row, and retries on the next look once the queue drains.
    Deferred(String),
}

/// The queue door: (seat, lane, tip) -> [`QueueOutcome::Queued`] with the ticket id (or `""` when already answered or
/// the waiter is still running), [`QueueOutcome::Deferred`] on admission backpressure, else why it failed.
pub type QueueDoor = Arc<dyn Fn(&str, &str, &str) -> Result<QueueOutcome, String> + Send + Sync>;

/// Live fab settings lookup (`land.autoqueue_seats`, `land.autoqueue_look_s`): None when unset/default.
pub type Setting = Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>;

pub fn lane_surfaces(
    seats: &[String],
    jobs: &[Value],
    lanes_of_tip: &BTreeMap<String, Vec<String>>,
    git: &dyn Fn(&[&str]) -> Result<String, String>,
) -> Result<Vec<(String, Surface)>, String> {
    let mut wanted: Vec<(String, String, String)> = Vec::new();
    for job in jobs {
        if job.get("kind").and_then(Value::as_str) != Some("TEST")
            || job.get("state").and_then(Value::as_str) != Some("SUCCEEDED")
            || job.get("exit_code").and_then(Value::as_i64) != Some(0)
        {
            continue;
        }
        let Some(tip) = job.get("tip").and_then(Value::as_str) else { continue };
        let Some(lanes) = lanes_of_tip.get(tip) else { continue };
        let Some(serves) = job.get("serves").and_then(Value::as_object) else { continue };
        let Some(seat) = serves.get("seat").and_then(Value::as_str) else { continue };
        if !seats.iter().any(|s| s == seat) {
            continue;
        }
        let lane = match serves.get("lane").and_then(Value::as_str).filter(|l| !l.is_empty()) {
            Some(named) => {
                let Some(matched) = lanes.iter().find(|l| named == l.as_str() || named == format!("lane/{l}").as_str()) else {
                    continue;
                };
                matched.clone()
            }
            // No lane named: only a tip ONE lane ref points at is the seat's; several refs at one tip leave which lane it
            // means unknown, so none is taken (never the alphabetically first).
            None => {
                let [only] = lanes.as_slice() else { continue };
                only.clone()
            }
        };
        // A lane another seat's own job names (serves.lane) is that seat's: a listed seat that tested someone else's
        // lane tip (a review) never queues it as its own.
        if lane_named_by_another_seat(jobs, seat, &lane) {
            continue;
        }
        let key = (seat.to_owned(), lane, (*tip).to_owned());
        if !wanted.contains(&key) {
            wanted.push(key);
        }
    }
    let mut out = Vec::new();
    for (seat, lane, tip) in wanted {
        let spec = format!("origin/main..{tip}");
        let log = git(&["log", "--no-merges", "--name-only", "--format=%x1e%H%x1f%s", "-n", "20", spec.as_str()])?;
        let mut commits = Vec::new();
        for rec in log.split('\u{1e}') {
            let rec = rec.trim_matches(|c| c == '\n' || c == ' ');
            if rec.is_empty() { continue; }
            let mut lines = rec.lines();
            let Some(head) = lines.next() else { continue };
            let mut hp = head.splitn(2, '\u{1f}');
            let (Some(sha), Some(subject)) = (hp.next(), hp.next()) else { continue };
            let paths: Vec<String> = lines.map(|l| l.trim().to_owned()).filter(|l| !l.is_empty()).collect();
            commits.push(AutoQueueCommit { sha: sha.to_owned(), subject: subject.to_owned(), paths });
        }
        out.push((seat, Surface { lane, tip, commits }));
    }
    Ok(out)
}

/// Whether a job of a seat other than `seat` names `lane` (bare, or `lane/<lane>`) in its `serves.lane`.
fn lane_named_by_another_seat(jobs: &[Value], seat: &str, lane: &str) -> bool {
    jobs.iter().any(|j| {
        let Some(serves) = j.get("serves").and_then(Value::as_object) else { return false };
        let other = serves.get("seat").and_then(Value::as_str).is_some_and(|s| s != seat);
        let named = serves.get("lane").and_then(Value::as_str).is_some_and(|l| l == lane || l.strip_prefix("lane/") == Some(lane));
        other && named
    })
}

/// The lane refs of the measured checkout's `origin/lane/*` as `tip -> lane names` (the `lane/` prefix stripped), one
/// `git for-each-ref` over every lane ref. Keeping every lane ref at a tip ensures a job naming a second ref at that
/// commit is never masked by an earlier ref alphabetically.
pub fn lane_refs_by_tip(git: &dyn Fn(&[&str]) -> Result<String, String>) -> Result<BTreeMap<String, Vec<String>>, String> {
    let prefixes = vec!["refs/remotes/origin/lane/".to_owned()];
    let refs = git(&["for-each-ref", "--format=%(refname) %(objectname)", "refs/remotes/origin/lane/"])?;
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in refs.lines() {
        let mut parts = line.split_whitespace();
        let (Some(refname), Some(tip)) = (parts.next(), parts.next()) else { continue };
        if let Some(lane) = fleetd_bones::threads::lane_of_source(refname, &prefixes) {
            let entry = out.entry(tip.to_owned()).or_default();
            if !entry.contains(&lane) {
                entry.push(lane);
            }
        }
    }
    Ok(out)
}

/// Whether the door's LAST line (its exit-2 refusal: `admit_refuse` and `admit_window` print it and return 2, with no
/// EXIT trap after) is admission backpressure. Only that line counts: an earlier admitting line (`land: queue full: ...,
/// but this tip replaces ticket T: admitted`, `land: warning: ... so land.admit.backlog_minutes admits`) before an
/// unrelated exit 2 is a real failure that must still fail the pass, never a silent deferral.
fn is_admission_backpressure(why: &str) -> bool {
    let lower = why.trim().to_ascii_lowercase();
    (lower.starts_with("land: queue full:") && !lower.contains(", but ")) || lower.starts_with("land: land.admit_p0_only_until=")
}

/// What the land door's answer to `scripts/land --queue <tip>` means: `Ok(QueueOutcome::Queued(ticket))` when the door
/// queued the tip, from its `QUEUED <queued> <ticket>` line where `<queued>` is the tip itself or a stacked commit
/// carrying it (`scripts/land` prints the queued tip, which `STACKED` may have replaced with a merge carrying both or
/// an existing waiting ticket whose tip already holds it); `Ok(QueueOutcome::Queued(""))` when the tip was already
/// answered (`RESULT already|pushed`) or the waiter is still running (exit 5, its ticket being written);
/// `Ok(QueueOutcome::Deferred(why))` when the door held the tip on admission backpressure (`queue full` / satiety or
/// `land.admit_p0_only_until`, exit 2); and `Err(why)` on any other exit or a `QUEUED` line naming a sha that is
/// neither the tip, a valid hex prefix of it, nor a stacked commit holding it (a mismatched answer is never booked as
/// this tip's ticket).
pub fn queue_answer(code: Option<i32>, out: &str, tip: Option<&str>) -> Result<QueueOutcome, String> {
    if let Some(line) = out.lines().find_map(|l| l.trim().strip_prefix("QUEUED ")) {
        let mut words = line.split_whitespace();
        let queued = words.next().unwrap_or("");
        let ticket = words.next().unwrap_or("");
        if !ticket.is_empty() {
            if let Some(tip) = tip.map(str::trim).filter(|t| !t.is_empty()) {
                let same = sha_matches(tip, queued);
                if !same && !queued_holds_tip(queued, ticket, tip, out) {
                    return Err(format!("the land door answered QUEUED {queued} {ticket}, which is neither tip {tip} nor a merge holding it"));
                }
            }
            return Ok(QueueOutcome::Queued(ticket.to_owned()));
        }
    }
    if out.lines().any(|l| l.trim().starts_with("RESULT already") || l.trim().starts_with("RESULT pushed")) {
        return Ok(QueueOutcome::Queued(String::new()));
    }
    if code == Some(5) {
        return Ok(QueueOutcome::Queued(String::new()));
    }
    let why = out.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("no output").trim().to_owned();
    if code == Some(2) && is_admission_backpressure(&why) {
        return Ok(QueueOutcome::Deferred(why));
    }
    Err(format!("land door exit {:?}: {why}", code))
}

fn sha_matches(a: &str, b: &str) -> bool {
    !a.is_empty()
        && !b.is_empty()
        && (a == b
            || (a.len() >= 7
                && b.len() >= 7
                && a.bytes().all(|c| c.is_ascii_hexdigit())
                && b.bytes().all(|c| c.is_ascii_hexdigit())
                && (a.starts_with(b) || b.starts_with(a))))
}

/// Whether `queued` is a stacked commit `scripts/land --queue` printed for this tip: either a merge commit
/// (`STACKED <orig> onto ticket <id> (...): <merge> carries both ...`, scripts/land:3256) or an existing queued
/// ticket whose tip already holds `<orig>` (`STACKED <orig> onto ticket <ticket> (... at <queued>), whose tip
/// already holds it: ...`, scripts/land:3236-3237).
fn queued_holds_tip(queued: &str, ticket: &str, tip: &str, out: &str) -> bool {
    out.lines().any(|l| {
        let Some(rest) = l.trim().strip_prefix("STACKED ") else { return false };
        let orig = rest.split_whitespace().next().unwrap_or("");
        if !sha_matches(orig, tip) {
            return false;
        }
        rest.contains(&format!(": {queued} carries both"))
            || (rest.contains(&format!(" onto ticket {ticket} ("))
                && rest.contains(&format!(" at {queued}), whose tip already holds it:")))
    })
}

struct Knobs {
    seats: Vec<String>,
    look_s: f64,
}

impl Knobs {
    fn from_lookup(get: &dyn Fn(&str) -> Option<Value>) -> Result<Knobs, String> {
        let mut seats: Vec<String> = match get("land.autoqueue_seats") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(|w| w.trim().to_owned()).filter(|w| !w.is_empty()).collect(),
            Some(Value::String(s)) => s.split([',', ' ']).map(|w| w.trim().to_owned()).filter(|w| !w.is_empty()).collect(),
            Some(x) => return Err(format!("land.autoqueue_seats: {x} is not a words list")),
        };
        // Each seat gets one turn, in the order first listed, for both forms of the setting.
        let mut seen = std::collections::BTreeSet::new();
        seats.retain(|seat| seen.insert(seat.clone()));
        let look_s = match get("land.autoqueue_look_s") {
            None | Some(Value::Null) => 120.0,
            Some(x) => x.as_f64().filter(|n| (30.0..=3600.0).contains(n)).ok_or_else(|| format!("land.autoqueue_look_s: {x} is not a number in 30..=3600"))?,
        };
        Ok(Knobs { seats, look_s })
    }

    #[cfg(test)]
    fn of(v: &Map<String, Value>) -> Result<Knobs, String> {
        Self::from_lookup(&|k| v.get(k).cloned())
    }
}

/// The row the seat reads when its tip was queued: the ticket and its lane, for the seat's own log.
pub fn queued_line(seat: &str, lane: &str, tip: &str, ticket: &str) -> String {
    let short: String = tip.chars().take(12).collect();
    if ticket.is_empty() {
        format!("[fleet] auto-queue: your green lane {lane} tip {short} was handed to the land queue for {seat} by land.autoqueue_seats; the ticket is being written (fleet land trains).")
    } else {
        format!("[fleet] auto-queue: your green lane {lane} tip {short} is queued for {seat} as ticket {ticket}; no action needed (fleet land trains).")
    }
}

struct Tick {
    surfaces: Surfaces,
    read: Read,
    queue: QueueDoor,
    tell: Tell,
    ledger: Ledger,
}

/// `<global>/.state/autoqueue/queued.json`: the tips already queued, so a tip queued once is never posted twice.
struct Ledger(PathBuf);

impl Ledger {
    fn under(global: &Path) -> Ledger {
        Ledger(global.join(".state").join("autoqueue"))
    }

    fn doc(&self) -> Map<String, Value> {
        fleetd_infra::fs::read_regular(&self.0.join("queued.json")).ok().and_then(|b| fleetd_infra::json::decode(&b).ok()).unwrap_or_default()
    }

    fn write(&self, doc: &Map<String, Value>) {
        let _ = std::fs::create_dir_all(&self.0);
        let bytes = Value::Object(doc.clone()).to_string();
        let _ = fleetd_infra::fs::replace_atomic(&self.0.join("queued.json"), bytes.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
    }
}

impl Tick {
    fn pass(&self, k: &Knobs, now: f64, emit: &mut dyn FnMut(&str, &str, Value)) -> Result<bool, String> {
        let snap = (self.read)()?;
        let surfaces = (self.surfaces)(&k.seats)?;
        let mut ledger = self.ledger.doc();
        let mut failed = Vec::new();
        let mut queued_any = false;
        for seat in &k.seats {
            let mut mine: Vec<&Surface> = surfaces.iter().filter(|(s, _)| s == seat).map(|(_, surf)| surf).collect();
            // Oldest-pushed first is not recorded; newest-first by tip order as the reader lists it keeps order stable.
            let mut done_this_pass = false;
            for surf in mine.drain(..) {
                if done_this_pass {
                    break;
                }
                let AutoQueueDecision::Queue { seat, lane, tip } =
                    autoqueue_decide(seat, &surf.lane, &surf.tip, &surf.commits, &snap.jobs, &snap.queued, &snap.land_runs, &k.seats)
                else {
                    continue;
                };
                let key = format!("autoqueue:{seat}:{tip}");
                if ledger.get(seat.as_str()).and_then(Value::as_object).is_some_and(|m| m.contains_key(&tip)) {
                    continue;
                }
                match (self.queue)(&seat, &lane, &tip) {
                    Ok(QueueOutcome::Queued(ticket)) => {
                        done_this_pass = true;
                        queued_any = true;
                        let text = queued_line(&seat, &lane, &tip, &ticket);
                        let mut m = ledger.get(seat.as_str()).and_then(Value::as_object).cloned().unwrap_or_default();
                        m.insert(tip.clone(), json!({"lane": lane, "ticket": ticket, "at": now}));
                        ledger.insert(seat.clone(), Value::Object(m));
                        self.ledger.write(&ledger);
                        // The ticket stands whatever the row's fate; a reused key is already on disk, any other error is retried nowhere.
                        let _ = (self.tell)(&seat, &super::page(&seat, &format!("autoqueue:{seat}"), &text, &key), &key);
                        emit("seat.autoqueue", &format!("{seat}@{tip}"), json!({"seat": seat, "lane": lane, "tip": tip, "ticket": ticket}));
                    }
                    Ok(QueueOutcome::Deferred(_)) => {
                        // Admission backpressure (queue full / p0-only window): the door is doing its job, so keep the
                        // pass clean and leave the tip unrecorded to retry once the queue drains.
                        done_this_pass = true;
                    }
                    Err(e) => {
                        // One door call per seat per look, refused or not: a full queue or a door that cannot run refuses
                        // every tip alike, so trying the seat's next tip only starts another --queue for nothing.
                        done_this_pass = true;
                        failed.push(format!("{seat} ({lane} {tip}: {e})"));
                    }
                }
            }
        }
        if failed.is_empty() { Ok(queued_any) } else { Err(format!("auto-queue: {}", failed.join("; "))) }
    }
}

/// A worker's answer: the events its pass emitted (booked on the clock at the next look), or why it failed.
type Said = Result<Vec<(String, String, Value)>, String>;

/// The tick on duty 5's one clock (bones.job_budget_s, 30 s, is what a job may hold it). A pass runs `fab job list`, git
/// and `scripts/land --queue`, whose caller waits up to LAND_QUEUE_WAIT_S for the ticket (the ticket is written after the
/// preflight, minutes), so the pass runs on its own worker, never on the clock (the idle-assigned tick's shape,
/// idleassigned.rs `run_worker`): a look books the last worker's answer and starts the next only when none runs.
struct Part {
    tick: Arc<Tick>,
    setting: Setting,
    busy: Arc<std::sync::atomic::AtomicBool>,
    last: Arc<std::sync::Mutex<Option<Said>>>,
    owed: Option<Arc<Leg>>,
}

impl Part {
    fn new(tick: Arc<Tick>, setting: Setting) -> Part {
        Part { tick, setting, busy: Arc::default(), last: Arc::default(), owed: None }
    }

    /// The last finished worker's answer, taken once.
    fn take_said(&self) -> Option<Said> {
        match self.last.lock() {
            Ok(mut g) => g.take(),
            Err(p) => p.into_inner().take(),
        }
    }

    /// Start one pass on a worker thread and return at once: Ok(true) started, Ok(false) one still runs (never two).
    fn start(&self, k: Knobs, owed: Option<(Arc<Leg>, OwedKnobs)>, now: f64) -> Result<bool, String> {
        use std::sync::atomic::Ordering;
        if self.busy.swap(true, Ordering::SeqCst) {
            return Ok(false);
        }
        let (tick, busy, last) = (Arc::clone(&self.tick), Arc::clone(&self.busy), Arc::clone(&self.last));
        let spawned = std::thread::Builder::new().name("auto-queue".into()).spawn(move || {
            let said = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut events = Vec::new();
                let queued = if k.seats.is_empty() { Ok(false) } else {
                    tick.pass(&k, now, &mut |what, key, doc| events.push((what.to_owned(), key.to_owned(), doc)))
                };
                let asked = owed.map_or(Ok(0), |(leg, knobs)| leg.look(&knobs, now));
                match (queued, asked) {
                    (Ok(_), Ok(_)) => Ok(events),
                    (Err(a), Err(b)) => Err(format!("{a}; {b}")),
                    (Err(e), _) | (_, Err(e)) => Err(e),
                }
            })) {
                Ok(said) => said,
                Err(_) => Err("the auto-queue worker panicked".to_owned()),
            };
            match last.lock() {
                Ok(mut g) => *g = Some(said),
                Err(p) => *p.into_inner() = Some(said),
            }
            busy.store(false, Ordering::SeqCst);
        });
        match spawned {
            Ok(_) => Ok(true),
            Err(e) => {
                self.busy.store(false, Ordering::SeqCst);
                Err(format!("the auto-queue worker did not start: {e}"))
            }
        }
    }
    /// Dispatch a pass on the worker thread if idle; never consumes `owed.due()` while another worker still runs.
    fn dispatch(&self, k: Knobs, now: f64) -> Result<bool, String> {
        if self.busy.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(false);
        }
        let owed_knobs = OwedKnobs::from_lookup(&*self.setting);
        let owed = self.owed.as_ref().filter(|leg| leg.due(&owed_knobs, now)).map(|leg| (Arc::clone(leg), owed_knobs));
        if k.seats.is_empty() && owed.is_none() {
            return Ok(false);
        }
        self.start(k, owed, now)
    }
}

impl Body for Part {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let k = match Knobs::from_lookup(&*self.setting) {
            Ok(k) => k,
            Err(e) => return Outcome::Failed(e),
        };
        ctx.wake_in(super::safe_duration(k.look_s));
        let outcome = match self.take_said() {
            Some(Ok(events)) => {
                let changed = !events.is_empty();
                for (what, key, doc) in events {
                    ctx.emit(&what, &key, doc);
                }
                if changed { Outcome::Changed } else { Outcome::Unchanged }
            }
            Some(Err(e)) => Outcome::Failed(e),
            None => Outcome::Unchanged,
        };
        match self.dispatch(k, secs(ctx.now)) {
            Ok(_) => outcome,
            Err(e) => Outcome::Failed(e),
        }
    }
}

/// What the composition binds.
pub struct Binds {
    pub surfaces: Surfaces,
    pub read: Read,
    pub queue: QueueDoor,
    pub tell: Tell,
    pub setting: Setting,
    /// The agreed tips with no ticket; None mounts the tick without that leg.
    pub agreed: Option<Agreed>,
}

/// Mount the auto-queue tick: `timer:kernel:tick:auto-queue` every `land.autoqueue_look_s`.
pub fn mount(bones: &Bones, global: &Path, b: Binds) -> Result<(), String> {
    let owed = b.agreed.map(|agreed| Arc::new(Leg::new(global, agreed, Arc::clone(&b.tell))));
    let tick = Arc::new(Tick { surfaces: b.surfaces, read: b.read, queue: b.queue, tell: b.tell, ledger: Ledger::under(global) });
    let mut part = Part::new(tick, b.setting);
    part.owed = owed;
    let mount = Mount { inputs: Vec::new(), due_in: None, at_start: true, doc: "listed seats' green pushed lane tips queued for land with no model step; agreed tips with no ticket asked of their author, then the lead".into(), body: Box::new(part) };
    bones.mount(TICK, mount)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn tick_for(dir: &Path, calls: Arc<Mutex<Vec<String>>>, posted: Arc<Mutex<Vec<String>>>, tip: &'static str) -> Tick {
        let lane = "lane/q-cure";
        Tick {
            surfaces: Arc::new(move |seats: &[String]| {
                Ok(if seats.iter().any(|s| s == "seat-q") {
                    vec![(
                        "seat-q".to_owned(),
                        Surface {
                            lane: lane.into(),
                            tip: tip.into(),
                            commits: vec![
                                AutoQueueCommit { sha: tip.into(), subject: "fix(bones): the clock reads rchar".into(), paths: vec!["rust/crates/fleetd-bones/src/clock.rs".into()] },
                                AutoQueueCommit { sha: "2".repeat(40), subject: "test(bones): red teeth".into(), paths: vec!["rust/crates/fleetd-bones/tests/clock.rs".into()] },
                            ],
                        },
                    )]
                } else {
                    Vec::new()
                })
            }),
            read: Arc::new(move || {
                Ok(Snapshot {
                    jobs: vec![json!({"job_id": "job_1", "kind": "TEST", "state": "SUCCEEDED", "exit_code": 0, "tip": tip})],
                    queued: Queued::default(),
                    land_runs: Vec::new(),
                })
            }),
            queue: Arc::new(move |seat, lane, tip| {
                calls.lock().unwrap().push(format!("{seat}|{lane}|{tip}"));
                Ok(QueueOutcome::Queued("1797839999999999999-1-2".into()))
            }),
            tell: Arc::new(move |who, text, key| {
                posted.lock().unwrap().push(format!("{who}|{key}|{text}"));
                Ok(())
            }),
            ledger: Ledger::under(dir),
        }
    }

    #[test]
    fn a_fake_queue_door_queues_one_listed_tip_posts_the_ticket_and_a_second_pass_never_calls_it_again() {
        let dir = std::env::temp_dir().join(format!("g5-autoqueue-pass-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        std::fs::create_dir_all(&global).unwrap();
        let tip = "3d6cd864dd603d6cd864dd603d6cd864dd603d6c";
        let calls = Arc::new(Mutex::new(Vec::new()));
        let posted = Arc::new(Mutex::new(Vec::new()));
        let tick = tick_for(&dir, Arc::clone(&calls), Arc::clone(&posted), tip);
        let k = Knobs::of(json!({"land.autoqueue_seats": ["seat-q"], "land.autoqueue_look_s": 30}).as_object().unwrap()).unwrap();
        let mut emitted = Vec::new();
        let r1 = tick.pass(&k, 100.0, &mut |what, key, _| emitted.push(format!("{what}:{key}")));
        let r2 = tick.pass(&k, 130.0, &mut |what, key, _| emitted.push(format!("{what}:{key}")));
        let calls = calls.lock().unwrap().clone();
        let posted = posted.lock().unwrap().clone();
        let ledger = tick.ledger.doc();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(r1.is_ok() && r2.is_ok(), "passes: {r1:?} {r2:?}");
        assert_eq!(calls, vec![format!("seat-q|lane/q-cure|{tip}")], "one queue call for the green unqueued tip across two passes");
        assert_eq!(posted.len(), 1, "one keyed chat row posted: {posted:?}");
        assert!(posted[0].starts_with("seat-q|autoqueue:seat-q:") && posted[0].contains("1797839999999999999-1-2"), "{posted:?}");
        assert_eq!(emitted, vec![format!("seat.autoqueue:seat-q@{tip}")], "one event emitted, once");
        assert!(ledger.get("seat-q").and_then(Value::as_object).is_some_and(|m| m.contains_key(tip)), "the ledger holds the queued tip: {ledger:?}");
    }

    #[test]
    fn a_refusing_door_is_not_recorded_and_is_tried_again_next_pass() {
        let dir = std::env::temp_dir().join(format!("g5-autoqueue-refuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tip = "3d6cd864dd603d6cd864dd603d6cd864dd603d6c";
        let calls = Arc::new(Mutex::new(Vec::new()));
        let posted = Arc::new(Mutex::new(Vec::new()));
        let ok = tick_for(&dir, Arc::clone(&calls), Arc::clone(&posted), tip);
        let refusing = Tick {
            surfaces: Arc::clone(&ok.surfaces),
            read: Arc::clone(&ok.read),
            queue: Arc::new(|_, _, _| Err("refused: not green".into())),
            tell: Arc::clone(&ok.tell),
            ledger: Ledger::under(&dir),
        };
        let k = Knobs::of(json!({"land.autoqueue_seats": ["seat-q"], "land.autoqueue_look_s": 30}).as_object().unwrap()).unwrap();
        let r = refusing.pass(&k, 100.0, &mut |_, _, _| {});
        assert!(r.is_err(), "a refused queue fails the pass: {r:?}");
        assert!(refusing.ledger.doc().is_empty(), "nothing recorded for a refused tip");
        let r2 = ok.pass(&k, 130.0, &mut |_, _, _| {});
        assert!(r2.is_ok(), "the next pass retries and queues: {r2:?}");
        let calls = calls.lock().unwrap().clone();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(calls, vec![format!("seat-q|lane/q-cure|{tip}")]);
    }

    #[test]
    fn lane_surfaces_uses_two_spawns_for_fifty_refs_one_owned_and_origin_main_range() {
        let seats: Vec<String> = vec!["seat-q".into()];
        let tip = "3d6cd864dd603d6cd864dd603d6cd864dd603d6c";
        let mut by_tip: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for i in 0..49u64 {
            by_tip.insert(format!("{:040x}", i + 1), vec![format!("other-{i}")]);
        }
        by_tip.insert(tip.to_owned(), vec!["q-cure".to_owned()]);
        let jobs = vec![json!({"job_id": "job_1", "kind": "TEST", "state": "SUCCEEDED", "exit_code": 0, "tip": tip,
            "serves": {"seat": "seat-q", "lane": "lane/q-cure"}})];
        let calls = std::sync::Mutex::new(Vec::<Vec<String>>::new());
        let git = |args: &[&str]| -> Result<String, String> {
            calls.lock().unwrap().push(args.iter().map(|s| s.to_string()).collect());
            Ok("\u{1e}3d6cd864dd603d6cd864dd603d6cd864dd603d6c\u{1f}fix(bones): the clock reads rchar\n\nrust/crates/fleetd-bones/src/clock.rs\n\u{1e}2222222222222222222222222222222222222222\u{1f}test(bones): red teeth\n\nrust/crates/fleetd-bones/tests/clock.rs\n".into())
        };
        let got = lane_surfaces(&seats, &jobs, &by_tip, &git).unwrap();
        let calls = calls.lock().unwrap().clone();
        assert_eq!(got.len(), 1, "only the one listed-seat green tip: {got:?}");
        assert!(calls.len() <= 2, "at most one for-each-ref + one log for 50 refs and 1 owned: {calls:?}");
        assert!(calls[0].iter().any(|a| a.contains("origin/main..3d6cd864dd")), "log range excludes main: {calls:?}");
        assert_eq!(got[0].0, "seat-q");
        assert_eq!(got[0].1.lane, "q-cure");
        assert_eq!(got[0].1.commits.len(), 2);
        assert_eq!(got[0].1.commits[0].paths, vec!["rust/crates/fleetd-bones/src/clock.rs"]);
    }

    #[test]
    fn a_job_whose_serves_names_another_seat_or_lane_owns_nothing_and_refs_are_read_in_one_call() {
        let seats: Vec<String> = vec!["seat-q".into()];
        let tip = "3d6cd864dd603d6cd864dd603d6cd864dd603d6c";
        let by_tip = BTreeMap::from([(tip.to_owned(), vec!["q-cure".to_owned()])]);
        let jobs = vec![
            json!({"kind": "TEST", "state": "SUCCEEDED", "exit_code": 0, "tip": tip, "serves": {"seat": "someone-else"}}),
            json!({"kind": "TEST", "state": "SUCCEEDED", "exit_code": 0, "tip": tip, "serves": {"seat": "seat-q", "lane": "lane/other"}}),
        ];
        let git = |_: &[&str]| -> Result<String, String> { Err("must not be called".into()) };
        assert!(lane_surfaces(&seats, &jobs, &by_tip, &git).unwrap().is_empty());
        let calls = std::sync::Mutex::new(0usize);
        let refs = lane_refs_by_tip(&|_: &[&str]| { *calls.lock().unwrap() += 1; Ok("refs/remotes/origin/lane/q-cure 3d6cd864dd603d6cd864dd603d6cd864dd603d6c\n".into()) }).unwrap();
        assert_eq!(*calls.lock().unwrap(), 1);
        assert_eq!(refs.get(tip), Some(&vec!["q-cure".to_owned()]));
    }

    #[test]
    fn queue_answer_reconciles_queued_already_running_and_refusals() {
        let tip = "3d6cd864dd1111111111111111111111111111111111";
        assert_eq!(
            queue_answer(Some(0), "QUEUED 3d6cd864dd1111111111111111111111111111111111 1797843261790842972-1087170-7793\n", Some(tip)).unwrap(),
            QueueOutcome::Queued("1797843261790842972-1087170-7793".into())
        );
        // A prefix of the tip (or the full tip) answers for it; a mismatched queued sha is refused, never booked.
        assert_eq!(
            queue_answer(Some(0), "QUEUED 3d6cd864dd 1797843261790842972-1087170-7793\n", Some(tip)).unwrap(),
            QueueOutcome::Queued("1797843261790842972-1087170-7793".into())
        );
        assert!(queue_answer(Some(0), "QUEUED 9999999999999999999999999999999999999999 1797843261790842972-1087170-7793\n", Some(tip)).unwrap_err().contains("neither tip"));
        // A stacked queue prints a merge commit on QUEUED and names it on STACKED with the orig tip's prefix.
        let merge = "aaaa111111111111111111111111111111111111";
        let stacked = format!("STACKED 3d6cd864dd onto ticket 1797843261790842972-1087170-7793 (lane/x at 1111111111): {merge} carries both and queues in the place of that ticket\nQUEUED {merge} 2222-1-2\n");
        assert_eq!(queue_answer(Some(0), &stacked, Some(tip)).unwrap(), QueueOutcome::Queued("2222-1-2".into()));
        // Without a tip to reconcile against, any QUEUED ticket is taken as before.
        assert_eq!(
            queue_answer(Some(0), "QUEUED 3d6cd864dd 1797843261790842972-1087170-7793\n", None).unwrap(),
            QueueOutcome::Queued("1797843261790842972-1087170-7793".into())
        );
        assert_eq!(queue_answer(Some(0), "RESULT already 3d6cd864dd\n", Some(tip)).unwrap(), QueueOutcome::Queued(String::new()));
        assert_eq!(queue_answer(Some(0), "RESULT pushed 3d6cd864dd abc\n", Some(tip)).unwrap(), QueueOutcome::Queued(String::new()));
        assert_eq!(queue_answer(Some(5), "land: --queue: no ticket for 3d within 240 s\n", Some(tip)).unwrap(), QueueOutcome::Queued(String::new()));
        assert!(matches!(
            queue_answer(
                Some(2),
                "land: queue full: depth 12 over 5 landed an hour (the last hour 3, the last 6 h 31) x 60 min (land.admit.backlog_minutes): keep building on your lane and queue again when it drains; p0 via land.run.train_priority\n",
                Some(tip),
            ),
            Ok(QueueOutcome::Deferred(ref why)) if why.contains("queue full")
        ));
        assert!(matches!(
            queue_answer(
                Some(2),
                "land: land.admit_p0_only_until=2026-12-22T12:00:00Z: normal tickets need land.run.admit until then\n",
                Some(tip),
            ),
            Ok(QueueOutcome::Deferred(ref why)) if why.contains("land.admit_p0_only_until")
        ));
        assert!(queue_answer(Some(2), "bash: syntax error\n", Some(tip)).is_err());
        // An admitting line earlier in the output never turns a later, unrelated exit 2 into a silent deferral.
        assert!(queue_answer(Some(2), "land: warning: /q/land_runs.jsonl unread, so land.admit.backlog_minutes admits\nland: --queue: bad ref\n", Some(tip)).is_err());
        assert!(queue_answer(Some(2), "land: queue full: depth 9 over 1 landed an hour (the last hour 1, the last 6 h 6) x 60 min (land.admit.backlog_minutes), but this tip replaces ticket 1-2-3: admitted\nland: --queue: bad ref\n", Some(tip)).is_err());
        assert!(queue_answer(Some(2), "land: queue full: depth 9 over 1 landed an hour (the last hour 1, the last 6 h 6) x 60 min (land.admit.backlog_minutes), but this tip replaces ticket 1-2-3: admitted\n", Some(tip)).is_err());
        assert!(queue_answer(Some(1), "RESULT red 3d6c: not green\n", Some(tip)).unwrap_err().contains("RESULT red"));
        assert!(queue_answer(Some(0), "noise\n", Some(tip)).is_err());
    }

    #[test]
    fn queue_answer_accepts_stacked_already_held_ticket_and_rejects_short_sha_noise() {
        let tip = "3d6cd864dd111111111111111111111111111111";
        let held_by = "bbbb222222222222222222222222222222222222";
        // scripts/land:3236-3237: when the seat's waiting ticket already holds this tip as an ancestor,
        // --queue prints STACKED ... whose tip already holds it + QUEUED <otip> <ot> and exits 0.
        let already_held = format!(
            "STACKED {tip} onto ticket 1797843261790842972-1087170-7793 (lane/x at {held_by}), whose tip already holds it: no new ticket (queue depth 10 over 2 landed in the last hour x 60 min)\nQUEUED {held_by} 1797843261790842972-1087170-7793\n"
        );
        assert_eq!(
            queue_answer(Some(0), &already_held, Some(tip)).unwrap(),
            QueueOutcome::Queued("1797843261790842972-1087170-7793".into()),
            "already-held stacked ticket must be accepted as this tip's ticket"
        );
        // A mismatched ticket id on an already-held STACKED line must still be refused.
        let wrong_ticket = format!(
            "STACKED {tip} onto ticket 1797843261790842972-1087170-7793 (lane/x at {held_by}), whose tip already holds it: no new ticket (over)\nQUEUED {held_by} 9999-9-9\n"
        );
        assert!(queue_answer(Some(0), &wrong_ticket, Some(tip)).is_err());
        // A 1-char or non-hex prefix must never match a tip SHA.
        assert!(queue_answer(Some(0), "QUEUED 3 1797843261790842972-1087170-7793\n", Some(tip)).is_err());
    }

    #[test]
    fn an_unlisted_seat_or_empty_list_queues_nothing() {
        let dir = std::env::temp_dir().join(format!("g5-autoqueue-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let posted = Arc::new(Mutex::new(Vec::new()));
        let tick = tick_for(&dir, Arc::clone(&calls), Arc::clone(&posted), "3d6cd864dd603d6cd864dd603d6cd864dd603d6c");
        let empty = Knobs::of(json!({"land.autoqueue_seats": []}).as_object().unwrap()).unwrap();
        let other = Knobs::of(json!({"land.autoqueue_seats": ["other-seat"]}).as_object().unwrap()).unwrap();
        let _ = tick.pass(&empty, 100.0, &mut |_, _, _| {});
        let _ = tick.pass(&other, 100.0, &mut |_, _, _| {});
        let _ = std::fs::remove_dir_all(&dir);
        assert!(calls.lock().unwrap().is_empty(), "off or unlisted queues nothing");
    }

    #[test]
    fn lane_refs_by_tip_and_surfaces_match_when_two_lane_refs_share_a_tip() {
        let seats: Vec<String> = vec!["seat-q".into()];
        let tip = "3d6cd864dd603d6cd864dd603d6cd864dd603d6c";
        let refs = lane_refs_by_tip(&|_: &[&str]| {
            Ok(format!(
                "refs/remotes/origin/lane/aaa-other {tip}\nrefs/remotes/origin/lane/q-cure {tip}\n"
            ))
        })
        .unwrap();
        let jobs = vec![json!({
            "job_id": "job_2",
            "kind": "TEST",
            "state": "SUCCEEDED",
            "exit_code": 0,
            "tip": tip,
            "serves": {"seat": "seat-q", "lane": "lane/q-cure"}
        })];
        let git = |_: &[&str]| -> Result<String, String> {
            Ok(format!("\u{1e}{tip}\u{1f}fix(bones): cure\n\nrust/crates/fleetd-bones/src/clock.rs\n"))
        };
        let got = lane_surfaces(&seats, &jobs, &refs, &git).unwrap();
        assert_eq!(got.len(), 1, "second lane ref sharing the tip must match serves.lane: {got:?}");
        assert_eq!(got[0].0, "seat-q");
        assert_eq!(got[0].1.lane, "q-cure");
    }

    /// Review cure: a listed seat that tested ANOTHER seat's lane tip (a review run from a detached tree, so its job
    /// names no serves.lane) must not queue that lane as its own, and a tip several lane refs share is never given to
    /// the alphabetically first one.
    #[test]
    fn a_job_naming_no_lane_owns_only_an_unambiguous_tip_no_other_seat_claims() {
        let seats: Vec<String> = vec!["seat-q".into()];
        let tip = "3d6cd864dd603d6cd864dd603d6cd864dd603d6c";
        let git = |_: &[&str]| -> Result<String, String> {
            Ok(format!("\u{1e}{tip}\u{1f}fix(bones): cure\n\nrust/crates/fleetd-bones/src/clock.rs\n"))
        };
        let reviewer = json!({"kind": "TEST", "state": "SUCCEEDED", "exit_code": 0, "tip": tip, "serves": {"seat": "seat-q"}});
        // Control: one lane ref at the tip, nobody else names it: the fallback holds (the qwen-2 case, no serves.lane).
        let one = BTreeMap::from([(tip.to_owned(), vec!["q-cure".to_owned()])]);
        assert_eq!(lane_surfaces(&seats, std::slice::from_ref(&reviewer), &one, &git).unwrap().len(), 1, "control: an unclaimed lone lane is the seat's");
        // Two lane refs at the tip and no serves.lane: which lane is the seat's is unknown, so none is.
        let two = BTreeMap::from([(tip.to_owned(), vec!["aaa-author".to_owned(), "q-cure".to_owned()])]);
        let got = lane_surfaces(&seats, std::slice::from_ref(&reviewer), &two, &git).unwrap();
        assert!(got.is_empty(), "an ambiguous tip is never given to the first lane ref: {got:?}");
        // The author's own job names the lane: the listed reviewer's run on that tip owns nothing.
        let theirs = BTreeMap::from([(tip.to_owned(), vec!["author-cure".to_owned()])]);
        let author = json!({"kind": "TEST", "state": "FAILED", "exit_code": 101, "tip": "1".repeat(40),
            "serves": {"seat": "author-seat", "lane": "lane/author-cure"}});
        let got = lane_surfaces(&seats, &[reviewer.clone(), author.clone()], &theirs, &git).unwrap();
        assert!(got.is_empty(), "a lane another seat's job names is that seat's, not the reviewer's: {got:?}");
        let named = json!({"kind": "TEST", "state": "SUCCEEDED", "exit_code": 0, "tip": tip, "serves": {"seat": "seat-q", "lane": "lane/author-cure"}});
        let got = lane_surfaces(&seats, &[named, author], &theirs, &git).unwrap();
        assert!(got.is_empty(), "even a reviewer job naming the author's lane does not make it the reviewer's: {got:?}");
    }

    /// Review cure: one look calls the land door at most once per seat, refused or not (the module's "one per seat per
    /// look"); a seat with several green lane tips and a refusing door must not start one --queue per tip per look.
    #[test]
    fn a_refusing_door_is_called_at_most_once_per_seat_per_look() {
        let dir = std::env::temp_dir().join(format!("g5-autoqueue-once-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tips: Vec<String> = (1..=3).map(|i| format!("{i}").repeat(40)).collect();
        let surf_tips = tips.clone();
        let read_tips = tips.clone();
        let calls = Arc::new(Mutex::new(0usize));
        let door_calls = Arc::clone(&calls);
        let tick = Tick {
            surfaces: Arc::new(move |_: &[String]| {
                Ok(surf_tips
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        ("seat-q".to_owned(), Surface { lane: format!("q-{i}"), tip: t.clone(), commits: vec![AutoQueueCommit { sha: t.clone(), subject: "fix: cure".into(), paths: vec!["src/a.rs".into()] }] })
                    })
                    .collect())
            }),
            read: Arc::new(move || {
                Ok(Snapshot {
                    jobs: read_tips.iter().map(|t| json!({"kind": "TEST", "state": "SUCCEEDED", "exit_code": 0, "tip": t})).collect(),
                    queued: Queued::default(),
                    land_runs: Vec::new(),
                })
            }),
            queue: Arc::new(move |_, _, _| {
                *door_calls.lock().unwrap() += 1;
                Err("land door exit Some(2): land: queue full".into())
            }),
            tell: Arc::new(|_, _, _| Ok(())),
            ledger: Ledger::under(&dir),
        };
        // A repeated setting word must not give the same seat a second turn at the door.
        let k = Knobs::of(json!({"land.autoqueue_seats": ["seat-q", "seat-r", " seat-q "]}).as_object().unwrap()).unwrap();
        let r = tick.pass(&k, 100.0, &mut |_, _, _| {});
        let _ = std::fs::remove_dir_all(&dir);
        assert!(r.is_err(), "the refusal is the pass's failure: {r:?}");
        assert_eq!(*calls.lock().unwrap(), 1, "one --queue per seat per look, refused or not");
        assert_eq!(k.seats, ["seat-q", "seat-r"]);
        let words = Knobs::of(json!({"land.autoqueue_seats": "seat-r, seat-q seat-r"}).as_object().unwrap()).unwrap();
        assert_eq!(words.seats, ["seat-r", "seat-q"]);
    }

    #[test]
    fn a_slow_land_door_never_holds_the_clock_and_its_answer_is_booked_by_a_later_look() {
        let dir = std::env::temp_dir().join(format!("g5-autoqueue-worker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tip = "3d6cd864dd603d6cd864dd603d6cd864dd603d6c";
        let calls = Arc::new(Mutex::new(Vec::new()));
        let posted = Arc::new(Mutex::new(Vec::new()));
        let fast = tick_for(&dir, Arc::clone(&calls), Arc::clone(&posted), tip);
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Mutex::new(held);
        let (entered_tx, entered) = std::sync::mpsc::channel::<()>();
        let entered_tx = Mutex::new(entered_tx);
        let door_calls = Arc::clone(&calls);
        let slow = Tick {
            surfaces: Arc::clone(&fast.surfaces),
            read: Arc::clone(&fast.read),
            queue: Arc::new(move |seat, lane, tip| {
                door_calls.lock().unwrap().push(format!("{seat}|{lane}|{tip}"));
                let _ = entered_tx.lock().unwrap().send(());
                // The door holds as scripts/land --queue does while its waiter runs the preflight.
                let _ = held.lock().unwrap().recv_timeout(std::time::Duration::from_secs(60));
                Ok(QueueOutcome::Queued("1797839999999999999-1-2".into()))
            }),
            tell: Arc::clone(&fast.tell),
            ledger: Ledger::under(&dir),
        };
        let part = Part::new(Arc::new(slow), Arc::new(|_: &str| -> Option<Value> { None }));
        let knobs = || Knobs::of(json!({"land.autoqueue_seats": ["seat-q"]}).as_object().unwrap()).unwrap();
        // The door is released only after the look has returned: a look that ran the door itself would never return.
        let first = part.start(knobs(), None, 100.0);
        let door_entered = entered.recv_timeout(std::time::Duration::from_secs(30)).is_ok();
        let running = part.busy.load(std::sync::atomic::Ordering::SeqCst);
        let second = part.start(knobs(), None, 130.0);
        let said_while_running = part.take_said();
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while part.busy.load(std::sync::atomic::Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        let said = part.take_said();
        let again = part.take_said();
        let calls = calls.lock().unwrap().clone();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(first, Ok(true), "the first look starts a worker");
        assert!(door_entered && running, "the look returned while its door call still runs on the worker");
        assert_eq!(second, Ok(false), "a look while the worker runs starts no second door call");
        assert!(said_while_running.is_none(), "nothing is booked before the worker answers");
        assert_eq!(calls, vec![format!("seat-q|lane/q-cure|{tip}")], "one door call");
        let events = said.expect("the worker's answer is booked").expect("the pass succeeded");
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!((events[0].0.as_str(), events[0].1.as_str()), ("seat.autoqueue", format!("seat-q@{tip}").as_str()));
        assert!(again.is_none(), "an answer is booked once");
        assert_eq!(posted.lock().unwrap().len(), 1, "the ticket is posted once");

    }

    /// The auto-queue tick reads its knobs through `Binds.setting`, bound in fleetd-front to the fab settings fold
    /// (`SettingsDuty::fold().get("fab")`, whose catalog is `shipped_fab.json`), the same fold `land.queue_door` and
    /// `land.run.*` live in; so the keys ship in `shipped_fab.json`, not in the fleet catalog.
    #[test]
    fn the_knobs_ship_in_the_fab_catalog_the_pass_reads() {
        let fleet = fleetd_store::settings::catalog::Catalog::shipped_fleet();
        let fab = fleetd_store::settings::catalog::Catalog::shipped_fab();
        for key in ["land.autoqueue_seats", "land.autoqueue_look_s"] {
            assert!(fab.entry(key).is_some(), "{key} must ship in shipped_fab.json, the fab fold this pass reads");
            assert!(fleet.entry(key).is_none(), "{key} must not ship in shipped_fleet.json: that is not the fold this pass reads");
        }
    }

    #[test]
    fn queue_full_satiety_is_a_clean_deferred_pass_and_real_errors_still_fail() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("autoqueue-satiety-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let tip = "3d6cd864dd603d6cd864dd603d6cd864dd603d6c";
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<usize>();
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<(Option<i32>, String)>();
        let entered_tx = Arc::new(Mutex::new(entered_tx));
        let reply_rx = Arc::new(Mutex::new(reply_rx));
        let posted = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls = Arc::new(Mutex::new(0usize));

        let entered_ref = Arc::clone(&entered_tx);
        let reply_ref = Arc::clone(&reply_rx);
        let calls_ref = Arc::clone(&calls);
        let posted_ref = Arc::clone(&posted);
        let binds = Binds {
            surfaces: Arc::new(move |seats: &[String]| {
                Ok(if seats.iter().any(|s| s == "seat-q") {
                    vec![(
                        "seat-q".to_owned(),
                        Surface {
                            lane: "lane/q-cure".into(),
                            tip: tip.into(),
                            commits: vec![AutoQueueCommit {
                                sha: tip.into(),
                                subject: "fix(bones): clean pass".into(),
                                paths: vec!["rust/crates/fleetd-bones/src/clock.rs".into()],
                            }],
                        },
                    )]
                } else {
                    Vec::new()
                })
            }),
            read: Arc::new(move || {
                Ok(Snapshot {
                    jobs: vec![json!({"job_id": "job_1", "kind": "TEST", "state": "SUCCEEDED", "exit_code": 0, "tip": tip})],
                    queued: Queued::default(),
                    land_runs: Vec::new(),
                })
            }),
            queue: Arc::new(move |_seat, _lane, tip| {
                let n = {
                    let mut g = calls_ref.lock().unwrap();
                    *g += 1;
                    *g
                };
                let _ = entered_ref.lock().unwrap().send(n);
                let (code, out) = reply_ref
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("test must send scripted land door reply");
                queue_answer(code, &out, Some(tip))
            }),
            tell: Arc::new(move |who, text, key| {
                posted_ref.lock().unwrap().push(format!("{who}|{key}|{text}"));
                Ok(())
            }),
            setting: Arc::new(|key: &str| match key {
                "land.autoqueue_seats" => Some(json!(["seat-q"])),
                "land.autoqueue_look_s" => Some(json!(30)),
                _ => None,
            }),
            agreed: None,
        };

        let bones = Bones::start(&dir).unwrap();
        mount(&bones, &dir, binds).unwrap();

        struct FenceBody(std::sync::mpsc::Sender<()>);
        impl Body for FenceBody {
            fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
                let _ = self.0.send(());
                Outcome::Unchanged
            }
        }
        let (ftx, frx) = std::sync::mpsc::channel();
        bones
            .project(
                "autoqueue-satiety-fence",
                8,
                Mount {
                    inputs: Vec::new(),
                    due_in: None,
                    at_start: false,
                    doc: "test synchronization fence".into(),
                    body: Box::new(FenceBody(ftx)),
                },
            )
            .unwrap();

        let step_once = || {
            let _ = bones.ask(TICK);
            let _ = bones.ask("q:autoqueue-satiety-fence");
            frx.recv_timeout(std::time::Duration::from_secs(10)).expect("fence tick timed out");
        };
        let sync_fence = || {
            let _ = bones.ask("q:autoqueue-satiety-fence");
            frx.recv_timeout(std::time::Duration::from_secs(10)).expect("fence sync timed out");
        };
        let wait_worker_entered = |target: usize| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let mut entered = false;
            while std::time::Instant::now() < deadline {
                match entered_rx.try_recv() {
                    Ok(n) if n >= target => {
                        sync_fence();
                        entered = true;
                        break;
                    }
                    Ok(_) => continue,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        step_once();
                        std::thread::yield_now();
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => panic!("door channel disconnected"),
                }
            }
            assert!(entered, "auto-queue worker #{target} never entered door");
        };

        // Pass 1: door refuses with queue full (exit 2 satiety) -> clean deferred pass, NOT failed!
        assert_eq!(entered_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap(), 1);
        reply_tx
            .send((
                Some(2),
                "land: queue full: depth 12 over 5 landed an hour (the last hour 3, the last 6 h 31) x 60 min (land.admit.backlog_minutes): keep building on your lane and queue again when it drains; p0 via land.run.train_priority\n".into(),
            ))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut next_entered = false;
        while std::time::Instant::now() < deadline {
            step_once();
            let j = bones.job(TICK).unwrap();
            let tp = bones.timed_passes()().into_iter().find(|p| p.id == TICK).expect("auto-queue timed pass");
            assert!(
                matches!(j.last.as_ref().map(|r| &r.outcome), Some(Outcome::Unchanged)),
                "queue full satiety must record a clean deferred pass (Outcome::Unchanged), not Failed: {:?}",
                j.last
            );
            assert!(tp.failed.is_none(), "timed pass must not alarm failed on queue full: {tp:?}");
            if matches!(entered_rx.try_recv(), Ok(n) if n >= 2) {
                sync_fence();
                next_entered = true;
                break;
            }
            std::thread::yield_now();
        }
        assert!(next_entered, "worker #2 never entered after deferred pass");
        let tp1 = bones.timed_passes()().into_iter().find(|p| p.id == TICK).expect("auto-queue timed pass");
        assert!(tp1.failed.is_none(), "timed pass must not alarm failed on queue full: {tp1:?}");
        assert!(tp1.last_at.is_some(), "timed pass must record clean completion time: {tp1:?}");
        assert!(Ledger::under(&dir).doc().is_empty(), "deferred tip must not be written to ledger");
        assert!(posted.lock().unwrap().is_empty(), "deferred tip must not post a false queued chat row");

        // Pass 2: genuine error (broken script / non-satiety exit 2) MUST still fail loud!
        reply_tx
            .send((Some(2), "bash: line 1: syntax error near unexpected token\n".into()))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut j2 = None;
        while std::time::Instant::now() < deadline {
            step_once();
            let j = bones.job(TICK).unwrap();
            if matches!(j.last.as_ref().map(|r| &r.outcome), Some(Outcome::Failed(msg)) if msg.contains("syntax error")) {
                j2 = Some(j);
                break;
            }
            std::thread::yield_now();
        }
        let j2 = j2.expect("non-satiety exit 2 never recorded Failed");
        let tp2 = bones.timed_passes()().into_iter().find(|p| p.id == TICK).expect("auto-queue timed pass");
        assert!(
            matches!(j2.last.as_ref().map(|r| &r.outcome), Some(Outcome::Failed(_))),
            "non-satiety exit 2 must still fail loud: {:?}",
            j2.last
        );
        assert!(tp2.failed.is_some(), "timed pass must report real error: {tp2:?}");

        // Pass 3: genuine exit 127 error MUST still fail loud!
        wait_worker_entered(3);
        reply_tx.send((Some(127), "scripts/land: command not found\n".into())).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut j3 = None;
        while std::time::Instant::now() < deadline {
            step_once();
            let j = bones.job(TICK).unwrap();
            if matches!(j.last.as_ref().map(|r| &r.outcome), Some(Outcome::Failed(msg)) if msg.contains("command not found")) {
                j3 = Some(j);
                break;
            }
            std::thread::yield_now();
        }
        let j3 = j3.expect("exit 127 never recorded Failed");
        assert!(
            matches!(j3.last.as_ref().map(|r| &r.outcome), Some(Outcome::Failed(_))),
            "exit 127 must still fail loud: {:?}",
            j3.last
        );

        // Pass 4: queue drains and door returns QUEUED -> retries cleanly, records ledger, posts chat row!
        wait_worker_entered(4);
        reply_tx
            .send((Some(0), format!("QUEUED {tip} 1797843261790842972-1-2\n")))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut j4 = None;
        while std::time::Instant::now() < deadline {
            step_once();
            let j = bones.job(TICK).unwrap();
            if matches!(j.last.as_ref().map(|r| &r.outcome), Some(Outcome::Changed)) {
                j4 = Some(j);
                break;
            }
            std::thread::yield_now();
        }
        let j4 = j4.expect("after drain, retry never recorded Changed");
        let tp4 = bones.timed_passes()().into_iter().find(|p| p.id == TICK).expect("auto-queue timed pass");
        drop(reply_tx);
        bones.stop();
        let ledger = Ledger::under(&dir).doc();
        let posted_rows = posted.lock().unwrap().clone();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            matches!(j4.last.as_ref().map(|r| &r.outcome), Some(Outcome::Changed)),
            "after drain, retry must queue cleanly (Outcome::Changed): {:?}",
            j4.last
        );
        assert!(tp4.failed.is_none(), "after recovery, timed pass must be clean: {tp4:?}");
        assert!(
            ledger.get("seat-q").and_then(Value::as_object).is_some_and(|m| m.contains_key(tip)),
            "queued tip must be recorded in ledger once admitted: {ledger:?}"
        );
        assert_eq!(posted_rows.len(), 1, "exactly one chat row posted after admission: {posted_rows:?}");
    }

    #[test]
    fn busy_worker_does_not_consume_agreed_owed_due_interval() {
        let dir = std::env::temp_dir().join(format!("g5-autoqueue-busy-owed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tell: Tell = Arc::new(|_, _, _| Ok(()));
        let leg = Arc::new(Leg::new(&dir, Arc::new(|_, _| Ok(Vec::new())), Arc::clone(&tell)));
        let owed_knobs = OwedKnobs::from_lookup(&|_| None);
        let tick = Arc::new(Tick {
            surfaces: Arc::new(|_| Ok(Vec::new())),
            read: Arc::new(|| Ok(Snapshot { jobs: Vec::new(), queued: Queued::default(), land_runs: Vec::new() })),
            queue: Arc::new(|_, _, _| Ok(QueueOutcome::Queued(String::new()))),
            tell,
            ledger: Ledger::under(&dir),
        });
        let mut part = Part::new(tick, Arc::new(|_: &str| None));
        part.owed = Some(Arc::clone(&leg));
        let empty = Knobs { seats: Vec::new(), look_s: 120.0 };
        // First dispatch primes agreedowed's clock at t = 100.0 without spawning a worker.
        assert_eq!(part.dispatch(Knobs { seats: Vec::new(), look_s: 120.0 }, 100.0), Ok(false));
        // While a worker is busy, dispatching past look_s (900s) must return false WITHOUT advancing leg.last.
        part.busy.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(part.dispatch(empty, 1100.0), Ok(false));
        assert!(leg.due(&owed_knobs, 1101.0), "busy worker consumed agreedowed due interval without running it");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
