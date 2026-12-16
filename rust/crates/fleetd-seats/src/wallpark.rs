//! `wallpark` — THE WALL-PARK ACTUATOR: gen3 `fleetd/seats/wallpark.py` `class Lifecycle` (370-1013), the write half
//! of the wall episode whose read half (`episode`, `admission_reason`, the id hash) is [`crate::lifecycle`].
//!
//! A seat that meets a dated wall is PARKED: its episode is written first (`parking`, so intent survives a crash), then
//! it is held — FROZEN (its cgroup tree, so it makes zero requests and keeps its session), or, when the freeze refuses
//! over a seat proven between turns, its pane STOPPED (the named fallback, relaunched at the wake), or, when neither can
//! run, WATCHED (nothing holds it, but the dated reset still owes its turn, gen3 task/13161). At the reset the WAKE
//! undoes the hold and judges the seat as it stands: a thawed or watched seat that still lives is typed its continue
//! turn ([`crate::wallturn::continue_episode`]); a stopped one is relaunched onto its own session. `unpark` (the
//! owner's release), `lift` (the wall is gone before its reset: the account moved, gen3 `autoswitch.lift_parks`) and
//! `ran_past` (the seat shows progress after its park, so the wall it waits out no longer holds it) close an episode
//! `cancelled`; `defer_wake` persists the due wake before it runs; `defer_reset` re-dates a held
//! park onto a newly read longer reset.
//!
//! Every effect goes through gen3's guard, in gen3's order: the caller's authority, the seat's custody fence
//! ([`crate::record::enter_custody`], gen3 `seatfence.enter`) with its live lease and legacy owner intent read under it,
//! then the seat's `<records>/<seat>.lifecycle` lock, then the binding re-read. Nothing acts on a guess: a census,
//! a fleet hold, a rest, a birth or a binding that does not read refuses, and the refusal is the answer.
//!
//! What it acts THROUGH is [`Seams`], bound by duty 2 ([`crate::duty`]'s `ParkSeams`) over the native freezer, the
//! stop set ([`crate::lifecycle::stop_plan`]), the relaunch verb and the pane waker; a test binds its double.
//!
//! NAMED DIVERGENCES from gen3: the whole-fleet arrivals fence (`arrivals.launch`) has no gen5 port, so the guard
//! takes the custody fence and the lifecycle lock only; the `_WAKE` admission permit is not needed because gen5's
//! relaunch reads no wall custody at its launch boundary; gen3's `_wake_vendor` and the native relaunch arm are one arm
//! here, since gen5's one relaunch verb builds either start; a fleet-hold refusal's friction row (`_report_hold`) is
//! not written (gen5 has no friction writer in this crate), the refusal still names the cause; a vendor seat whose
//! relaunch would not resume its conversation is never stopped, only watched (`check`; gen3 froze it instead).

use crate::lifecycle::{episode, episode_id, park_binding, HARNESS_VENDOR_CLI, PARK_FIELD, PARK_IDENTITY, PARK_TERMINAL};
use crate::record::{self, Register};
use crate::recipe::{Lookup, Settings};
use serde_json::{json, Map, Value};
use std::path::Path;

/// gen3 `HOLD_FREEZE`: the holding act, the seat's cgroup tree frozen.
pub const HOLD_FREEZE: &str = "freeze";
/// gen3 `HOLD_STOP`: the named fallback, the pane stopped and relaunched at the wake.
pub const HOLD_STOP: &str = "stop";
/// gen3 `HOLD_WATCH`: nothing holds the seat; the dated reset still owes its turn.
pub const HOLD_WATCH: &str = "watch";
/// gen3 `seats.wall_park_enabled`: the policy switch every effect reads first.
pub const ENABLED_KEY: &str = "seats.wall_park_enabled";
/// gen3 `verbs.serve`'s usage line.
pub const USAGE: &str = "usage: fleet seat park SEAT | unpark SEAT --episode ID";
/// gen3 `unchanged.TAIL`: what a no-op answer ends with.
const UNCHANGED_TAIL: &str = "nothing was written and nobody was told";

/// A refused effect, or a no-op the caller asked for already holding (gen3 `Refused` / `Unchanged`).
#[derive(Debug, Clone, PartialEq)]
pub enum Refused {
    Why(String),
    Unchanged { subject: String, state: String },
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::Why(why) => f.write_str(why),
            Refused::Unchanged { subject, state } => write!(f, "{subject}: already {state}: {UNCHANGED_TAIL}"),
        }
    }
}

fn no<T>(why: impl Into<String>) -> Result<T, Refused> { Err(Refused::Why(why.into())) }

/// A dated reset (gen3 `Reset`): its epoch and the zone it was read in.
#[derive(Debug, Clone, PartialEq)]
pub struct Reset { pub at: f64, pub zone: Option<String> }

/// A process birth (gen3 the episode's `process`): pid and kernel start time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Birth { pub pid: i64, pub starttime: u64 }

impl Birth {
    fn value(self) -> Value { json!({"pid": self.pid, "starttime": self.starttime}) }
}

/// Who acts: a name, and why it may not act on the seat (gen3 `verbs._may_act`), `None` when it may.
#[derive(Debug, Clone, PartialEq)]
pub struct Caller { pub name: String, pub denied: Option<String> }

impl Caller {
    /// gen3 `worker_caller`: the wall worker's own admitted caller, `wall-wake` holding seats.manage.
    pub fn worker() -> Caller { Caller { name: crate::wallturn::SENDER.to_owned(), denied: None } }
}

/// What an automatic park was offered (gen3 `park(expected=, reset=, observed_at=, expected_process=)`).
#[derive(Debug, Clone, Default)]
pub struct Candidate {
    pub expected: Option<Map<String, Value>>,
    pub reset: Option<Reset>,
    pub observed_at: Option<f64>,
    pub expected_process: Option<Birth>,
}

/// The seat facts a park reads (gen3 `seats.facts`): `None` is UNKNOWN, and every check refuses on it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Facts {
    pub program: Option<String>,
    pub line: Option<String>,
    pub turn: Option<String>,
    pub retired: Option<bool>,
    pub paused: Option<bool>,
    pub frozen: Option<bool>,
    pub saved: Option<bool>,
    pub settings: Option<String>,
}

/// One census row filed under the seat (gen3 `census.by_seat[seat]`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Row {
    pub pid: i64,
    pub session: Option<String>,
    pub home: Option<String>,
    pub comm: String,
    pub child: bool,
    pub headless: bool,
    pub pane: Option<String>,
    pub leader: Option<i64>,
}

/// One pane of a host's custody-grade inventory (gen3 `hosts.custody_list`).
#[derive(Debug, Clone, PartialEq)]
pub struct Pane { pub handle: String, pub alive: bool, pub leader: Option<i64> }

/// What the actuator acts through. Every arm is a real effect or a fresh read; none caches.
pub trait Seams {
    fn register(&self) -> &Register;
    /// The chat store's dir, where the custody fence lives; `None` refuses every guarded act.
    fn chat_dir(&self) -> Option<&Path>;
    fn setting(&self, key: &str) -> Lookup;
    /// gen3 `_lease_free`: `Some(true)` free, `Some(false)` held, `None` when a witness will not read.
    fn lease_free(&self, seat: &str, record: &Map<String, Value>) -> Option<bool>;
    /// gen3 `fleet_held`: `Some(false)` only when no whole-fleet hold stands.
    fn fleet_held(&self) -> Option<bool>;
    /// gen3 `rest.read` + `rest.over`: `Ok(true)` when an owner rest holds the seat now.
    fn rest_holds(&self, seat: &str, now: f64) -> Result<bool, String>;
    fn facts(&self, seat: &str, now: f64) -> Facts;
    /// The seat's census rows; `Err` when the census did not read complete.
    fn census(&self, seat: &str) -> Result<Vec<Row>, String>;
    /// The kernel's start time for `pid`, read now.
    fn starttime(&self, pid: i64) -> Option<u64>;
    /// A fresh custody-grade pane inventory of the named host.
    fn panes(&self, host: Option<&str>) -> Result<Vec<Pane>, String>;
    /// gen3 `seats.pane_wall`: the wall's dated reset read off the seat's pane.
    fn pane_wall(&self, seat: &str, record: &Map<String, Value>, now: f64) -> Option<Reset>;
    /// gen3 `interrupts.freeze`: `Ok` when the tree froze, `Err(why)` when the freeze refused.
    fn freeze(&self, seat: &str, until: f64, because: &str, now: f64, record: &Map<String, Value>, process: Birth) -> Result<(), String>;
    /// gen3 `freezeverb.read`: `Ok(true)` when a freeze record still stands.
    fn freeze_retained(&self, seat: &str) -> Result<bool, String>;
    /// gen3 `freezeverb.thaw`: `(ok, why)`; only `Some(false)` is a thaw that did not happen.
    fn thaw(&self, seat: &str) -> (Option<bool>, Option<String>);
    /// gen3 `verbs._stop_pane`: the pane and every process of its window gone, or why not.
    fn stop_pane(&self, seat: &str, record: &Map<String, Value>) -> Result<(), String>;
    /// gen3 `resume.plan` + `_launch` (`harnesses.start_for` for a vendor CLI): start the gone seat on its recipe.
    fn relaunch(&self, seat: &str) -> Result<(), String>;
    /// gen3 `type_continue`: one look typing the wall's continue turn under `key`.
    fn look(&self, seat: &str, line: &str, key: &str, stated: f64) -> (String, String);
    /// gen3 `page_missed_turn`: the lead told, else None.
    #[allow(clippy::too_many_arguments)]
    fn page(&self, record: &Map<String, Value>, seat: &str, stated: f64, misses: i64, status: &str, detail: &str, key: &str) -> Option<String>;
    /// The seat's newest proof of PROGRESS after `since`: its conversation or transcript written, or an assistant turn
    /// recorded, after that instant -> (when, what showed it), or None when none reads after it.
    fn progress(&self, seat: &str, record: &Map<String, Value>, since: f64) -> Option<(f64, String)>;
}

/// How long after its park a seat's write still counts as the walled turn's own (a flush, a checkpoint), not progress
/// past the wall ([`Lifecycle::ran_past`]).
pub const RAN_PAST_GRACE_KEY: &str = "seats.wall_ran_past_grace_s";
/// [`RAN_PAST_GRACE_KEY`]'s shipped value.
pub const RAN_PAST_GRACE_DEFAULT_S: f64 = 120.0;

struct SeamSettings<'a>(&'a dyn Seams);

impl Settings for SeamSettings<'_> {
    fn setting(&self, key: &str) -> Lookup { self.0.setting(key) }
}

/// Python truthiness of a setting (gen3 `if not home.setting(key)`).
fn truthy(lookup: &Lookup) -> bool {
    match lookup {
        Lookup::Value(Value::Bool(b)) => *b,
        Lookup::Value(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Lookup::Value(Value::String(s)) => !s.is_empty(),
        Lookup::Value(Value::Array(a)) => !a.is_empty(),
        Lookup::Value(Value::Object(o)) => !o.is_empty(),
        _ => false,
    }
}

fn vendor(record: &Map<String, Value>) -> bool { record.get("harness").and_then(Value::as_str) == Some(HARNESS_VENDOR_CLI) }

fn binding(record: &Map<String, Value>) -> Map<String, Value> { park_binding(&Value::Object(record.clone())) }

fn num(map: &Map<String, Value>, key: &str) -> Option<f64> { map.get(key).and_then(Value::as_f64).filter(|v| v.is_finite()) }

fn text<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> { map.get(key).and_then(Value::as_str) }

/// gen3 `_vendor_binding_ok` over a binding.
fn vendor_binding_ok(bound: &Map<String, Value>) -> bool {
    use crate::lifecycle::{PARK_VENDOR_COMMAND, PARK_VENDOR_REQUIRED};
    PARK_VENDOR_REQUIRED.iter().all(|k| bound.contains_key(*k))
        && PARK_VENDOR_COMMAND.iter().any(|k| bound.contains_key(*k))
        && bound.values().all(|v| v.as_str().is_some_and(|s| !s.is_empty()))
}

/// The validated episode of `record` as its raw map (gen3 `episode`), `None` when no field stands.
fn held_of(record: &Map<String, Value>) -> Result<Option<Map<String, Value>>, Refused> {
    match episode(&Value::Object(record.clone())) {
        Err(why) => no(why),
        Ok(None) => Ok(None),
        Ok(Some(_)) => Ok(record.get(PARK_FIELD).and_then(Value::as_object).cloned()),
    }
}

fn phase(held: &Map<String, Value>) -> &str { text(held, "phase").unwrap_or("") }

/// Whether the caller's `--episode` word names `held`: its full id, or the short id fleet itself printed for it (the first
/// [`SHORT_ID`] characters). 12-12 23:55Z: `fleet seat unpark fleet-rebuild-neon --episode 578f0088bce6` answered "wall
/// episode changed/UNKNOWN" over a park still in force, because every line fleet prints shortens the id
/// ([`crate::lifecycle::short_id`]) and this compared it whole, so the verb could not end the episode it named. A word
/// that is no prefix of the stored id still refuses: the changed/UNKNOWN guard stands.
fn names(held: &Map<String, Value>, expected: &str) -> bool {
    use crate::lifecycle::SHORT_ID;
    text(held, "id").is_some_and(|id| id == expected || (expected.chars().count() >= SHORT_ID && id.starts_with(expected)))
}

fn with(held: &Map<String, Value>, fields: &[(&str, Value)]) -> Map<String, Value> {
    let mut next = held.clone();
    for (k, v) in fields { next.insert((*k).to_owned(), v.clone()); }
    next
}

/// Re-hash an episode whose `reset_at` moved (gen3 `_episode_id(binding, process, at)`).
fn rehash(mut held: Map<String, Value>) -> Result<Map<String, Value>, Refused> {
    let id = episode_id(held.get("binding").unwrap_or(&Value::Null), held.get("process").unwrap_or(&Value::Null), held.get("reset_at").unwrap_or(&Value::Null))
        .ok_or_else(|| Refused::Why("wall park episode identity cannot be spelled".into()))?;
    held.insert("id".into(), json!(id));
    Ok(held)
}

/// The record's wall episode re-bound to a moved worktree (`fleet seat set --cwd`): its binding's `worktree` re-spelled
/// as `to` and its id re-hashed over it, so the wake's identity check (`binding(record) == held.binding`) reads the moved
/// record as the same seat. Only `worktree` moves: a binding that drifted in any other key stays drifted, and the wake
/// still refuses it. A live (`parked`/`wake_due`) episode and an ended tombstone move; Ok(None) is no episode. An
/// in-flight one (`parking`/`waking`/`unknown`) refuses, since its effect reads the binding it started on, and so does
/// custody that does not validate (gen3 `episode`'s UNKNOWN holds the seat).
pub fn rebind_worktree(record: &Map<String, Value>, to: &str) -> Result<Option<Map<String, Value>>, String> {
    let Some(held) = held_of(record).map_err(|e| e.to_string())? else { return Ok(None) };
    if !PARK_TERMINAL.contains(&phase(&held)) && !matches!(phase(&held), "parked" | "wake_due") {
        return Err(format!("its wall episode is {}, an in-flight effect that needs reconciliation before its seat moves", phase(&held)));
    }
    let mut bound = held.get("binding").and_then(Value::as_object).cloned().unwrap_or_default();
    bound.insert("worktree".into(), json!(to));
    rehash(with(&held, &[("binding", Value::Object(bound))])).map(Some).map_err(|e| e.to_string())
}

/// gen3 Python `%s` of a float epoch: an integral one keeps its `.0`.
fn py_num(v: Option<&Value>) -> String {
    match v.and_then(Value::as_f64) {
        Some(f) if f.fract() == 0.0 && f.abs() < 1e16 => format!("{f:.1}"),
        Some(f) => f.to_string(),
        None => "None".into(),
    }
}

/// The wall-park actuator over its seams and a clock (gen3 `Lifecycle(verbs, custody=, fleet_held=, clock=)`).
pub struct Lifecycle<'a> {
    seams: &'a dyn Seams,
    clock: &'a dyn Fn() -> f64,
}

impl<'a> Lifecycle<'a> {
    pub fn new(seams: &'a dyn Seams, clock: &'a dyn Fn() -> f64) -> Self { Lifecycle { seams, clock } }

    fn now(&self) -> f64 { (self.clock)() }

    fn read(&self, seat: &str) -> Result<Map<String, Value>, Refused> {
        match self.seams.register().get_map(seat) {
            Ok(Some(record)) if record.get("error").is_none_or(Value::is_null) => Ok(record),
            _ => no("seat record UNKNOWN"),
        }
    }

    /// The seat's `<records>/<seat>.lifecycle` lock, refuse-fast (gen3 `ledgerfile.locked(..., timeout=0)`).
    fn lifecycle_lock(&self, seat: &str) -> Result<fleetd_infra::fs::LockGuard, Refused> {
        let path = self.seams.register().records_dir().join(format!("{seat}.lifecycle.lock"));
        fleetd_infra::fs::LockGuard::try_exclusive(&path).map_err(|_| Refused::Why("seat lifecycle lock held/UNKNOWN".into()))
    }

    /// gen3 `_guard`: authority, the custody fence with the lease read under it, the lifecycle lock, the binding re-read.
    fn guard<T>(&self, caller: &Caller, seat: &str, act: impl FnOnce(Map<String, Value>) -> Result<T, Refused>) -> Result<T, Refused> {
        if !record::valid_name(seat) {
            return no("invalid seat");
        }
        if let Some(denied) = &caller.denied {
            return no(denied.clone());
        }
        let record = self.read(seat)?;
        let Some(chat) = self.seams.chat_dir() else { return no("seat custody anchor is UNKNOWN") };
        if record::custody_held(seat) {
            return no("nested wall custody for one seat is foreign");
        }
        let _custody = record::enter_custody(chat, seat).map_err(|e| Refused::Why(e.to_string()))?;
        if self.seams.lease_free(seat, &record) != Some(true) {
            return no("seat lease or owner-intent custody held/UNKNOWN");
        }
        let _lock = self.lifecycle_lock(seat)?;
        let current = self.read(seat).map_err(|_| Refused::Why("seat binding changed/UNKNOWN".into()))?;
        if binding(&current) != binding(&record) {
            return no("seat binding changed/UNKNOWN");
        }
        act(current)
    }

    /// gen3 `_fence`: the custody fence and lifecycle lock WITHOUT the lease gate, for an act that starts nothing.
    fn fence<T>(&self, caller: &Caller, seat: &str, act: impl FnOnce(Map<String, Value>) -> Result<T, Refused>) -> Result<T, Refused> {
        if !record::valid_name(seat) {
            return no("invalid seat");
        }
        if let Some(denied) = &caller.denied {
            return no(denied.clone());
        }
        let Some(chat) = self.seams.chat_dir() else { return no("seat custody anchor is UNKNOWN") };
        let _custody = record::enter_custody(chat, seat).map_err(|e| Refused::Why(e.to_string()))?;
        let _lock = self.lifecycle_lock(seat)?;
        act(self.read(seat)?)
    }

    /// gen3 `_policy`: intent admission only, no pane or process I/O.
    fn policy(&self, caller: &Caller, record: &Map<String, Value>, now: f64) -> Result<(), Refused> {
        let seat = text(record, "seat").unwrap_or("");
        if !truthy(&self.seams.setting(ENABLED_KEY)) {
            return no("wall lifecycle policy is disabled");
        }
        let operator = match self.seams.setting("seats.integrator_seat") {
            Lookup::Value(Value::String(s)) => s,
            _ => String::new(),
        };
        if operator.is_empty() || seat == operator || seat == caller.name {
            return no("integrator/self custody refuses automated seat lifecycle");
        }
        let held = self.seams.fleet_held();
        if held != Some(false) {
            let kind = if held == Some(true) { "a REAL hold" } else { "the reader FAILED or was INCONCLUSIVE" };
            let said = match held { Some(true) => "True", Some(false) => "False", None => "None" };
            return no(format!("fleet hold {kind}: the whole-fleet hold read answered {said} for seat {seat}; re-read with `fleet q drain` and `fleet fleet wake --dry-run`. Automated seat lifecycle stays closed on a fleet the owner may have held."));
        }
        if record.get("desired_down").is_some_and(|v| !v.is_null()) {
            return no("desired-down holds this seat");
        }
        let rest = self.seams.rest_holds(seat, now);
        if !matches!(rest, Ok(false)) {
            let (kind, said) = match &rest { Err(why) => ("the reader FAILED", why.clone()), _ => ("a REAL hold", "a standing rest".to_owned()) };
            return no(format!("owner rest {kind}: the seat-rest read answered {said} for seat {seat}; re-read with `fleet seat rest {seat}` (or `fleet q seats`). Automated seat lifecycle stays closed on a rest that may hold."));
        }
        if vendor(record) {
            if !vendor_binding_ok(&binding(record)) {
                return no("vendor seat/pane/command binding UNKNOWN");
            }
        } else if PARK_IDENTITY.iter().any(|k| text(record, k).is_none_or(str::is_empty)) {
            return no("seat/session/pane binding UNKNOWN");
        }
        Ok(())
    }

    /// The saved-recipe facts both `_check` and `_wake_policy` read.
    fn recipe_kept(record: &Map<String, Value>, facts: &Facts) -> Result<(), Refused> {
        let kept = facts.settings.as_deref() == Some(crate::state::SETTINGS_KEPT);
        if vendor(record) {
            // Its record's own launch line is the recipe; `saved` (its CLI's store, often unread) decides nothing here.
            if !kept {
                return no("vendor start recipe UNKNOWN");
            }
        } else if facts.saved != Some(true) || !kept {
            return no("saved session/recipe UNKNOWN");
        }
        Ok(())
    }

    /// gen3 `_check`: the seat proven live and walled with ONE main process (`parking`), or proven gone (`!parking`).
    /// -> the process birth and whether its pane may be stopped (between turns, and a relaunch that resumes), when parking.
    fn check(&self, caller: &Caller, record: &Map<String, Value>, now: f64, parking: bool) -> Result<Option<(Birth, bool)>, Refused> {
        use crate::state::{ENDED_TURNS, LINE_REFUSING, NOT_RUNNING, RUNNING};
        self.policy(caller, record, now)?;
        let seat = text(record, "seat").unwrap_or("");
        let rows: Vec<Row> = self.seams.census(seat).map_err(|_| Refused::Why("process census UNKNOWN".into()))?.into_iter().filter(|r| !r.child).collect();
        let facts = self.seams.facts(seat, now);
        if [facts.retired, facts.paused, facts.frozen].iter().any(|f| *f != Some(false)) {
            return no("retirement/pause/freeze held/UNKNOWN");
        }
        Self::recipe_kept(record, &facts)?;
        let vendor = vendor(record);
        let mains: Vec<&Row> = rows.iter().filter(|r| !vendor || !r.headless).collect();
        if !parking {
            if facts.program.as_deref() != Some(NOT_RUNNING) || !mains.is_empty() {
                return no("seat is live or process absence UNKNOWN");
            }
            return Ok(None);
        }
        // A SEAT WALLED MID-TURN IS HELD BY FREEZE ONLY (gen3 task/12116): a freeze keeps the turn, so it needs only a
        // live seat; the stop fallback loses the turn, so it still needs the seat proven between turns.
        if facts.program.as_deref() != Some(RUNNING) {
            return no("seat is not proven live");
        }
        if facts.line.as_deref() != Some(LINE_REFUSING) {
            return no("seat is not proven walled");
        }
        let row = if vendor {
            let names = crate::census::vendor_names(record);
            if names.is_empty() { return no("vendor process identity UNKNOWN"); }
            let own: Vec<&&Row> = mains.iter().filter(|r| names.contains(&r.comm)).collect();
            if own.len() != 1 {
                return no(format!("one vendor main process is not proven ({} rows of comm {})", own.len(), names.join(" or ")));
            }
            if own[0].pid <= 0 {
                return no("vendor process pid UNKNOWN");
            }
            *own[0]
        } else {
            if mains.len() != 1 {
                return no("one native main process is not proven");
            }
            let row = mains[0];
            let same_home = row.home.as_deref().zip(text(record, "config_home")).is_some_and(|(a, b)| realpath(a) == realpath(b));
            if row.session.as_deref() != text(record, "session") || !same_home || row.pid <= 0 {
                return no("process/session/home binding UNKNOWN");
            }
            row
        };
        let Some(starttime) = self.seams.starttime(row.pid) else { return no("process birth UNKNOWN") };
        if vendor {
            self.vendor_pane(record, row)?;
        }
        // THE STOP FALLBACK MUST RESUME THE CONVERSATION. A native seat's saved session is proven above. A vendor CLI's
        // relaunch resumes only when its family resumes by id AND its live process provably holds the recorded session
        // (the census row's session, read from the family's own session or lock file the process holds: gen3
        // `harnesses.live_sessions`); a recorded id alone is no proof the conversation exists. gen3 froze a vendor pane
        // through its host scope (`freezeverb._pid_targets`, not ported), so its stop was rare; gen5's vendor freeze always
        // refuses, and a stop then relaunched a Devin seat on a FRESH conversation at its wall's reset (12-13). A vendor
        // seat whose relaunch would not resume is watched instead: the reset types its continue turn (divergence
        // wallpark-vendor-sessionless-watch-not-stop).
        let resumes = !vendor || (crate::recipe::resume_port(record).is_some()
            && row.session.as_deref().is_some_and(|held| !held.trim().is_empty() && Some(held) == text(record, "session")));
        Ok(Some((Birth { pid: row.pid, starttime }, resumes && facts.turn.as_deref().is_some_and(|t| ENDED_TURNS.contains(&t)))))
    }

    /// gen3 `_vendor_pane`: the vendor process sits in the seat's recorded pane, by its environ's handle or by its
    /// session leader naming exactly one live pane; any ambiguity refuses, never a guess.
    fn vendor_pane(&self, record: &Map<String, Value>, row: &Row) -> Result<(), Refused> {
        let handle = text(record, "handle");
        if row.pane.is_some() && row.pane.as_deref() == handle {
            return Ok(());
        }
        let Some(leader) = row.leader else {
            return match &row.pane {
                Some(env) => no(format!("the vendor process's pane handle {env} is not the recorded {}", handle.unwrap_or("None"))),
                None => no("vendor pane custody UNKNOWN: no pane handle or session leader"),
            };
        };
        let rows = self.seams.panes(text(record, "pane_host")).map_err(|e| Refused::Why(format!("pane custody inventory UNKNOWN: {e}")))?;
        let led: Vec<&Pane> = rows.iter().filter(|p| p.alive && p.leader == Some(leader)).collect();
        if led.len() != 1 {
            return no(format!("the vendor process's session leader binds {} live panes; pane custody is UNKNOWN", led.len()));
        }
        if Some(led[0].handle.as_str()) != handle && rows.iter().any(|p| p.alive && Some(p.handle.as_str()) == handle) {
            return no(format!("the vendor process's pane {} is live under a different handle than the recorded {}", led[0].handle, handle.unwrap_or("None")));
        }
        Ok(())
    }

    /// gen3 `_save`: intent survives a crash before any pane or process effect. `previous` archives an ended
    /// episode's tombstone into `wall_park_history` with the new intent.
    fn save(&self, record: &Map<String, Value>, held: Map<String, Value>, previous: Option<&Map<String, Value>>) -> Result<Map<String, Value>, Refused> {
        let seat = text(record, "seat").unwrap_or("");
        let mut current = self.read(seat).map_err(|_| Refused::Why("seat binding changed before publication".into()))?;
        if binding(&current) != binding(record) {
            return no("seat binding changed before publication");
        }
        if let Some(previous) = previous {
            let mut history = match current.get("wall_park_history") {
                None => Vec::new(),
                Some(Value::Array(rows)) => rows.clone(),
                Some(_) => return no("wall park history/custody changed before publication"),
            };
            if current.get(PARK_FIELD).and_then(Value::as_object) != Some(previous) {
                return no("wall park history/custody changed before publication");
            }
            history.push(Value::Object(previous.clone()));
            current.insert("wall_park_history".into(), Value::Array(history));
        }
        current.insert(PARK_FIELD.into(), Value::Object(held.clone()));
        record::put_map(self.seams.register(), seat, &mut current).map_err(|e| Refused::Why(format!("the wall episode did not write: {e}")))?;
        Ok(held)
    }

    /// gen3 `serve`: `fleet seat park SEAT | unpark SEAT --episode ID` -> (rc, lines).
    pub fn serve(&self, caller: &Caller, args: &[String]) -> (i32, Vec<String>) {
        let refuse = |rc: i32, line: String| (rc, vec![line]);
        let (Some(verb), rest) = (args.first().map(String::as_str), args.get(1..).unwrap_or(&[])) else { return refuse(2, USAGE.into()) };
        if !matches!(verb, "park" | "unpark") {
            return refuse(2, USAGE.into());
        }
        let (mut words, mut episode_flag, mut i) = (Vec::new(), None, 0);
        while i < rest.len() {
            match rest[i].as_str() {
                "--episode" => match rest.get(i + 1) {
                    Some(v) => { episode_flag = Some(v.clone()); i += 2; }
                    None => return refuse(2, USAGE.into()),
                },
                flag if flag.starts_with("--") => return refuse(2, USAGE.into()),
                word => { words.push(word.to_owned()); i += 1; }
            }
        }
        if words.len() != 1 || (verb == "unpark") != episode_flag.as_deref().is_some_and(|e| !e.is_empty()) {
            return refuse(2, USAGE.into());
        }
        let seat = &words[0];
        let got = if verb == "park" { self.park(caller, seat, Candidate::default(), true) } else { self.unpark(caller, seat, episode_flag.as_deref().unwrap_or(""), true) };
        match got {
            Ok(held) => (0, vec![format!("{seat}: {} episode {} reset_at={}", phase(&held), text(&held, "id").unwrap_or(""), py_num(held.get("reset_at")))]),
            Err(unchanged @ Refused::Unchanged { .. }) => (0, vec![unchanged.to_string()]),
            Err(Refused::Why(why)) => refuse(1, format!("fleet seat wall lifecycle: {why}")),
        }
    }

    /// gen3 `park`: capture a dated wall once and close admission BEFORE the holding act. A live episode is returned
    /// as it stands (or `Unchanged` when `announce`); only an ENDED one (woken, or cancelled) yields, to a candidate
    /// observed after its close with a dated reset still ahead (gen3 task/12135), and is archived with the new intent.
    pub fn park(&self, caller: &Caller, seat: &str, offer: Candidate, announce: bool) -> Result<Map<String, Value>, Refused> {
        self.guard(caller, seat, |record| {
            if offer.expected.as_ref().is_some_and(|exp| binding(&record) != *exp) {
                return no("wall candidate binding changed");
            }
            let prior = held_of(&record)?;
            let now = self.now();
            let ended = prior.as_ref().and_then(|h| num(h, "ended_at"));
            let witnessed = offer.expected.is_some()
                && ended.zip(offer.observed_at).is_some_and(|(ended, seen)| ended <= seen && seen <= now)
                && offer.reset.as_ref().is_some_and(|r| r.at.is_finite() && now < r.at);
            let fresh = prior.as_ref().is_some_and(|h| witnessed && (phase(h) == "cancelled" || (phase(h) == "woken" && num(h, "reset_at").zip(ended).is_some_and(|(at, ended)| at <= ended))));
            if let Some(held) = prior.as_ref().filter(|_| !fresh) {
                if announce {
                    return Err(Refused::Unchanged { subject: format!("{seat} wall episode {}", text(held, "id").unwrap_or("")), state: phase(held).to_owned() });
                }
                return Ok(held.clone());
            }
            let (process, _) = self.check(caller, &record, now, true)?.ok_or_else(|| Refused::Why("seat is not proven live".into()))?;
            if offer.expected_process.is_some_and(|p| p != process) {
                return no("wall candidate process birth changed");
            }
            let reset = match offer.reset.clone() { Some(r) => Some(r), None => self.seams.pane_wall(seat, &record, now) };
            let Some(reset) = reset.filter(|r| r.at.is_finite() && now < r.at) else { return no("wall reset UNKNOWN or already passed") };
            let identity = binding(&record);
            let mut held = rehash(Map::from_iter([
                ("binding".to_owned(), Value::Object(identity)),
                ("process".to_owned(), process.value()),
                ("reset_at".to_owned(), json!(reset.at)),
            ]))?;
            for (k, v) in [("zone", json!(reset.zone)), ("observed_at", json!(offer.observed_at.unwrap_or(now))), ("by", json!(caller.name)), ("phase", json!("parking")), ("hold", json!(HOLD_FREEZE))] {
                held.insert(k.to_owned(), v);
            }
            self.save(&record, held.clone(), prior.as_ref())?;
            let mut hold = || -> Result<(), Refused> {
                // Re-read the active turn and process birth immediately before the hold.
                let (again, between) = self.check(caller, &record, self.now(), true)?.ok_or_else(|| Refused::Why("process changed before park".into()))?;
                if again != process {
                    return no("process changed before park");
                }
                let because = format!("a dated wall on {seat} (thaw planned {})", crate::lifecycle::epoch_ts(reset.at).unwrap_or_default());
                let (how, why) = self.hold(seat, reset.at, &because, self.now(), between, &record, process)?;
                held.insert("hold".into(), json!(how.unwrap_or(HOLD_WATCH)));
                if how != Some(HOLD_FREEZE) {
                    held.insert("freeze_why".into(), json!(why));
                }
                if how == Some(HOLD_STOP) {
                    self.check(caller, &record, self.now(), false)?;
                }
                self.save(&record, held.clone(), None).map(|_| ())
            };
            if let Err(err) = hold() {
                let _ = self.save(&record, with(&held, &[("phase", json!("unknown"))]), None);
                return Err(err);
            }
            self.save(&record, with(&held, &[("phase", json!("parked")), ("parked_at", json!(self.now()))]), None)
        })
    }

    /// gen3 `_hold`: freeze first; the pane stop only when the freeze refuses over a seat proven between turns.
    /// -> (the hold that stands, why the freeze refused). A freeze that refused but left its record is UNKNOWN custody.
    #[allow(clippy::too_many_arguments)]
    fn hold(&self, seat: &str, until: f64, because: &str, now: f64, stop_ok: bool, record: &Map<String, Value>, process: Birth) -> Result<(Option<&'static str>, Option<String>), Refused> {
        let why = match self.seams.freeze(seat, until, because, now, record, process) {
            Ok(()) => return Ok((Some(HOLD_FREEZE), None)),
            Err(why) if why.is_empty() => "the freeze refused with no stated reason".to_owned(),
            Err(why) => why,
        };
        match self.seams.freeze_retained(seat) {
            Ok(false) => {}
            Ok(true) => return no(format!("freeze custody retained/UNKNOWN after refusal: {why}; the freeze record remains")),
            Err(unreadable) => return no(format!("freeze custody retained/UNKNOWN after refusal: {why}; {unreadable}")),
        }
        if !stop_ok {
            return Ok((None, Some(format!("{why}; the seat is not proven between turns, so its pane is not stopped"))));
        }
        let current = self.read(seat)?;
        self.seams.stop_pane(seat, &current).map_err(Refused::Why)?;
        Ok((Some(HOLD_STOP), Some(why)))
    }

    /// gen3 `_release_hold`: undo the episode's hold, whichever it was. Only a freeze needs an undo.
    fn release_hold(&self, seat: &str, held: &Map<String, Value>) -> Result<(), Refused> {
        if text(held, "hold") != Some(HOLD_FREEZE) {
            return Ok(());
        }
        match self.seams.thaw(seat) {
            (Some(false), why) => no(format!("the freeze did not thaw: {}", why.unwrap_or_else(|| "the kernel did not read thawed".into()))),
            _ => Ok(()),
        }
    }

    fn live_or_tombstone(&self, seat: &str, held: Option<Map<String, Value>>, expected: &str, announce: bool) -> Result<Standing, Refused> {
        let Some(held) = held.filter(|h| names(h, expected)) else { return no("wall episode changed/UNKNOWN") };
        if PARK_TERMINAL.contains(&phase(&held)) {
            if announce {
                return Err(Refused::Unchanged { subject: format!("{seat} wall episode {expected}"), state: phase(&held).to_owned() });
            }
            return Ok(Standing::Ended(held));
        }
        if !matches!(phase(&held), "parked" | "wake_due") {
            return no("in-flight/UNKNOWN effect needs reconciliation, not replay");
        }
        Ok(Standing::Live(held))
    }

    /// gen3 `unpark`: cancel ONE machine hold (a freeze is thawed first); never start a seat or erase the tombstone.
    pub fn unpark(&self, caller: &Caller, seat: &str, expected: &str, announce: bool) -> Result<Map<String, Value>, Refused> {
        self.guard(caller, seat, |record| {
            let held = match self.live_or_tombstone(seat, held_of(&record)?, expected, announce)? { Standing::Live(h) => h, Standing::Ended(ended) => return Ok(ended) };
            self.release_hold(seat, &held)?;
            self.save(&record, with(&held, &[("phase", json!("cancelled")), ("ended_at", json!(self.now())), ("ended_by", json!(caller.name))]), None)
        })
    }

    /// gen3 `lift`: the wall this episode waits out is GONE before its reset. A seat whose own process still lives has
    /// its hold released and its episode closed `cancelled` with `lifted`, under the fence but not the lease gate; a
    /// seat that is gone is woken by the wake's own path with its deadline lifted.
    pub fn lift(&self, caller: &Caller, seat: &str, expected: &str, why: &str) -> Result<Map<String, Value>, Refused> {
        let record = self.read(seat)?;
        let held = match self.live_or_tombstone(seat, held_of(&record)?, expected, false)? { Standing::Live(h) => h, Standing::Ended(ended) => return Ok(ended) };
        if !self.still_live(seat, &record, Some(&held)) {
            return self.wake(caller, seat, expected, Some(why));
        }
        self.fence(caller, seat, |current| {
            let again = Self::still_held(&current, expected)?;
            self.close_lifted(caller, seat, &current, &again, why, &[])
        })
    }

    /// THE WALL A SEAT RAN PAST (12-12 fleet-rebuild-neon: its wall-wake park of 02:30Z stood until its dated reset two
    /// days on, the autoswitch read it "parked", while the seat worked the account's last 0.8% and wrote its conversation
    /// all evening). A live episode whose seat shows progress after its park (`Seams::progress` past `parked_at` plus
    /// [`RAN_PAST_GRACE_KEY`]) is over before its reset: its hold is released and it closes `cancelled` with `lifted`
    /// naming the proof, under the fence but not the lease gate, as [`Self::lift`] closes one. It starts nothing: the seat
    /// is already running, on whatever process and pane it runs now. No proof after the park refuses and writes nothing.
    pub fn ran_past(&self, caller: &Caller, seat: &str, expected: &str) -> Result<Map<String, Value>, Refused> {
        // The proof is read first on a plain read, so a park its seat has not run past costs no fence or lock; under the
        // fence it is read again over the record as it stands.
        let record = self.read(seat)?;
        self.progress_past(seat, &record, &Self::still_held(&record, expected)?)?;
        self.fence(caller, seat, |current| {
            let again = Self::still_held(&current, expected)?;
            let (since, at, what) = self.progress_past(seat, &current, &again)?;
            let why = format!("the seat ran past its wall: {what}, {}s after its park", (at - since) as i64);
            self.close_lifted(caller, seat, &current, &again, &why, &[("ran_past_at", json!(at))])
        })
    }

    /// The proof that `record`'s seat ran past the held episode `held`: (its park time, when, what showed it), or
    /// `Unchanged` (the episode stands as it is: no park time, or nothing after it and its grace).
    fn progress_past(&self, seat: &str, record: &Map<String, Value>, held: &Map<String, Value>) -> Result<(f64, f64, String), Refused> {
        let stands = || Refused::Unchanged { subject: format!("{seat} wall episode {}", text(held, "id").unwrap_or("")), state: "held: no progress after its park".into() };
        let since = num(held, "parked_at").or_else(|| num(held, "observed_at")).ok_or_else(stands)?;
        let grace = match self.seams.setting(RAN_PAST_GRACE_KEY) {
            Lookup::Value(v) => v.as_f64().filter(|g| g.is_finite() && *g >= 0.0).unwrap_or(RAN_PAST_GRACE_DEFAULT_S),
            _ => RAN_PAST_GRACE_DEFAULT_S,
        };
        let (at, what) = self.seams.progress(seat, record, since + grace).filter(|(at, _)| *at > since + grace).ok_or_else(stands)?;
        Ok((since, at, what))
    }

    /// The episode `expected` still held (`parked` or `wake_due`) on `current`, or the refusal.
    fn still_held(current: &Map<String, Value>, expected: &str) -> Result<Map<String, Value>, Refused> {
        held_of(current)?.filter(|a| names(a, expected) && matches!(phase(a), "parked" | "wake_due")).ok_or_else(|| Refused::Why("wall episode changed/UNKNOWN".into()))
    }

    /// Close a held episode as lifted (gen3 `lift`'s fenced arm): its hold released, then `cancelled` with `lifted`.
    fn close_lifted(&self, caller: &Caller, seat: &str, current: &Map<String, Value>, held: &Map<String, Value>, why: &str, extra: &[(&str, Value)]) -> Result<Map<String, Value>, Refused> {
        if text(held, "hold") == Some(HOLD_FREEZE) {
            // A thaw is an effect on the seat: the fleet hold, an owner rest and desired-down stay closed on it.
            self.policy(caller, current, self.now())?;
        }
        self.release_hold(seat, held)?;
        let mut fields = vec![("phase", json!("cancelled")), ("ended_at", json!(self.now())), ("ended_by", json!(caller.name)), ("lifted", json!(why))];
        fields.extend(extra.iter().cloned());
        self.save(current, with(held, &fields), None)
    }

    /// gen3 `defer_wake`: persist the due wake (`wake_due`) before any pane or process effect; a repeat is inert.
    pub fn defer_wake(&self, caller: &Caller, seat: &str, expected: &str) -> Result<Map<String, Value>, Refused> {
        self.guard(caller, seat, |record| {
            let Some(held) = held_of(&record)?.filter(|h| names(h, expected)) else { return no("wall episode changed/UNKNOWN") };
            if PARK_TERMINAL.contains(&phase(&held)) || phase(&held) == "wake_due" {
                return Ok(held);
            }
            if phase(&held) != "parked" {
                return no("in-flight/UNKNOWN effect needs reconciliation, not replay");
            }
            if held.get("binding").and_then(Value::as_object) != Some(&binding(&record)) {
                return no("parked seat identity changed");
            }
            let now = self.now();
            if num(&held, "reset_at").is_none_or(|at| now < at) {
                return no("absolute reset deadline has not arrived");
            }
            self.policy(caller, &record, now)?;
            self.save(&record, with(&held, &[("phase", json!("wake_due")), ("due_at", json!(now))]), None)
        })
    }

    /// gen3 `defer_reset`: the same held seat takes a newly observed LONGER reset before its hold is undone. The id
    /// re-hashes over the new reset, so an old wake's expected id no longer authorizes anything.
    pub fn defer_reset(&self, caller: &Caller, seat: &str, expected: &str, reset: &Reset, observed_at: f64) -> Result<Map<String, Value>, Refused> {
        self.guard(caller, seat, |record| {
            let Some(held) = held_of(&record)?.filter(|h| names(h, expected)) else { return no("wall episode changed/UNKNOWN") };
            if !matches!(phase(&held), "parked" | "wake_due") {
                return no("only a retained parked/pending hold can take a longer reset");
            }
            if !reset.at.is_finite() {
                return no("longer reset is not a measured epoch");
            }
            let now = self.now();
            if !(num(&held, "reset_at").is_some_and(|at| at <= observed_at) && observed_at <= now && now < reset.at) {
                return no("a longer reset needs a fresh, dated, currently future observation");
            }
            self.policy(caller, &record, now)?;
            let next = rehash(with(&held, &[("reset_at", json!(reset.at)), ("phase", json!("parked")), ("reset_observed_at", json!(observed_at))]))?;
            self.save(&record, next, None)
        })
    }

    /// gen3 `_wake_policy`: the refusals a wake makes BEFORE it undoes the hold. A frozen seat is the expected state of
    /// a `freeze` hold, so `frozen` refuses only over a hold this episode did not make.
    fn wake_policy(&self, caller: &Caller, record: &Map<String, Value>, now: f64, held: &Map<String, Value>) -> Result<(), Refused> {
        self.policy(caller, record, now)?;
        let facts = self.seams.facts(text(record, "seat").unwrap_or(""), now);
        if facts.retired != Some(false) || facts.paused != Some(false) {
            return no("retirement/pause held/UNKNOWN");
        }
        if facts.frozen != Some(false) && text(held, "hold") != Some(HOLD_FREEZE) {
            return no("a freeze record stands on a seat this episode did not freeze");
        }
        Self::recipe_kept(record, &facts)
    }

    /// gen3 `_still_live`: the seat's OWN process is still there after an undo that leaves it alive. A vendor episode
    /// names its exact birth; a native one reads the census. A census that does not read is not a live seat.
    fn still_live(&self, seat: &str, record: &Map<String, Value>, held: Option<&Map<String, Value>>) -> bool {
        if let Some(process) = held.filter(|_| vendor(record)).and_then(|h| h.get("process")) {
            let (pid, start) = (process.get("pid").and_then(Value::as_i64), process.get("starttime").and_then(Value::as_u64));
            return pid.zip(start).is_some_and(|(pid, start)| self.seams.starttime(pid) == Some(start));
        }
        let own = text(record, "session");
        self.seams.census(seat).is_ok_and(|rows| rows.iter().any(|r| !r.child && r.pid > 0 && (own.is_none() || r.session.is_none() || r.session.as_deref() == own)))
    }

    /// gen3 `wake`: one resume attempt at the absolute reset (or `lifted` before it). The hold is undone FIRST and the
    /// seat judged as it stands: a thawed or watched seat that lives is typed its continue turn; a gone one is relaunched.
    /// An interrupted `parking`/`waking` is UNKNOWN and never replayed.
    pub fn wake(&self, caller: &Caller, seat: &str, expected: &str, lifted: Option<&str>) -> Result<Map<String, Value>, Refused> {
        self.guard(caller, seat, |record| {
            let mut held = match self.live_or_tombstone(seat, held_of(&record)?, expected, false)? { Standing::Live(h) => h, Standing::Ended(ended) => return Ok(ended) };
            if held.get("binding").and_then(Value::as_object) != Some(&binding(&record)) {
                return no("parked seat identity changed");
            }
            if lifted.is_none() && num(&held, "reset_at").is_none_or(|at| self.now() < at) {
                return no("absolute reset deadline has not arrived");
            }
            if let Some(why) = lifted {
                held.insert("lifted".into(), json!(why));
            }
            self.wake_policy(caller, &record, self.now(), &held)?;
            self.release_hold(seat, &held)?;
            let how = text(&held, "hold").unwrap_or("");
            if matches!(how, HOLD_FREEZE | HOLD_WATCH) && self.still_live(seat, &record, Some(&held)) {
                if how == HOLD_FREEZE {
                    held.insert("thawed".into(), json!(true));
                }
                let current = self.read(seat)?;
                return self.continue_turn(seat, &current, &held);
            }
            self.relaunch(caller, seat, &record, held)
        })
    }

    /// gen3 `_continue`: THE WALL'S END IS A TURN. One look types it; a miss re-arms the SAME deadline as a watch, the
    /// last miss pages the lead once and closes the episode ([`crate::wallturn::continue_episode`]).
    fn continue_turn(&self, seat: &str, current: &Map<String, Value>, held: &Map<String, Value>) -> Result<Map<String, Value>, Refused> {
        let knobs = crate::wallturn::Knobs::read(&SeamSettings(self.seams));
        let mut look = |key: &str, line: &str, stated: f64| self.seams.look(seat, line, key, stated);
        let mut page = |misses: i64, status: &str, detail: &str, key: &str, stated: f64| self.seams.page(current, seat, stated, misses, status, detail, key);
        let next = crate::wallturn::continue_episode(held, seat, self.now(), &knobs, &mut look, &mut page).map_err(Refused::Why)?;
        self.save(current, next, None)
    }

    /// gen3's relaunch arms (`wake`'s native resume and `_wake_vendor`): reached only after the hold was undone and the
    /// seat proven absent. `waking` is written before the launch; a launch that fails leaves `unknown`, never a retry.
    fn relaunch(&self, caller: &Caller, seat: &str, record: &Map<String, Value>, held: Map<String, Value>) -> Result<Map<String, Value>, Refused> {
        self.check(caller, record, self.now(), false)?;
        let held = self.save(record, with(&held, &[("phase", json!("waking")), ("wake_at", json!(self.now()))]), None)?;
        let launched = (|| {
            let current = self.read(seat)?;
            if held.get("binding").and_then(Value::as_object) != Some(&binding(&current)) {
                return no("parked seat identity changed");
            }
            self.seams.relaunch(seat).map_err(|why| Refused::Why(format!("resume refused: {why}")))
        })();
        let current = self.read(seat).unwrap_or_else(|_| record.clone());
        match launched {
            Ok(()) => self.save(&current, with(&held, &[("phase", json!("woken")), ("ended_at", json!(self.now()))]), None),
            Err(err) => {
                let _ = self.save(&current, with(&held, &[("phase", json!("unknown"))]), None);
                Err(err)
            }
        }
    }
}

/// A validated episode that still holds, or the tombstone of one that ended.
enum Standing {
    Live(Map<String, Value>),
    Ended(Map<String, Value>),
}

fn realpath(path: &str) -> std::path::PathBuf { std::fs::canonicalize(path).unwrap_or_else(|_| path.into()) }
